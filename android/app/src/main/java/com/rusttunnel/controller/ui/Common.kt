package com.rusttunnel.controller.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Computer
import androidx.compose.material.icons.rounded.DesktopWindows
import androidx.compose.material.icons.rounded.LaptopMac
import androidx.compose.material.icons.rounded.PhoneAndroid
import androidx.compose.material.icons.rounded.Terminal
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.rusttunnel.controller.model.ControllerState

// ── 品牌标识 ────────────────────────────────────────────────────────────────

/**
 * 品牌标记：蓝紫渐变圆角方块 + 白色「隧道环 + 箭头」。
 *
 * 用 Canvas 现画，任意尺寸都清晰；与启动图标（`ic_launcher_foreground`）同一图形语言。
 */
@Composable
fun BrandMark(modifier: Modifier = Modifier, size: Dp = 36.dp) {
    val shape = RoundedCornerShape(size * 0.3f)
    Canvas(
        modifier = modifier
            .size(size)
            .clip(shape)
            .background(
                Brush.linearGradient(
                    listOf(Color(0xFF4C9AFF), Color(0xFF7B61FF)),
                ),
            ),
    ) {
        val s = this.size.minDimension
        val center = Offset(this.size.width / 2f, this.size.height / 2f)
        val ringRadius = s * 0.255f
        drawCircle(
            color = Color.White,
            radius = ringRadius,
            center = center,
            style = Stroke(width = s * 0.075f),
        )
        // 穿过环的向右箭头（>）
        val arrow = Path().apply {
            moveTo(center.x - s * 0.085f, center.y - s * 0.125f)
            lineTo(center.x + s * 0.075f, center.y)
            lineTo(center.x - s * 0.085f, center.y + s * 0.125f)
        }
        drawPath(
            path = arrow,
            color = Color.White,
            style = Stroke(
                width = s * 0.095f,
                cap = StrokeCap.Round,
                join = StrokeJoin.Round,
            ),
        )
    }
}

// ── 基础布局件 ──────────────────────────────────────────────────────────────

/**
 * 统一卡片：20dp 圆角、细描边分层、可点击时带涟漪。
 */
@Composable
fun RtCard(
    modifier: Modifier = Modifier,
    onClick: (() -> Unit)? = null,
    enabled: Boolean = true,
    containerColor: Color = MaterialTheme.colorScheme.surfaceContainerLow,
    contentColor: Color = MaterialTheme.colorScheme.onSurface,
    borderColor: Color = LocalRt.current.hairline,
    shape: RoundedCornerShape = RoundedCornerShape(20.dp),
    contentPadding: PaddingValues = PaddingValues(16.dp),
    verticalArrangement: Arrangement.Vertical = Arrangement.spacedBy(12.dp),
    content: @Composable ColumnScope.() -> Unit,
) {
    val clickModifier = if (onClick != null) {
        Modifier
            .clip(shape)
            .clickable(enabled = enabled, role = Role.Button, onClick = onClick)
    } else {
        Modifier
    }
    Surface(
        modifier = modifier.then(clickModifier),
        shape = shape,
        color = containerColor,
        contentColor = contentColor,
        border = if (borderColor == Color.Transparent) null else BorderStroke(1.dp, borderColor),
    ) {
        Column(
            modifier = Modifier.padding(contentPadding),
            verticalArrangement = verticalArrangement,
            content = content,
        )
    }
}

/** 44dp 的图标砖：柔和底色 + 图标，用于列表项 / 设置分组 / 空状态。 */
@Composable
fun IconTile(
    icon: ImageVector,
    modifier: Modifier = Modifier,
    tint: Color = MaterialTheme.colorScheme.primary,
    container: Color = LocalRt.current.accentSoft,
    size: Dp = 44.dp,
    iconSize: Dp = 22.dp,
    shape: RoundedCornerShape = RoundedCornerShape(size * 0.3f),
) {
    Box(
        modifier = modifier
            .size(size)
            .background(container, shape),
        contentAlignment = Alignment.Center,
    ) {
        Icon(
            imageVector = icon,
            contentDescription = null,
            tint = tint,
            modifier = Modifier.size(iconSize),
        )
    }
}

