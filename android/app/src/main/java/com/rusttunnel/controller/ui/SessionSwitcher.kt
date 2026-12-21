package com.rusttunnel.controller.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.SwapHoriz
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.rusttunnel.controller.model.RemoteSession

// ── 会话状态文案 / 颜色（多开切换条与切换面板共用） ─────────────────────────

/** 会话状态色：已连接绿、等待/建立中琥珀、其余弱色。 */
@Composable
fun sessionStateColor(session: RemoteSession): Color {
    val rt = LocalRt.current
    return when (session.state) {
        "active" -> rt.success
        "negotiating", "connecting" -> rt.warning
        else -> MaterialTheme.colorScheme.onSurfaceVariant
    }
}

/** 会话状态短文案。 */
fun sessionStateText(session: RemoteSession): String = when (session.state) {
    "active" -> "已连接"
    "connecting" -> "建立中"
    "negotiating" -> "等待确认"
    "ended" -> "已结束"
    else -> session.state
}

/** 会话模式短文案（未知模式返回 null）。 */
fun sessionModeText(mode: String?): String? = when (mode?.lowercase()) {
    "control" -> "完全控制"
    "view_only" -> "仅观看"
    "file_transfer" -> "仅文件"
    else -> null
}

/** 会话延迟文案（无样本返回 null）。 */
fun sessionLatencyText(session: RemoteSession): String? =
    session.latencyMs?.let { "$it ms" }

// ── 设备页：横向会话切换条 ──────────────────────────────────────────────────

/**
 * 会话切换条：横向滚动的会话 chip（状态点 + 设备名 + 延迟 + 焦点高亮 + 断开 ✕）。
 *
 * 点 chip 切焦点并进入会话页（焦点会话 active 时 AppRoot 自动展示 SessionScreen）；
 * 尾部 ✕ 只断开这一条会话，其余会话保持运行。
 */
@Composable
fun SessionSwitchStrip(
    sessions: List<RemoteSession>,
    onSelect: (RemoteSession) -> Unit,
    onDisconnect: (RemoteSession) -> Unit,
    modifier: Modifier = Modifier,
) {
    if (sessions.isEmpty()) return
    LazyRow(
        modifier = modifier.fillMaxWidth(),
        contentPadding = PaddingValues(horizontal = 16.dp),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        items(sessions, key = { it.sessionId }) { session ->
            SessionChip(
                session = session,
                onSelect = { onSelect(session) },
                onDisconnect = { onDisconnect(session) },
            )
        }
    }
}

@Composable
private fun SessionChip(
    session: RemoteSession,
    onSelect: () -> Unit,
    onDisconnect: () -> Unit,
) {
    val rt = LocalRt.current
    val scheme = MaterialTheme.colorScheme
    val stateColor = sessionStateColor(session)
    Surface(
        onClick = onSelect,
        shape = RoundedCornerShape(50),
        color = if (session.focused) rt.accentSoft else scheme.surfaceContainerHigh,
        contentColor = if (session.focused) scheme.primary else scheme.onSurface,
        border = BorderStroke(
            1.dp,
            if (session.focused) scheme.primary.copy(alpha = 0.65f) else rt.hairline,
        ),
    ) {
        Row(
            modifier = Modifier.padding(start = 10.dp, end = 4.dp, top = 4.dp, bottom = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            StatusDot(stateColor, size = 6.dp)
            Spacer(Modifier.width(6.dp))
            Text(
                text = session.label,
                style = MaterialTheme.typography.labelLarge,
                fontWeight = if (session.focused) FontWeight.SemiBold else FontWeight.Medium,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.widthIn(max = 150.dp),
            )
            sessionLatencyText(session)?.let { latency ->
                Spacer(Modifier.width(6.dp))
                Text(
                    text = latency,
                    style = MaterialTheme.typography.labelSmall.merge(TabularNums),
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                )
            }
            Spacer(Modifier.width(2.dp))
            Box(
                modifier = Modifier
                    .size(28.dp)
                    .clip(RoundedCornerShape(50))
                    .clickable(role = Role.Button, onClick = onDisconnect),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = Icons.Rounded.Close,
                    contentDescription = "断开 ${session.label}",
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.size(14.dp),
                )
            }
        }
    }
}

// ── 会话页：切换面板 / 浮层入口 ─────────────────────────────────────────────

/**
 * 会话切换覆盖层（会话页）：列出全部会话（状态点 + 设备名 + 模式 + 状态 + 延迟 +
 * 传输路径 + 「当前」标记 + 断开 ✕）。
 *
 * 覆盖层的底色/描边沿用会话页玻璃质感；点击自身空白不关闭（由外层的遮罩处理关闭），
 * 点某一行切换焦点、点 ✕ 断开该会话。
 */
