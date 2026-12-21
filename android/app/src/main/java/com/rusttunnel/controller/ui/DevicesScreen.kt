package com.rusttunnel.controller.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.ChevronRight
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.DevicesOther
import androidx.compose.material.icons.rounded.ErrorOutline
import androidx.compose.material.icons.rounded.FolderOpen
import androidx.compose.material.icons.rounded.Info
import androidx.compose.material.icons.rounded.Monitor
import androidx.compose.material.icons.rounded.MoreVert
import androidx.compose.material.icons.rounded.PlayArrow
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.Settings
import androidx.compose.material.icons.rounded.Sync
import androidx.compose.material.icons.rounded.Visibility
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import com.rusttunnel.controller.HostController
import com.rusttunnel.controller.Prefs
import com.rusttunnel.controller.model.ControllerState
import com.rusttunnel.controller.model.PeerInfo
import com.rusttunnel.controller.model.RemoteSession

/**
 * 设备列表页：控制通道状态 + 在线可被控客户端 + 会话进度。
 *
 * - 紧凑屏（[expanded] = false）：单页流，点设备卡片直接 `HostController.connect(peer, 0)`；
 * - 宽屏（[expanded] = true）：左列表（388dp）+ 右选中设备详情；
 *   左栏点选只更新 [selectedPeer]（经 [onPeerSelected]），连接由右侧详情卡发起；
 * - 会话等待确认 / 建立数据面期间，内容区整体切换为 [PendingSessionView]，避免列表上方再叠状态卡。
 */
@Composable
fun DevicesScreen(
    state: ControllerState,
    onOpenSettings: () -> Unit,
    onRefresh: () -> Unit,
    expanded: Boolean = false,
    selectedPeer: PeerInfo? = null,
    onPeerSelected: (PeerInfo) -> Unit = {},
    modifier: Modifier = Modifier,
) {
    if (expanded) {
        WideDevicesScreen(
            state = state,
            onOpenSettings = onOpenSettings,
            onRefresh = onRefresh,
            selectedPeer = selectedPeer,
            onPeerSelected = onPeerSelected,
            modifier = modifier,
        )
    } else {
        CompactDevicesScreen(
            state = state,
            onOpenSettings = onOpenSettings,
            onRefresh = onRefresh,
            modifier = modifier,
        )
    }
}

// ── 紧凑屏 ──────────────────────────────────────────────────────────────────