/** 圆形图标按钮（40dp 触控区 + 可选底色）。 */
@Composable
fun CircleIconButton(
    icon: ImageVector,
    contentDescription: String,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    container: Color = MaterialTheme.colorScheme.surfaceContainerHigh,
    tint: Color = MaterialTheme.colorScheme.onSurface,
    enabled: Boolean = true,
    size: Dp = 40.dp,
) {
    Box(
        modifier = modifier
            .size(size)
            .clip(CircleShape)
            .background(if (enabled) container else container.copy(alpha = 0.4f))
            .clickable(enabled = enabled, role = Role.Button, onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        Icon(
            imageVector = icon,
            contentDescription = contentDescription,
            tint = if (enabled) tint else tint.copy(alpha = 0.35f),
            modifier = Modifier.size(size * 0.5f),
        )
    }
}

/** 主按钮：52dp 高、16dp 圆角、实心主色（深色主题下为亮蓝底深字，对比度 ≥ 7:1）。 */
@Composable
fun PrimaryButton(
    text: String,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    loading: Boolean = false,
    icon: ImageVector? = null,
    container: Color = MaterialTheme.colorScheme.primary,
    contentColor: Color = MaterialTheme.colorScheme.onPrimary,
) {
    Button(
        onClick = onClick,
        enabled = enabled && !loading,
        modifier = modifier.height(52.dp),
        shape = RoundedCornerShape(16.dp),
        colors = ButtonDefaults.buttonColors(
            containerColor = container,
            contentColor = contentColor,
            disabledContainerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
            disabledContentColor = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.55f),
        ),
        contentPadding = PaddingValues(horizontal = 20.dp),
    ) {
        if (loading) {
            CircularProgressIndicator(
                modifier = Modifier.size(18.dp),
                strokeWidth = 2.dp,
                color = contentColor,
            )
            Spacer(Modifier.width(10.dp))
        } else if (icon != null) {
            Icon(icon, contentDescription = null, modifier = Modifier.size(18.dp))
            Spacer(Modifier.width(8.dp))
        }
        Text(text = text, style = MaterialTheme.typography.labelLarge)
    }
}

/** 次按钮：描边 + 中性底色。 */
@Composable
fun SecondaryButton(
    text: String,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    loading: Boolean = false,
    icon: ImageVector? = null,
    contentColor: Color = MaterialTheme.colorScheme.onSurface,
    borderColor: Color = MaterialTheme.colorScheme.outlineVariant,
) {
    OutlinedButton(
        onClick = onClick,
        enabled = enabled && !loading,
        modifier = modifier.height(52.dp),
        shape = RoundedCornerShape(16.dp),
        border = BorderStroke(1.dp, borderColor),
        colors = ButtonDefaults.outlinedButtonColors(
            containerColor = Color.Transparent,
            contentColor = contentColor,
            disabledContentColor = contentColor.copy(alpha = 0.4f),
        ),
        contentPadding = PaddingValues(horizontal = 20.dp),
    ) {
        if (loading) {
            CircularProgressIndicator(
                modifier = Modifier.size(18.dp),
                strokeWidth = 2.dp,
                color = contentColor,
            )
            Spacer(Modifier.width(10.dp))
        } else if (icon != null) {
            Icon(icon, contentDescription = null, modifier = Modifier.size(18.dp))
            Spacer(Modifier.width(8.dp))
        }
        Text(text = text, style = MaterialTheme.typography.labelLarge)
    }
}

// ── 弹窗 ────────────────────────────────────────────────────────────────────

/** 弹窗语义色调：确认操作的危险程度（图标砖配色与主按钮颜色）。 */
enum class RtTone {
    Primary,
    Danger,
    Neutral,
}

/**
 * 统一风格弹窗（替代裸 Material `AlertDialog`）：
 *
 * - 24dp 圆角 + 抬升面 + 细描边；头部 42dp 图标砖 + 标题；
 * - 正文弱色、行高放宽；`content` 可插入自定义内容（如手势说明的滚动列表）；
 * - 底部按钮右对齐：次按钮「取消」在左、主操作在右（Windows/桌面端一致的确认顺序），
 *   危险操作主按钮用错误色。
 *
 * @param dismissLabel 传 `null` 时只显示单个确认按钮（提示型弹窗）。
 */