@Composable
fun SessionSwitcherPanel(
    sessions: List<RemoteSession>,
    onSelect: (RemoteSession) -> Unit,
    onDisconnect: (RemoteSession) -> Unit,
    modifier: Modifier = Modifier,
) {
    val rt = LocalRt.current
    Surface(
        modifier = modifier
            .widthIn(max = 460.dp)
            .fillMaxWidth()
            // 吞掉面板空白处的点击，避免穿透到底下关闭遮罩（行/✕ 自己的点击仍优先生效）。
            .clickable(
                interactionSource = remember { MutableInteractionSource() },
                indication = null,
                onClick = {},
            ),
        shape = RoundedCornerShape(24.dp),
        color = rt.glassStrong,
        contentColor = Color.White,
        border = BorderStroke(1.dp, rt.glassBorder),
        shadowElevation = 14.dp,
    ) {
        Column(Modifier.padding(vertical = 10.dp)) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 16.dp, vertical = 6.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Icon(
                    imageVector = Icons.Rounded.SwapHoriz,
                    contentDescription = null,
                    tint = Color.White.copy(alpha = 0.85f),
                    modifier = Modifier.size(18.dp),
                )
                Spacer(Modifier.width(8.dp))
                Text(
                    text = "切换会话（${sessions.size}）",
                    style = MaterialTheme.typography.titleSmall,
                    color = Color.White,
                )
            }
            Column(
                modifier = Modifier
                    .heightIn(max = 420.dp)
                    .verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(2.dp),
            ) {
                sessions.forEach { session ->
                    SessionPanelRow(
                        session = session,
                        onClick = { onSelect(session) },
                        onDisconnect = { onDisconnect(session) },
                    )
                }
            }
        }
    }
}

@Composable
private fun SessionPanelRow(
    session: RemoteSession,
    onClick: () -> Unit,
    onDisconnect: () -> Unit,
) {
    val rt = LocalRt.current
    val stateColor = sessionStateColor(session)
    val background = if (session.focused) {
        MaterialTheme.colorScheme.primary.copy(alpha = 0.18f)
    } else {
        Color.Transparent
    }
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 8.dp)
            .clip(RoundedCornerShape(16.dp))
            .background(background)
            .clickable(role = Role.Button, onClick = onClick)
            .padding(start = 10.dp, end = 4.dp, top = 8.dp, bottom = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        StatusDot(stateColor, size = 7.dp)
        Spacer(Modifier.width(8.dp))
        Column(
            modifier = Modifier.weight(1f),
            verticalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text(
                    text = session.label,
                    style = MaterialTheme.typography.titleSmall,
                    color = Color.White,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f, fill = false),
                )
                if (session.focused) {
                    Spacer(Modifier.width(6.dp))
                    Pill(
                        text = "当前",
                        color = MaterialTheme.colorScheme.primary.copy(alpha = 0.28f),
                        contentColor = MaterialTheme.colorScheme.primary,
                    )
                }
            }
            Text(
                text = listOfNotNull(
                    sessionModeText(session.mode),
                    sessionStateText(session),
                    sessionLatencyText(session),
                    session.transport?.let { pathText(it) },
                ).joinToString(" · "),
                style = MaterialTheme.typography.labelSmall,
                color = Color.White.copy(alpha = 0.68f),
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
        Spacer(Modifier.width(6.dp))
        Box(
            modifier = Modifier
                .size(34.dp)
                .clip(RoundedCornerShape(50))
                .background(rt.danger.copy(alpha = 0.18f))
                .clickable(role = Role.Button, onClick = onDisconnect),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                imageVector = Icons.Rounded.Close,
                contentDescription = "断开 ${session.label}",
                tint = Color(0xFFFFA8A8),
                modifier = Modifier.size(16.dp),
            )
        }
    }
}

/** 仅文件传输模式（没有底部工具条）时的会话切换浮层入口：玻璃胶囊 + 会话数。 */
@Composable
fun SessionSwitchTrigger(
    count: Int,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    selected: Boolean = false,
) {
    val rt = LocalRt.current
    Surface(
        onClick = onClick,
        modifier = modifier,
        shape = RoundedCornerShape(50),
        color = if (selected) {
            MaterialTheme.colorScheme.primary.copy(alpha = 0.35f)
        } else {
            rt.glass
        },
        contentColor = Color.White,
        border = BorderStroke(1.dp, rt.glassBorder),
        shadowElevation = 8.dp,
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Icon(
                imageVector = Icons.Rounded.SwapHoriz,
                contentDescription = null,
                tint = Color.White,
                modifier = Modifier.size(18.dp),
            )
            Spacer(Modifier.width(6.dp))
            Text(
                text = "会话 $count",
                style = MaterialTheme.typography.labelLarge,
                color = Color.White,
                maxLines = 1,
            )
        }
    }
}