@Composable
private fun CompactDevicesScreen(
    state: ControllerState,
    onOpenSettings: () -> Unit,
    onRefresh: () -> Unit,
    modifier: Modifier,
) {
    val context = LocalContext.current
    val prefs = remember { Prefs(context) }
    val canConnect = state.connection == "connected" && !state.isPendingSession

    Column(modifier.fillMaxSize()) {
        CompactTopBar(onOpenSettings = onOpenSettings, onRefresh = onRefresh)
        // 多开：顶部横向会话切换条常驻（含等待确认/建连中），随时切回后台仍在运行的会话。
        if (state.sessions.isNotEmpty()) {
            SessionSwitchStrip(
                sessions = state.sessions,
                onSelect = { session ->
                    if (!session.focused) HostController.focusSession(session.sessionId)
                },
                onDisconnect = { session -> HostController.abortSession(session.sessionId) },
                modifier = Modifier.padding(bottom = 8.dp),
            )
        }
        if (state.isPendingSession) {
            PendingSessionView(
                state = state,
                onCancel = { HostController.cancelSession() },
                modifier = Modifier
                    .weight(1f)
                    .fillMaxWidth(),
                bottomInset = 24.dp,
            )
        } else {
            LazyColumn(
                modifier = Modifier
                    .weight(1f)
                    .fillMaxWidth(),
                contentPadding = PaddingValues(start = 16.dp, end = 16.dp, top = 4.dp, bottom = 28.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                item(key = "hero") { ConnectionHero(state = state, prefs = prefs) }
                item(key = "section") {
                    SectionHeader(
                        title = "在线设备",
                        count = "${state.peers.size} 台",
                        modifier = Modifier.padding(top = 8.dp),
                    )
                }
                if (state.peers.isEmpty()) {
                    item(key = "empty") { EmptyPeers(state = state, onOpenSettings = onOpenSettings) }
                } else {
                    items(state.peers, key = { it.clientName }) { peer ->
                        val session = state.sessionForClient(peer.clientName)
                        PeerCard(
                            peer = peer,
                            enabled = canConnect,
                            session = session,
                            onClick = {
                                if (session != null) {
                                    HostController.focusSession(session.sessionId)
                                } else {
                                    HostController.connect(peer, HostController.Mode.CONTROL)
                                }
                            },
                            onSwitch = { session?.let { HostController.focusSession(it.sessionId) } },
                            onDisconnect = { session?.let { HostController.abortSession(it.sessionId) } },
                            onConnectMode = { mode -> HostController.connect(peer, mode) },
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun CompactTopBar(onOpenSettings: () -> Unit, onRefresh: () -> Unit) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(start = 16.dp, end = 12.dp, top = 10.dp, bottom = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        BrandMark(size = 36.dp)
        Spacer(Modifier.width(12.dp))
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(1.dp)) {
            Text(
                text = "Rust Tunnel",
                style = MaterialTheme.typography.titleLarge,
                color = MaterialTheme.colorScheme.onSurface,
            )
            Text(
                text = "远程控制台",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        CircleIconButton(
            icon = Icons.Rounded.Refresh,
            contentDescription = "刷新设备列表",
            onClick = onRefresh,
            container = MaterialTheme.colorScheme.surfaceContainerHigh,
            tint = MaterialTheme.colorScheme.onSurface,
        )
        Spacer(Modifier.width(8.dp))
        CircleIconButton(
            icon = Icons.Rounded.Settings,
            contentDescription = "设置",
            onClick = onOpenSettings,
            container = MaterialTheme.colorScheme.surfaceContainerHigh,
            tint = MaterialTheme.colorScheme.onSurface,
        )
    }
}

/**
 * 紧凑屏设备卡片：整卡可点即「连接（完全控制）」；尾部溢出菜单提供「仅观看」「仅文件传输」。
 */
@Composable
private fun PeerCard(
    peer: PeerInfo,
    enabled: Boolean,
    onClick: () -> Unit,
    session: RemoteSession? = null,
    onSwitch: () -> Unit = {},
    onDisconnect: () -> Unit = {},
    onConnectMode: (Int) -> Unit = {},
) {
    var menuOpen by remember { mutableStateOf(false) }
    // 已有会话的设备：整卡/「切换」切焦点，不再提供重复发起连接；其余设备保持连接入口。
    val interactive = session != null || enabled
    RtCard(
        modifier = Modifier.fillMaxWidth(),
        onClick = onClick,
        enabled = interactive,
        containerColor = MaterialTheme.colorScheme.surfaceContainerLow,
        contentPadding = PaddingValues(14.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            PlatformAvatar(peer = peer, size = 46.dp)
            Spacer(Modifier.width(14.dp))
            Column(
                modifier = Modifier.weight(1f),
                verticalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                Text(
                    text = peer.label,
                    style = MaterialTheme.typography.titleMedium,
                    color = MaterialTheme.colorScheme.onSurface.copy(
                        alpha = if (interactive) 1f else 0.55f,
                    ),
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                PeerMetaRow(peer)
                if (peer.clientName.isNotBlank() && peer.clientName != peer.label) {
                    Text(
                        text = "客户端名 ${peer.clientName}",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
            Spacer(Modifier.width(10.dp))
            if (session != null) {
                SessionPeerActions(
                    session = session,
                    onSwitch = onSwitch,
                    onDisconnect = onDisconnect,
                    compact = true,
                )
            } else {
                ConnectPill(enabled = enabled)
                Box {
                    CircleIconButton(
                        icon = Icons.Rounded.MoreVert,
                        contentDescription = "更多连接方式",
                        onClick = { menuOpen = true },
                        container = MaterialTheme.colorScheme.surfaceContainerHigh,
                        tint = MaterialTheme.colorScheme.onSurfaceVariant,
                        size = 36.dp,
                    )
                    DropdownMenu(
                        expanded = menuOpen,
                        onDismissRequest = { menuOpen = false },
                        shape = RoundedCornerShape(16.dp),
                        containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
                    ) {
                        DropdownMenuItem(
                            text = { Text("仅观看（不发送鼠标键盘）") },
                            leadingIcon = {
                                Icon(Icons.Rounded.Visibility, contentDescription = null)
                            },
                            enabled = enabled,
                            onClick = {
                                menuOpen = false
                                onConnectMode(HostController.Mode.VIEW_ONLY)
                            },
                        )
                        DropdownMenuItem(
                            text = { Text("仅文件传输（不传画面）") },
                            leadingIcon = {
                                Icon(Icons.Rounded.FolderOpen, contentDescription = null)
                            },
                            enabled = enabled,
                            onClick = {
                                menuOpen = false
                                onConnectMode(HostController.Mode.FILE_TRANSFER)
                            },
                        )
                    }
                }
            }
        }
    }
}

/** 设备行右侧的会话状态 + 「切换」/「断开」按钮（已有会话时替代连接入口）。 */
@Composable
private fun SessionPeerActions(
    session: RemoteSession,
    onSwitch: () -> Unit,
    onDisconnect: () -> Unit,
    compact: Boolean = false,
) {
    val rt = LocalRt.current
    val stateColor = sessionStateColor(session)
    val statusText = listOfNotNull(sessionStateText(session), sessionLatencyText(session))
        .joinToString(" · ")
    Column(
        horizontalAlignment = Alignment.End,
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            StatusDot(stateColor, size = 6.dp)
            Spacer(Modifier.width(4.dp))
            Text(
                text = statusText,
                style = MaterialTheme.typography.labelSmall,
                color = stateColor,
                maxLines = 1,
            )
        }
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            Surface(
                onClick = onSwitch,
                shape = RoundedCornerShape(50),
                color = rt.accentSoft,
                contentColor = MaterialTheme.colorScheme.primary,
            ) {
                Text(
                    text = "切换",
                    style = MaterialTheme.typography.labelLarge,
                    modifier = Modifier.padding(horizontal = 14.dp, vertical = 7.dp),
                    maxLines = 1,
                )
            }
            CircleIconButton(
                icon = Icons.Rounded.Close,
                contentDescription = "断开 ${session.label}",
                onClick = onDisconnect,
                container = rt.dangerContainer,
                tint = rt.danger,
                size = if (compact) 34.dp else 36.dp,
            )
        }
    }
}

/** 断线自动重连提示条（设备页顶部；重连成功 / 停止后自动消失）。 */
@Composable
fun ReconnectNoticeBar(modifier: Modifier = Modifier) {
    val notice by HostController.reconnectNotice.collectAsState()
    val text = notice ?: return
    val rt = LocalRt.current
    Surface(
        modifier = modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp, vertical = 8.dp),
        shape = RoundedCornerShape(16.dp),
        color = rt.warningContainer,
        contentColor = rt.onWarningContainer,
        border = BorderStroke(1.dp, rt.warning.copy(alpha = 0.35f)),
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Icon(
                imageVector = Icons.Rounded.Sync,
                contentDescription = null,
                tint = rt.warning,
                modifier = Modifier.size(18.dp),
            )
            Text(
                text = text,
                style = MaterialTheme.typography.bodySmall,
                color = rt.onWarningContainer,
                modifier = Modifier.weight(1f),
            )
            Surface(
                onClick = { HostController.stopReconnect() },
                shape = RoundedCornerShape(50),
                color = rt.warning,
                contentColor = MaterialTheme.colorScheme.onPrimary,
            ) {
                Text(
                    text = "停止重连",
                    style = MaterialTheme.typography.labelLarge,
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
                    maxLines = 1,
                )
            }
        }
    }
}

// ── 宽屏 ────────────────────────────────────────────────────────────────────

@Composable
private fun WideDevicesScreen(
    state: ControllerState,
    onOpenSettings: () -> Unit,
    onRefresh: () -> Unit,
    selectedPeer: PeerInfo?,
    onPeerSelected: (PeerInfo) -> Unit,
    modifier: Modifier,
) {
    val context = LocalContext.current
    val prefs = remember { Prefs(context) }
    val canConnect = state.connection == "connected" && !state.isPendingSession

    // 以 clientName 为身份键，从最新在线列表里取当前对象（列表刷新后仍显示最新信息）。
    val current = selectedPeer?.let { selected ->
        state.peers.firstOrNull { it.clientName == selected.clientName } ?: selected
    }

    Row(modifier.fillMaxSize()) {
        Column(Modifier.width(388.dp).fillMaxHeight()) {
            WideListHeader(onRefresh = onRefresh)
            // 多开：左栏顶部横向会话切换条（点 chip 切焦点并进入会话页，✕ 只断该会话）。
            if (state.sessions.isNotEmpty()) {
                SessionSwitchStrip(
                    sessions = state.sessions,
                    onSelect = { session ->
                        if (!session.focused) HostController.focusSession(session.sessionId)
                    },
                    onDisconnect = { session -> HostController.abortSession(session.sessionId) },
                    modifier = Modifier.padding(bottom = 6.dp),
                )
            }
            LazyColumn(
                modifier = Modifier.fillMaxSize(),
                contentPadding = PaddingValues(start = 16.dp, end = 16.dp, top = 4.dp, bottom = 28.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                item(key = "hero") { ConnectionHero(state = state, prefs = prefs) }
                item(key = "section") {
                    SectionHeader(
                        title = "在线设备",
                        count = "${state.peers.size} 台",
                        modifier = Modifier.padding(top = 8.dp),
                    )
                }
                if (state.peers.isEmpty()) {
                    item(key = "empty") { EmptyPeers(state = state, onOpenSettings = onOpenSettings) }
                } else {
                    items(state.peers, key = { it.clientName }) { peer ->
                        val session = state.sessionForClient(peer.clientName)
                        WidePeerRow(
                            peer = peer,
                            selected = current?.clientName == peer.clientName,
                            session = session,
                            onClick = { onPeerSelected(peer) },
                            onSwitch = { session?.let { HostController.focusSession(it.sessionId) } },
                            onDisconnect = { session?.let { HostController.abortSession(it.sessionId) } },
                        )
                    }
                }
            }
        }

        Box(
            Modifier
                .width(1.dp)
                .fillMaxHeight()
                .background(LocalRt.current.hairline),
        )

        Box(
            modifier = Modifier
                .weight(1f)
                .fillMaxHeight(),
        ) {
            when {
                state.isPendingSession -> PendingSessionView(
                    state = state,
                    onCancel = { HostController.cancelSession() },
                    modifier = Modifier.fillMaxSize(),
                )

                current == null -> WideGuidePanel()
                else -> {
                    val session = state.sessionForClient(current.clientName)
                    PeerDetailPanel(
                        peer = current,
                        canConnect = canConnect,
                        onConnect = { mode -> HostController.connect(current, mode) },
                        session = session,
                        onSwitch = { session?.let { HostController.focusSession(it.sessionId) } },
                        onDisconnect = { session?.let { HostController.abortSession(it.sessionId) } },
                    )
                }
            }
        }
    }
}

@Composable
private fun WideListHeader(onRefresh: () -> Unit) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(start = 24.dp, end = 16.dp, top = 20.dp, bottom = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(
                text = "设备",
                style = MaterialTheme.typography.headlineSmall,
                color = MaterialTheme.colorScheme.onSurface,
            )
            Text(
                text = "选择在线设备发起远程控制",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        CircleIconButton(
            icon = Icons.Rounded.Refresh,
            contentDescription = "刷新设备列表",
            onClick = onRefresh,
            container = MaterialTheme.colorScheme.surfaceContainerHigh,
            tint = MaterialTheme.colorScheme.onSurface,
        )
    }
}

@Composable
private fun WidePeerRow(
    peer: PeerInfo,
    selected: Boolean,
    onClick: () -> Unit,
    session: RemoteSession? = null,
    onSwitch: () -> Unit = {},
    onDisconnect: () -> Unit = {},
) {
    val shape = RoundedCornerShape(18.dp)
    val container = if (selected) {
        MaterialTheme.colorScheme.primaryContainer
    } else {
        MaterialTheme.colorScheme.surfaceContainerLow
    }
    val borderColor = if (selected) {
        MaterialTheme.colorScheme.primary.copy(alpha = 0.45f)
    } else {
        LocalRt.current.hairline
    }
    val titleColor = if (selected) {
        MaterialTheme.colorScheme.onPrimaryContainer
    } else {
        MaterialTheme.colorScheme.onSurface
    }
    val detailColor = if (selected) {
        MaterialTheme.colorScheme.onPrimaryContainer.copy(alpha = 0.72f)
    } else {
        MaterialTheme.colorScheme.onSurfaceVariant
    }
    Surface(
        onClick = onClick,
        modifier = Modifier.fillMaxWidth(),
        shape = shape,
        color = container,
        contentColor = titleColor,
        border = androidx.compose.foundation.BorderStroke(1.dp, borderColor),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(12.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            PlatformAvatar(peer = peer, size = 42.dp)
            Spacer(Modifier.width(12.dp))
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                Text(
                    text = peer.label,
                    style = MaterialTheme.typography.titleMedium,
                    color = titleColor,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                PeerMetaRow(peer = peer, detailColor = detailColor)
                if (peer.clientName.isNotBlank() && peer.clientName != peer.label) {
                    Text(
                        text = "客户端名 ${peer.clientName}",
                        style = MaterialTheme.typography.bodySmall,
                        color = detailColor,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
            if (session != null) {
                Spacer(Modifier.width(8.dp))
                SessionPeerActions(
                    session = session,
                    onSwitch = onSwitch,
                    onDisconnect = onDisconnect,
                )
            } else {
                Icon(
                    imageVector = Icons.Rounded.ChevronRight,
                    contentDescription = null,
                    tint = if (selected) MaterialTheme.colorScheme.primary else detailColor,
                    modifier = Modifier.size(22.dp),
                )
            }
        }
    }
}

@Composable
private fun PeerDetailPanel(
    peer: PeerInfo,
    canConnect: Boolean,
    onConnect: (Int) -> Unit,
    session: RemoteSession? = null,
    onSwitch: () -> Unit = {},
    onDisconnect: () -> Unit = {},
) {
    // 连接模式：完全控制 / 仅观看 / 仅文件传输（下标与选项一一对应，换设备时重置为完全控制）。
    var modeIndex by remember(peer.clientName) { mutableIntStateOf(0) }
    val mode = when (modeIndex) {
        1 -> HostController.Mode.VIEW_ONLY
        2 -> HostController.Mode.FILE_TRANSFER
        else -> HostController.Mode.CONTROL
    }
    Box(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState()),
        contentAlignment = Alignment.TopCenter,
    ) {
        Column(
            modifier = Modifier
                .widthIn(max = 620.dp)
                .fillMaxWidth()
                .padding(28.dp),
            verticalArrangement = Arrangement.spacedBy(16.dp),
        ) {
            // 身份卡
            RtCard(
                modifier = Modifier.fillMaxWidth(),
                containerColor = MaterialTheme.colorScheme.surfaceContainerLow,
                contentPadding = PaddingValues(24.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Column(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    PlatformAvatar(peer = peer, size = 88.dp)
                    Text(
                        text = peer.label,
                        style = MaterialTheme.typography.headlineSmall,
                        color = MaterialTheme.colorScheme.onSurface,
                        textAlign = TextAlign.Center,
                    )
                    if (peer.clientName.isNotBlank() && peer.clientName != peer.label) {
                        Text(
                            text = "客户端名 ${peer.clientName}",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            textAlign = TextAlign.Center,
                        )
                    }
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        val tint = platformTint(peer.platform)
                        if (peer.platform.isNotBlank()) {
                            Pill(
                                text = platformLabel(peer.platform),
                                color = tint.copy(alpha = 0.16f),
                                contentColor = tint,
                            )
                        }
                        Pill(
                            text = "${peer.displays} 个显示器",
                            color = MaterialTheme.colorScheme.surfaceContainerHigh,
                            contentColor = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            }

            // 关键信息砖
            Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                DetailTile(
                    label = "平台",
                    value = platformLabel(peer.platform).ifBlank { "—" },
                    modifier = Modifier.weight(1f),
                )
            }

            if (session != null) {
                // 该设备已有会话：主操作改为切到该会话 / 只断开这一条（不重复发起同设备连接）。
                ActiveSessionCard(
                    session = session,
                    onSwitch = onSwitch,
                    onDisconnect = onDisconnect,
                )
            } else {
                // 连接模式选择
                Column(
                    modifier = Modifier.fillMaxWidth(),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Text(
                        text = "连接模式",
                        style = MaterialTheme.typography.labelLarge,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    ConnectionModeSegment(
                        selected = modeIndex,
                        onSelect = { modeIndex = it },
                    )
                }

                // 主操作（按所选模式发起连接）
                PrimaryButton(
                    text = when (mode) {
                        HostController.Mode.VIEW_ONLY -> "发起仅观看连接"
                        HostController.Mode.FILE_TRANSFER -> "发起文件传输连接"
                        else -> "发起远程控制"
                    },
                    onClick = { onConnect(mode) },
                    enabled = canConnect,
                    icon = when (mode) {
                        HostController.Mode.VIEW_ONLY -> Icons.Rounded.Visibility
                        HostController.Mode.FILE_TRANSFER -> Icons.Rounded.FolderOpen
                        else -> Icons.Rounded.PlayArrow
                    },
                    modifier = Modifier.fillMaxWidth(),
                )
                Text(
                    text = when {
                        !canConnect -> "控制通道未就绪，暂不可发起连接。"
                        mode == HostController.Mode.VIEW_ONLY ->
                            "仅接收远程画面，不发送鼠标、键盘与滚轮输入。被控端会弹窗请求确认，需在 45 秒内点击「允许」。"
                        mode == HostController.Mode.FILE_TRANSFER ->
                            "不采集远程画面，只浏览被控端共享目录并上传 / 下载文件。被控端会弹窗请求确认，需在 45 秒内点击「允许」。"
                        else ->
                            "画面与鼠标键盘控制，并可在会话中切换文件传输。被控端会弹窗请求确认，需在 45 秒内点击「允许」。"
                    },
                    style = MaterialTheme.typography.bodySmall,
                    color = if (canConnect) {
                        MaterialTheme.colorScheme.onSurfaceVariant
                    } else {
                        LocalRt.current.warning
                    },
                    textAlign = TextAlign.Center,
                    modifier = Modifier.fillMaxWidth(),
                )
            }
        }
    }
}

/** 宽屏详情区的「该设备已有会话」卡片：状态摘要 + 切换 / 断开。 */
@Composable
private fun ActiveSessionCard(
    session: RemoteSession,
    onSwitch: () -> Unit,
    onDisconnect: () -> Unit,
) {
    val rt = LocalRt.current
    val stateColor = sessionStateColor(session)
    RtCard(
        modifier = Modifier.fillMaxWidth(),
        containerColor = MaterialTheme.colorScheme.surfaceContainerLow,
        contentPadding = PaddingValues(18.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            StatusDot(stateColor, size = 8.dp)
            Spacer(Modifier.width(10.dp))
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(
                    text = "该设备已有会话",
                    style = MaterialTheme.typography.titleMedium,
                    color = MaterialTheme.colorScheme.onSurface,
                )
                Text(
                    text = listOfNotNull(
                        sessionModeText(session.mode),
                        sessionStateText(session),
                        sessionLatencyText(session),
                    ).joinToString(" · "),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            if (session.focused) {
                Pill(
                    text = "当前焦点",
                    color = rt.accentSoft,
                    contentColor = MaterialTheme.colorScheme.primary,
                )
            }
        }
        Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
            PrimaryButton(
                text = "切换到会话",
                onClick = onSwitch,
                icon = Icons.Rounded.PlayArrow,
                modifier = Modifier.weight(1f),
            )
            SecondaryButton(
                text = "断开会话",
                onClick = onDisconnect,
                icon = Icons.Rounded.Close,
                contentColor = rt.danger,
                borderColor = rt.danger.copy(alpha = 0.4f),
                modifier = Modifier.weight(1f),
            )
        }
    }
}

/** 连接模式分段控件（完全控制 / 仅观看 / 仅文件传输）：跟随页面主题色，不依赖会话深色玻璃底。 */
@Composable
private fun ConnectionModeSegment(selected: Int, onSelect: (Int) -> Unit) {
    val options = listOf("完全控制", "仅观看", "仅文件传输")
    Row(
        modifier = Modifier
            .clip(RoundedCornerShape(50))
            .background(MaterialTheme.colorScheme.surfaceContainerHigh)
            .padding(3.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        options.forEachIndexed { index, label ->
            val isSelected = index == selected
            Box(
                modifier = Modifier
                    .clip(RoundedCornerShape(50))
                    .background(
                        if (isSelected) MaterialTheme.colorScheme.primary else Color.Transparent,
                    )
                    .clickable(role = Role.RadioButton) { onSelect(index) }
                    .padding(horizontal = 14.dp, vertical = 9.dp),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = label,
                    style = MaterialTheme.typography.labelLarge,
                    fontWeight = if (isSelected) FontWeight.SemiBold else FontWeight.Medium,
                    color = if (isSelected) {
                        MaterialTheme.colorScheme.onPrimary
                    } else {
                        MaterialTheme.colorScheme.onSurfaceVariant
                    },
                    maxLines = 1,
                )
            }
        }
    }
}

@Composable
private fun DetailTile(
    label: String,
    value: String,
    modifier: Modifier = Modifier,
    mono: Boolean = false,
) {
    Column(
        modifier = modifier
            .clip(RoundedCornerShape(18.dp))
            .background(MaterialTheme.colorScheme.surfaceContainerLow)
            .border(1.dp, LocalRt.current.hairline, RoundedCornerShape(18.dp))
            .padding(horizontal = 16.dp, vertical = 14.dp),
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.labelMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Text(
            text = value,
            style = MaterialTheme.typography.titleMedium.merge(
                if (mono) androidx.compose.ui.text.TextStyle(fontFamily = androidx.compose.ui.text.font.FontFamily.Monospace) else TabularNums,
            ),
            color = MaterialTheme.colorScheme.onSurface,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

@Composable
private fun WideGuidePanel() {
    Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
        Column(
            modifier = Modifier
                .widthIn(max = 340.dp)
                .padding(24.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Box(
                modifier = Modifier
                    .size(92.dp)
                    .background(MaterialTheme.colorScheme.surfaceContainerLow, CircleShape)
                    .border(1.dp, LocalRt.current.hairline, CircleShape),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = Icons.Rounded.Monitor,
                    contentDescription = null,
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.size(38.dp),
                )
            }
            Spacer(Modifier.height(4.dp))
            Text(
                text = "选择一台设备",
                style = MaterialTheme.typography.titleLarge,
                color = MaterialTheme.colorScheme.onSurface,
            )
            Text(
                text = "从左侧在线列表中选择设备，查看详情并发起远程控制。",
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                textAlign = TextAlign.Center,
            )
        }
    }
}

// ── 共用卡片 / 小部件 ───────────────────────────────────────────────────────

/** 平台图标头像：按平台着色的圆角图标砖。 */
@Composable
private fun PlatformAvatar(peer: PeerInfo, size: Dp = 46.dp) {
    val tint = platformTint(peer.platform)
    Box(
        modifier = Modifier
            .size(size)
            .background(tint.copy(alpha = 0.15f), RoundedCornerShape(size * 0.3f)),
        contentAlignment = Alignment.Center,
    ) {
        Icon(
            imageVector = platformIcon(peer.platform),
            contentDescription = null,
            tint = tint,
            modifier = Modifier.size(size * 0.48f),
        )
    }
}

/** 设备副信息行：平台胶囊 + 显示器数。 */
@Composable
private fun PeerMetaRow(
    peer: PeerInfo,
    detailColor: Color = MaterialTheme.colorScheme.onSurfaceVariant,
) {
    Row(
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        if (peer.platform.isNotBlank()) {
            val tint = platformTint(peer.platform)
            Pill(
                text = platformLabel(peer.platform),
                color = tint.copy(alpha = 0.15f),
                contentColor = tint,
            )
        }
        Text(
            text = peerMetaText(peer),
            style = MaterialTheme.typography.bodySmall,
            color = detailColor,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

private fun peerMetaText(peer: PeerInfo): String = buildList {
    add("${peer.displays} 个显示器")
}.joinToString(" · ")

/** 行为召唤小胶囊：可连接时用主色浅底，不可用时降为中性底色。 */
@Composable
private fun ConnectPill(enabled: Boolean) {
    val rt = LocalRt.current
    Surface(
        shape = RoundedCornerShape(50),
        color = if (enabled) rt.accentSoft else MaterialTheme.colorScheme.surfaceContainerHigh,
        contentColor = if (enabled) {
            MaterialTheme.colorScheme.primary
        } else {
            MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.6f)
        },
    ) {
        Text(
            text = if (enabled) "连接" else "不可用",
            style = MaterialTheme.typography.labelLarge,
            modifier = Modifier.padding(horizontal = 14.dp, vertical = 7.dp),
            maxLines = 1,
        )
    }
}

/**
 * 顶部主状态卡：渐变底 + 连接状态 + 本机身份摘要。
 *
 * 整页唯一的「控制通道状态」出口；顶部标题栏不再重复显示状态文案。
 */
@Composable
private fun ConnectionHero(
    state: ControllerState,
    prefs: Prefs,
    modifier: Modifier = Modifier,
) {
    val rt = LocalRt.current
    val shape = RoundedCornerShape(24.dp)
    val dotColor = heroStatusColor(state)
    val connected = state.connection == "connected"
    val headline = when {
        connected && state.peers.isNotEmpty() -> "${state.peers.size} 台设备在线"
        connected -> "已连接服务器"
        state.connection == "connecting" -> "正在连接服务器"
        state.connection == "disconnected" -> "连接已断开"
        state.connection == "rejected" -> "注册被拒绝"
        state.connection == "stopped" -> "宿主已停止"
        else -> "宿主未启动"
    }
    val caption = when {
        connected && state.peers.isNotEmpty() -> "控制通道已就绪，选择设备即可发起远程控制。"
        connected -> "控制通道已就绪，等待被控端上线。"
        state.connection == "connecting" -> "正在注册本机客户端名，请稍候…"
        state.connection == "disconnected" -> "宿主正在自动重连；若长时间无响应，请检查服务器地址与网络。"
        state.connection == "rejected" -> "服务端拒绝了本机注册，请在设置中核对客户端名与 Token。"
        else -> "请前往设置填写服务器信息并启动宿主。"
    }
    val meta = buildList {
        prefs.server.takeIf { it.isNotBlank() }?.let { add("服务器 $it") }
        prefs.clientName.takeIf { it.isNotBlank() }?.let { add("本机 $it") }
    }.joinToString("  ·  ")

    val error = friendlyErrorText(
        state.error ?: state.reason?.takeIf {
            state.connection == "disconnected" || state.connection == "rejected"
        },
    )

    Box(
        modifier = modifier
            .fillMaxWidth()
            .clip(shape)
            .background(Brush.linearGradient(listOf(rt.heroStart, rt.heroEnd)))
            .border(1.dp, rt.heroBorder, shape),
    ) {
        // 右上角柔光装饰（纯白低透明度，不影响文字对比度）。
        Box(
            Modifier
                .matchParentSize()
                .drawBehind {
                    // 径向渐隐的柔光，避免出现硬边圆弧。
                    val radius = size.width * 0.55f
                    val center = Offset(size.width * 0.98f, -size.height * 0.1f)
                    drawCircle(
                        brush = Brush.radialGradient(
                            colors = listOf(Color.White.copy(alpha = 0.12f), Color.Transparent),
                            center = center,
                            radius = radius,
                        ),
                        radius = radius,
                        center = center,
                    )
                },
        )
        Column(
            modifier = Modifier.padding(20.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Surface(
                shape = RoundedCornerShape(50),
                color = Color.White.copy(alpha = 0.14f),
                contentColor = Color.White,
            ) {
                Row(
                    modifier = Modifier.padding(start = 6.dp, end = 12.dp, top = 4.dp, bottom = 4.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    StatusDot(dotColor, size = 7.dp)
                    Spacer(Modifier.width(2.dp))
                    Text(
                        text = connectionShortText(state),
                        style = MaterialTheme.typography.labelMedium,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
            Text(
                text = headline,
                style = MaterialTheme.typography.headlineMedium,
                color = Color.White,
            )
            Text(
                text = caption,
                style = MaterialTheme.typography.bodyMedium,
                color = Color.White.copy(alpha = 0.8f),
            )
            if (meta.isNotEmpty()) {
                Text(
                    text = meta,
                    style = MaterialTheme.typography.labelMedium,
                    color = Color.White.copy(alpha = 0.62f),
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            if (!error.isNullOrBlank()) {
                HeroNotice(
                    icon = Icons.Rounded.ErrorOutline,
                    text = error,
                    container = Color(0x38FF6B6B),
                    contentColor = Color(0xFFFFD9D9),
                )
            }
            if (state.capability == false) {
                HeroNotice(
                    icon = Icons.Rounded.Info,
                    text = "服务端未启用远程控制中继，在线设备列表会一直为空。",
                    container = Color(0x38FFB547),
                    contentColor = Color(0xFFFFE4BC),
                )
            }
        }
    }
}

@Composable
private fun HeroNotice(
    icon: androidx.compose.ui.graphics.vector.ImageVector,
    text: String,
    container: Color,
    contentColor: Color,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .background(container, RoundedCornerShape(12.dp))
            .padding(horizontal = 10.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Icon(icon, contentDescription = null, tint = contentColor, modifier = Modifier.size(16.dp))
        Text(
            text = text,
            style = MaterialTheme.typography.bodySmall,
            color = contentColor,
            modifier = Modifier.weight(1f),
        )
    }
}

/** 渐变卡上的状态点颜色（亮色系，保证在深蓝渐变上清晰）。 */
private fun heroStatusColor(state: ControllerState): Color = when (state.connection) {
    "connected" -> Color(0xFF5CF0B0)
    "connecting" -> Color(0xFFFFD166)
    "disconnected", "rejected" -> Color(0xFFFF9B9B)
    else -> Color(0xFFC9D5E6)
}

/** 空状态：图标 + 一句说明 + 三条排查提示（或去设置入口）。 */
@Composable
private fun EmptyPeers(state: ControllerState, onOpenSettings: () -> Unit) {
    val connected = state.connection == "connected"
    RtCard(
        modifier = Modifier.fillMaxWidth(),
        containerColor = MaterialTheme.colorScheme.surfaceContainerLow,
        contentPadding = PaddingValues(20.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            IconTile(
                icon = Icons.Rounded.DevicesOther,
                size = 48.dp,
                iconSize = 24.dp,
                container = MaterialTheme.colorScheme.surfaceContainerHigh,
                tint = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Spacer(Modifier.width(14.dp))
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(
                    text = "暂无可控设备",
                    style = MaterialTheme.typography.titleMedium,
                    color = MaterialTheme.colorScheme.onSurface,
                )
                Text(
                    text = if (connected) "在线设备会实时出现在这里" else "控制通道未连接",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
        if (connected) {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                TipRow("1", "被控端已上线，并开启「允许被远程控制」")
                TipRow("2", "服务端已启用远程控制中继")
                TipRow("3", "两台设备连接同一台服务器")
            }
        } else {
            SecondaryButton(
                text = "前往设置",
                onClick = onOpenSettings,
                icon = Icons.Rounded.Settings,
                modifier = Modifier.fillMaxWidth(),
            )
        }
    }
}

@Composable
private fun TipRow(index: String, text: String) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        Box(
            modifier = Modifier
                .size(22.dp)
                .background(LocalRt.current.accentSoft, CircleShape),
            contentAlignment = Alignment.Center,
        ) {
            Text(
                text = index,
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.primary,
                fontWeight = FontWeight.Bold,
            )
        }
        Spacer(Modifier.width(10.dp))
        Text(
            text = text,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

/** 会话等待确认 / 建立数据面期间的全屏进度视图。 */
@Composable
private fun PendingSessionView(
    state: ControllerState,
    onCancel: () -> Unit,
    modifier: Modifier = Modifier,
    bottomInset: Dp = 0.dp,
) {
    val target = state.target?.takeIf { it.isNotBlank() }
    val peer = target?.let { t -> state.peers.firstOrNull { it.clientName == t || it.label == t } }
    val awaiting = state.session == "awaiting_approval"
    val title = target ?: "远程设备"
    val hint = if (awaiting) {
        "请在被控端电脑上点击「允许」，45 秒内未确认将自动拒绝。"
    } else {
        "正在协商打洞 / 直连 / 中继，通常 1–5 秒。"
    }
    Box(modifier.padding(bottom = bottomInset), contentAlignment = Alignment.Center) {
        Column(
            modifier = Modifier
                .widthIn(max = 420.dp)
                .padding(24.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Box(contentAlignment = Alignment.Center) {
                CircularProgressIndicator(
                    modifier = Modifier.size(112.dp),
                    strokeWidth = 3.dp,
                    color = MaterialTheme.colorScheme.primary,
                    trackColor = LocalRt.current.track,
                )
                if (peer != null) {
                    PlatformAvatar(peer = peer, size = 68.dp)
                } else {
                    IconTile(
                        icon = Icons.Rounded.Monitor,
                        size = 68.dp,
                        iconSize = 32.dp,
                        shape = RoundedCornerShape(20.dp),
                    )
                }
            }
            Spacer(Modifier.height(10.dp))
            Text(
                text = title,
                style = MaterialTheme.typography.headlineSmall,
                color = MaterialTheme.colorScheme.onSurface,
                textAlign = TextAlign.Center,
            )
            StatusPill(
                text = if (awaiting) "等待被控端确认" else "正在建立数据通道",
                color = MaterialTheme.colorScheme.primary,
                container = LocalRt.current.accentSoft,
            )
            Text(
                text = hint,
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                textAlign = TextAlign.Center,
            )
            Spacer(Modifier.height(8.dp))
            SecondaryButton(
                text = "取消连接",
                onClick = onCancel,
                icon = Icons.Rounded.Close,
                contentColor = LocalRt.current.danger,
                borderColor = LocalRt.current.danger.copy(alpha = 0.4f),
            )
        }
    }
}