@Composable
fun RtDialog(
    icon: ImageVector,
    title: String,
    confirmLabel: String,
    onConfirm: () -> Unit,
    onDismiss: () -> Unit,
    modifier: Modifier = Modifier,
    message: String? = null,
    tone: RtTone = RtTone.Primary,
    dismissLabel: String? = "取消",
    content: (@Composable ColumnScope.() -> Unit)? = null,
) {
    val rt = LocalRt.current
    val scheme = MaterialTheme.colorScheme
    val iconContainer = when (tone) {
        RtTone.Danger -> rt.dangerContainer
        RtTone.Neutral -> scheme.surfaceContainerHighest
        RtTone.Primary -> rt.accentSoft
    }
    val iconTint = when (tone) {
        RtTone.Danger -> rt.danger
        RtTone.Neutral -> scheme.onSurfaceVariant
        RtTone.Primary -> scheme.primary
    }
    val confirmContainer = if (tone == RtTone.Danger) scheme.error else scheme.primary
    val confirmContent = if (tone == RtTone.Danger) scheme.onError else scheme.onPrimary

    Dialog(
        onDismissRequest = onDismiss,
        properties = DialogProperties(usePlatformDefaultWidth = false),
    ) {
        Box(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 20.dp),
            contentAlignment = Alignment.Center,
        ) {
            Surface(
                modifier = modifier
                    .widthIn(max = 420.dp)
                    .fillMaxWidth(),
                shape = RoundedCornerShape(24.dp),
                color = scheme.surfaceContainerHigh,
                contentColor = scheme.onSurface,
                border = BorderStroke(1.dp, rt.hairline),
                tonalElevation = 0.dp,
                shadowElevation = 14.dp,
            ) {
                Column(
                    modifier = Modifier.padding(horizontal = 20.dp, vertical = 18.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        IconTile(
                            icon = icon,
                            tint = iconTint,
                            container = iconContainer,
                            size = 42.dp,
                            iconSize = 21.dp,
                        )
                        Spacer(Modifier.width(12.dp))
                        Text(
                            text = title,
                            style = MaterialTheme.typography.titleLarge,
                            color = scheme.onSurface,
                        )
                    }
                    if (message != null) {
                        Text(
                            text = message,
                            style = MaterialTheme.typography.bodyMedium,
                            color = scheme.onSurfaceVariant,
                        )
                    }
                    if (content != null) {
                        content()
                    }
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(top = 4.dp),
                        horizontalArrangement = Arrangement.spacedBy(10.dp, Alignment.End),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        if (dismissLabel != null) {
                            OutlinedButton(
                                onClick = onDismiss,
                                modifier = Modifier.height(44.dp),
                                shape = RoundedCornerShape(14.dp),
                                border = BorderStroke(1.dp, scheme.outlineVariant),
                                colors = ButtonDefaults.outlinedButtonColors(
                                    containerColor = Color.Transparent,
                                    contentColor = scheme.onSurface,
                                ),
                                contentPadding = PaddingValues(horizontal = 18.dp),
                            ) {
                                Text(dismissLabel, style = MaterialTheme.typography.labelLarge)
                            }
                        }
                        Button(
                            onClick = onConfirm,
                            modifier = Modifier.height(44.dp),
                            shape = RoundedCornerShape(14.dp),
                            colors = ButtonDefaults.buttonColors(
                                containerColor = confirmContainer,
                                contentColor = confirmContent,
                            ),
                            contentPadding = PaddingValues(horizontal = 20.dp),
                        ) {
                            Text(confirmLabel, style = MaterialTheme.typography.labelLarge)
                        }
                    }
                }
            }
        }
    }
}

// ── 状态指示 ────────────────────────────────────────────────────────────────

/** 状态圆点：外圈柔光环 + 实心点，比裸圆点更精致也更容易在深色底上辨认。 */
@Composable
fun StatusDot(color: Color, modifier: Modifier = Modifier, size: Dp = 8.dp) {
    Box(
        modifier = modifier
            .size(size + 8.dp)
            .background(color.copy(alpha = 0.18f), CircleShape),
        contentAlignment = Alignment.Center,
    ) {
        Box(
            modifier = Modifier
                .size(size)
                .background(color, CircleShape),
        )
    }
}

/** 状态胶囊：圆点 + 文案，底色为状态色的低透明度染色。 */
@Composable
fun StatusPill(
    text: String,
    color: Color,
    modifier: Modifier = Modifier,
    container: Color = color.copy(alpha = 0.14f),
    contentColor: Color = color,
) {
    Surface(
        modifier = modifier,
        shape = RoundedCornerShape(50),
        color = container,
        contentColor = contentColor,
    ) {
        Row(
            modifier = Modifier.padding(start = 6.dp, end = 12.dp, top = 4.dp, bottom = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            StatusDot(color, size = 7.dp)
            Spacer(Modifier.width(2.dp))
            Text(
                text = text,
                style = MaterialTheme.typography.labelMedium,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

/** 小圆角标签（平台名、数量等）。 */
@Composable
fun Pill(
    text: String,
    modifier: Modifier = Modifier,
    color: Color = MaterialTheme.colorScheme.surfaceContainerHigh,
    contentColor: Color = MaterialTheme.colorScheme.onSurfaceVariant,
) {
    Surface(
        modifier = modifier,
        shape = RoundedCornerShape(50),
        color = color,
        contentColor = contentColor,
    ) {
        Text(
            text = text,
            style = MaterialTheme.typography.labelSmall,
            modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
            maxLines = 1,
        )
    }
}

/** 分区标题行：标题 + 可选数量胶囊 + 右侧操作。 */
@Composable
fun SectionHeader(
    title: String,
    modifier: Modifier = Modifier,
    count: String? = null,
    trailing: (@Composable () -> Unit)? = null,
) {
    Row(
        modifier = modifier
            .fillMaxWidth()
            .padding(top = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = title,
            style = MaterialTheme.typography.titleMedium,
            color = MaterialTheme.colorScheme.onSurface,
        )
        if (count != null) {
            Spacer(Modifier.width(8.dp))
            Pill(
                text = count,
                color = LocalRt.current.accentSoft,
                contentColor = MaterialTheme.colorScheme.primary,
            )
        }
        if (trailing != null) {
            Spacer(Modifier.weight(1f))
            trailing()
        }
    }
}

/** 键值信息行（等宽值可选）。 */
@Composable
fun InfoRow(
    label: String,
    value: String,
    modifier: Modifier = Modifier,
    labelWidth: Dp = 84.dp,
    mono: Boolean = false,
) {
    Row(
        modifier = modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.width(labelWidth),
        )
        Text(
            text = value,
            style = MaterialTheme.typography.bodyMedium.merge(
                if (mono) TextStyleMono else TabularNums,
            ),
            color = MaterialTheme.colorScheme.onSurface,
            modifier = Modifier.weight(1f),
        )
    }
}

private val TextStyleMono = TextStyle(
    fontFamily = FontFamily.Monospace,
    fontSize = 13.sp,
    letterSpacing = 0.2.sp,
)

/** 设置开关行。 */
@Composable
fun SwitchRow(
    title: String,
    subtitle: String,
    checked: Boolean,
    enabled: Boolean = true,
    onCheckedChange: (Boolean) -> Unit,
    modifier: Modifier = Modifier,
) {
    Row(
        modifier = modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(
            modifier = Modifier.weight(1f),
            verticalArrangement = Arrangement.spacedBy(2.dp),
        ) {
            Text(
                text = title,
                style = MaterialTheme.typography.bodyLarge,
                fontWeight = FontWeight.Medium,
                color = if (enabled) {
                    MaterialTheme.colorScheme.onSurface
                } else {
                    MaterialTheme.colorScheme.onSurface.copy(alpha = 0.45f)
                },
            )
            Text(
                text = subtitle,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Spacer(Modifier.width(12.dp))
        Switch(
            checked = checked,
            enabled = enabled,
            onCheckedChange = onCheckedChange,
            colors = SwitchDefaults.colors(
                checkedThumbColor = MaterialTheme.colorScheme.onPrimary,
                checkedTrackColor = MaterialTheme.colorScheme.primary,
                checkedBorderColor = Color.Transparent,
                uncheckedThumbColor = MaterialTheme.colorScheme.outline,
                uncheckedTrackColor = MaterialTheme.colorScheme.surfaceContainerHighest,
                uncheckedBorderColor = MaterialTheme.colorScheme.outline.copy(alpha = 0.5f),
                disabledUncheckedThumbColor = MaterialTheme.colorScheme.outline.copy(alpha = 0.4f),
                disabledUncheckedTrackColor = MaterialTheme.colorScheme.surfaceContainerHigh,
                disabledUncheckedBorderColor = Color.Transparent,
                disabledCheckedThumbColor = MaterialTheme.colorScheme.onPrimary.copy(alpha = 0.5f),
                disabledCheckedTrackColor = MaterialTheme.colorScheme.primary.copy(alpha = 0.35f),
            ),
        )
    }
}

// ── 平台图标 ────────────────────────────────────────────────────────────────

/** 平台名 → 展示名（统一成品牌写法，未知平台原样返回）。 */
fun platformLabel(platform: String): String {
    val p = platform.lowercase()
    return when {
        p.contains("win") -> "Windows"
        p.contains("mac") || p.contains("darwin") || p.contains("osx") -> "macOS"
        p.contains("linux") || p.contains("unix") -> "Linux"
        p.contains("android") -> "Android"
        else -> platform
    }
}

/** 平台名 → 图标（大小写 / 别名都容错）。 */
fun platformIcon(platform: String): ImageVector {
    val p = platform.lowercase()
    return when {
        p.contains("win") -> Icons.Rounded.DesktopWindows
        p.contains("mac") || p.contains("darwin") || p.contains("osx") -> Icons.Rounded.LaptopMac
        p.contains("linux") || p.contains("unix") -> Icons.Rounded.Terminal
        p.contains("android") -> Icons.Rounded.PhoneAndroid
        else -> Icons.Rounded.Computer
    }
}

/** 平台名 → 图标砖配色（取品牌色，暗亮主题通用）。 */
@Composable
fun platformTint(platform: String): Color {
    val p = platform.lowercase()
    return when {
        p.contains("win") -> Color(0xFF5AA7FF)
        p.contains("mac") || p.contains("darwin") || p.contains("osx") -> Color(0xFFB7A7FF)
        p.contains("linux") || p.contains("unix") -> Color(0xFF5EDCF2)
        p.contains("android") -> Color(0xFF6FE39A)
        else -> MaterialTheme.colorScheme.primary
    }
}

// ── 状态文案 / 颜色 ─────────────────────────────────────────────────────────

/** 控制通道状态文案（完整句，用于主状态区）。 */
fun connectionText(state: ControllerState): String = when (state.connection) {
    "connecting" -> "正在连接服务器…"
    "connected" -> "已连接服务器"
    "disconnected" -> "连接已断开，正在自动重连"
    "rejected" -> "注册被拒绝"
    "stopped" -> "宿主已停止"
    else -> "未启动"
}

/** 控制通道状态短标签（用于状态胶囊）。 */
fun connectionShortText(state: ControllerState): String = when (state.connection) {
    "connecting" -> "连接中"
    "connected" -> "已连接"
    "disconnected" -> "重连中"
    "rejected" -> "被拒绝"
    "stopped" -> "已停止"
    else -> "未启动"
}

/** 控制通道状态色（随主题微调：浅色下用更深的绿/琥珀以保证对比度）。 */
@Composable
fun connectionColor(state: ControllerState): Color {
    val rt = LocalRt.current
    val dark = MaterialTheme.colorScheme.background.luminance() < 0.5f
    return when (state.connection) {
        "connected" -> rt.success
        "connecting" -> if (dark) rt.warning else Color(0xFFB45309)
        "disconnected", "rejected" -> rt.danger
        else -> MaterialTheme.colorScheme.onSurfaceVariant
    }
}

private fun Color.luminance(): Float = 0.299f * red + 0.587f * green + 0.114f * blue

/**
 * 把底层英文/系统错误翻译成用户能看懂的提示。
 *
 * 典型来源：控制通道断线时客户端上报的 `IO error: Connection reset by peer (os error 104)`、
 * `io error: ...`、TLS 握手失败、连接超时等。原始终端错误直接甩到界面上（「IO error」）
 * 对用户没有意义，也会在重连期间一直挂在状态卡里；这里统一归一为「网络连接中断」类文案，
 * 原始信息仍打到 logcat（tag `rt_conn`）方便排查。未命中映射的文案原样返回。
 */
fun friendlyErrorText(raw: String?): String? {
    val text = raw?.trim().orEmpty()
    if (text.isEmpty()) return null
    val lower = text.lowercase()
    val networkDown = lower.contains("io error") ||
        lower.contains("os error") ||
        lower.contains("connection reset") ||
        lower.contains("connection aborted") ||
        lower.contains("broken pipe") ||
        lower.contains("unexpected eof") ||
        lower.contains("connection closed by peer") ||
        lower.contains("closed during register") ||
        lower.contains("connection refused") ||
        lower.contains("network is unreachable") ||
        lower.contains("host is unreachable") ||
        lower.contains("failed to lookup address") ||
        lower.contains("dns error") ||
        lower.contains("tls handshake") ||
        lower.contains("timed out") ||
        lower.contains("timeout")
    if (!networkDown) return text
    android.util.Log.i("rt_conn", "底层错误：$text")
    return if (lower.contains("heartbeat") || text.contains("心跳超时")) {
        "对端长时间无响应，连接已中断"
    } else {
        "网络连接中断，正在自动重连…"
    }
}

/** 会话状态文案（设备列表页的进度条区域）。 */
fun sessionText(state: ControllerState): String = when (state.session) {
    "awaiting_approval" -> "等待被控端确认…"
    "connecting" -> "已确认，正在建立数据面…"
    "active" -> "已连接${state.target?.let { "：$it" }.orEmpty()}"
    "ended" -> "已断开${state.reason?.let { "：${friendlyErrorText(it)}" }.orEmpty()}"
    else -> "无会话"
}

/** 协商出的编码器名。 */
fun codecText(codec: String?): String = when (codec) {
    "vp9" -> "VP9 4:4:4（软件）"
    "h264" -> "H.264 4:2:0"
    "h265" -> "H.265 4:2:0"
    null, "" -> "—"
    else -> codec
}

/** 路径的中文名。 */
fun pathText(path: String?): String = when (path) {
    "punch" -> "P2P"
    "direct" -> "直连"
    "relay" -> "中继"
    null, "" -> "—"
    else -> path
}

/** 协议 v9 光标形状（判别式见 `crates/remote/src/screen.rs`）。 */
fun cursorText(shape: Int): String = when (shape) {
    0 -> "箭头"
    1 -> "文本"
    2 -> "手型"
    3 -> "十字"
    4 -> "忙"
    5 -> "后台忙"
    6 -> "帮助"
    7 -> "上下调整"
    8 -> "左右调整"
    9 -> "左上-右下"
    10 -> "右上-左下"
    11 -> "四向移动"
    12 -> "禁止"
    13 -> "向上箭头"
    14 -> "未知"
    15 -> "隐藏"
    else -> "—"
}

// ── 剪贴板 ──────────────────────────────────────────────────────────────────

/** 把文本写进本机剪贴板。 */
fun copyTextToClipboard(context: Context, text: String) {
    val manager = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
    manager.setPrimaryClip(ClipData.newPlainText("Rust Tunnel", text))
}

/** 读取本机剪贴板文本（空/非文本时返回 `null`）。 */
fun readClipboardText(context: Context): String? {
    val manager = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
    val clip = manager.primaryClip ?: return null
    if (clip.itemCount == 0) return null
    val text = clip.getItemAt(0).coerceToText(context)?.toString().orEmpty()
    return text.takeIf { it.isNotEmpty() }
}
