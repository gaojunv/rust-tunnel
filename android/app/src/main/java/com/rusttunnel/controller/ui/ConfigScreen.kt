package com.rusttunnel.controller.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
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
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.ArrowBack
import androidx.compose.material.icons.rounded.Bolt
import androidx.compose.material.icons.rounded.ContentPaste
import androidx.compose.material.icons.rounded.Dns
import androidx.compose.material.icons.rounded.ErrorOutline
import androidx.compose.material.icons.rounded.Info
import androidx.compose.material.icons.rounded.Lock
import androidx.compose.material.icons.rounded.PlayArrow
import androidx.compose.material.icons.rounded.Shield
import androidx.compose.material.icons.rounded.Stop
import androidx.compose.material.icons.rounded.Visibility
import androidx.compose.material.icons.rounded.VisibilityOff
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import com.rusttunnel.controller.BuildConfig
import com.rusttunnel.controller.HostController
import com.rusttunnel.controller.Native
import com.rusttunnel.controller.Prefs
import com.rusttunnel.controller.model.ControllerState
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * 配置页：服务器 / token / 客户端名 / TLS / 自动启动，以及宿主启动与停止。
 *
 * - 所有输入即时写入 SharedPreferences；宿主运行中连接相关字段锁定（修改需先停止）。
 * - 宽屏（[expanded]）两列：左「服务器」，右「安全 / 启动」；窄屏单列。
 * - 启动 / 停止主操作固定在底部操作坞，内容滚动时始终可达。
 */
@Composable
fun ConfigScreen(
    running: Boolean,
    canGoBack: Boolean,
    onBack: () -> Unit,
    onStarted: () -> Unit,
    onStopped: () -> Unit,
    expanded: Boolean = false,
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val prefs = remember { Prefs(context) }
    var server by remember { mutableStateOf(prefs.server) }
    var token by remember { mutableStateOf(prefs.token) }
    var clientName by remember { mutableStateOf(prefs.clientName) }
    var tls by remember { mutableStateOf(prefs.tls) }
    var insecure by remember { mutableStateOf(prefs.insecure) }
    var autoStart by remember { mutableStateOf(prefs.autoStart) }
    var autoReconnect by remember { mutableStateOf(prefs.autoReconnect) }
    var clipboardAutoSync by remember { mutableStateOf(prefs.clipboardAutoSync) }
    var preferH265 by remember { mutableStateOf(prefs.preferH265) }
    var prefer444 by remember { mutableStateOf(prefs.prefer444) }
    var showToken by remember { mutableStateOf(false) }
    var busy by remember { mutableStateOf(false) }
    var message by remember { mutableStateOf<String?>(null) }
    var confirmStop by remember { mutableStateOf(false) }
    val scope = rememberCoroutineScope()
    val state by HostController.state.collectAsState()

    val valid = server.isNotBlank() && token.isNotBlank() && clientName.isNotBlank()
    val canStart = valid && !running && !busy && Native.loaded

    BackHandler(enabled = canGoBack) { onBack() }

    fun startHost() {
        busy = true
        message = null
        scope.launch {
            val error = withContext(Dispatchers.IO) {
                HostController.start(
                    server = server,
                    token = token,
                    clientName = clientName,
                    tls = tls,
                    insecure = insecure,
                )
            }
            busy = false
            if (error == null) {
                onStarted()
            } else {
                message = error
            }
        }
    }

    fun stopHost() {
        busy = true
        message = null
        scope.launch {
            withContext(Dispatchers.IO) { HostController.stop() }
            busy = false
            onStopped()
        }
    }

    Column(
        modifier = modifier
            .fillMaxSize()
            .imePadding(),
    ) {
        ConfigTopBar(canGoBack = canGoBack, flat = expanded, onBack = onBack)
        // 自动重连进行中时在设置页顶部也显示提示条（可随时停止重连）。
        ReconnectNoticeBar()

        Box(
            modifier = Modifier
                .weight(1f)
                .fillMaxWidth(),
        ) {
            if (expanded) {
                Row(
                    modifier = Modifier
                        .fillMaxSize()
                        .padding(horizontal = 28.dp),
                    horizontalArrangement = Arrangement.spacedBy(20.dp),
                ) {
                    Column(
                        modifier = Modifier
                            .weight(1f)
                            .fillMaxHeight()
                            .verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(14.dp),
                    ) {
                        if (!Native.loaded) NativeMissingBanner()
                        if (running) LockNotice()
                        ServerCard(
                            server = server,
                            onServerChange = {
                                server = it
                                prefs.server = it
                            },
                            token = token,
                            onTokenChange = {
                                token = it
                                prefs.token = it
                            },
                            clientName = clientName,
                            onClientNameChange = {
                                clientName = it
                                prefs.clientName = it
                            },
                            showToken = showToken,
                            onToggleShowToken = { showToken = !showToken },
                            enabled = !running,
                        )
                        Spacer(Modifier.height(108.dp))
                    }
                    Column(
                        modifier = Modifier
                            .weight(1f)
                            .fillMaxHeight()
                            .verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(14.dp),
                    ) {
                        SecurityCard(
                            tls = tls,
                            onTlsChange = {
                                tls = it
                                prefs.tls = it
                            },
                            insecure = insecure,
                            onInsecureChange = {
                                insecure = it
                                prefs.insecure = it
                            },
                            enabled = !running,
                        )
                        AutoStartCard(
                            checked = autoStart,
                            onCheckedChange = {
                                autoStart = it
                                prefs.autoStart = it
                            },
                            autoReconnect = autoReconnect,
                            onAutoReconnectChange = {
                                autoReconnect = it
                                prefs.autoReconnect = it
                            },
                        )
                        SessionOptionsCard(
                            clipboardAutoSync = clipboardAutoSync,
                            onClipboardAutoSyncChange = {
                                clipboardAutoSync = it
                                prefs.clipboardAutoSync = it
                            },
                            preferH265 = preferH265,
                            onPreferH265Change = {
                                preferH265 = it
                                HostController.setPreferH265(it)
                                if (!it) prefer444 = false
                            },
                            prefer444 = prefer444,
                            onPrefer444Change = {
                                prefer444 = it
                                HostController.setPrefer444(it)
                            },
                        )
                        if (running) HostStatusCard(state)
                        VersionFooter()
                        Spacer(Modifier.height(108.dp))
                    }
                }
            } else {
                Column(
                    modifier = Modifier
                        .fillMaxSize()
                        .verticalScroll(rememberScrollState())
                        .padding(horizontal = 16.dp),
                    verticalArrangement = Arrangement.spacedBy(14.dp),
                ) {
                    if (!Native.loaded) NativeMissingBanner()
                    if (running) LockNotice()
                    ServerCard(
                        server = server,
                        onServerChange = {
                            server = it
                            prefs.server = it
                        },
                        token = token,
                        onTokenChange = {
                            token = it
                            prefs.token = it
                        },
                        clientName = clientName,
                        onClientNameChange = {
                            clientName = it
                            prefs.clientName = it
                        },
                        showToken = showToken,
                        onToggleShowToken = { showToken = !showToken },
                        enabled = !running,
                    )
                    SecurityCard(
                        tls = tls,
                        onTlsChange = {
                            tls = it
                            prefs.tls = it
                        },
                        insecure = insecure,
                        onInsecureChange = {
                            insecure = it
                            prefs.insecure = it
                        },
                        enabled = !running,
                    )
                    AutoStartCard(
                        checked = autoStart,
                        onCheckedChange = {
                            autoStart = it
                            prefs.autoStart = it
                        },
                        autoReconnect = autoReconnect,
                        onAutoReconnectChange = {
                            autoReconnect = it
                            prefs.autoReconnect = it
                        },
                    )
                    SessionOptionsCard(
                        clipboardAutoSync = clipboardAutoSync,
                        onClipboardAutoSyncChange = {
                            clipboardAutoSync = it
                            prefs.clipboardAutoSync = it
                        },
                        preferH265 = preferH265,
                        onPreferH265Change = {
                            preferH265 = it
                            HostController.setPreferH265(it)
                            if (!it) prefer444 = false
                        },
                        prefer444 = prefer444,
                        onPrefer444Change = {
                            prefer444 = it
                            HostController.setPrefer444(it)
                        },
                    )
                    if (running) HostStatusCard(state)
                    VersionFooter()
                    Spacer(Modifier.height(116.dp))
                }
            }

            // 底部操作坞：渐变遮罩 + 主操作按钮 + 校验 / 错误提示。
            Column(
                modifier = Modifier
                    .align(Alignment.BottomCenter)
                    .fillMaxWidth()
                    .background(
                        Brush.verticalGradient(
                            listOf(
                                MaterialTheme.colorScheme.background.copy(alpha = 0f),
                                MaterialTheme.colorScheme.background,
                                MaterialTheme.colorScheme.background,
                            ),
                        ),
                    )
                    .padding(start = 16.dp, end = 16.dp, top = 28.dp, bottom = 16.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Column(
                    modifier = Modifier
                        .widthIn(max = if (expanded) 640.dp else 560.dp)
                        .fillMaxWidth(),
                    verticalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    message?.let {
                        Banner(
                            icon = Icons.Rounded.ErrorOutline,
                            text = it,
                            container = LocalRt.current.dangerContainer,
                            contentColor = LocalRt.current.onDangerContainer,
                        )
                    }
                    if (!running && !valid) {
                        HintLine(
                            icon = Icons.Rounded.Info,
                            text = "请补全服务器地址、客户端 Token 与客户端名",
                            color = LocalRt.current.warning,
                        )
                    }
                    if (!Native.loaded) {
                        HintLine(
                            icon = Icons.Rounded.Info,
                            text = "原生库未加载，无法启动宿主",
                            color = LocalRt.current.danger,
                        )
                    }
                    if (running) {
                        SecondaryButton(
                            text = "停止宿主",
                            onClick = { confirmStop = true },
                            loading = busy,
                            icon = Icons.Rounded.Stop,
                            contentColor = LocalRt.current.danger,
                            borderColor = LocalRt.current.danger.copy(alpha = 0.4f),
                            modifier = Modifier.fillMaxWidth(),
                        )
                    } else {
                        PrimaryButton(
                            text = "启动宿主",
                            onClick = { startHost() },
                            enabled = canStart,
                            loading = busy,
                            icon = Icons.Rounded.PlayArrow,
                            modifier = Modifier.fillMaxWidth(),
                        )
                    }
                }
            }
        }
    }

    if (confirmStop) {
        ConfirmDialog(
            title = "停止宿主？",
            text = "当前控制通道与会话都会断开，需要重新启动才能再次连接。",
            confirmLabel = "停止",
            onConfirm = { stopHost() },
            onDismiss = { confirmStop = false },
        )
    }
}

// ── 顶部栏 ──────────────────────────────────────────────────────────────────

@Composable
private fun ConfigTopBar(canGoBack: Boolean, flat: Boolean, onBack: () -> Unit) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(
                start = if (flat && !canGoBack) 28.dp else 8.dp,
                end = 16.dp,
                top = 20.dp,
                bottom = 12.dp,
            ),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (flat && !canGoBack) {
            // 宽屏：左侧导航已有品牌标，这里直接是页面标题。
            Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(
                    text = "设置",
                    style = MaterialTheme.typography.headlineSmall,
                    color = MaterialTheme.colorScheme.onSurface,
                )
                Text(
                    text = "服务器、安全与宿主控制",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        } else if (canGoBack) {
            CircleIconButton(
                icon = Icons.Rounded.ArrowBack,
                contentDescription = "返回",
                onClick = onBack,
                container = MaterialTheme.colorScheme.surfaceContainerHigh,
                tint = MaterialTheme.colorScheme.onSurface,
            )
            Spacer(Modifier.width(12.dp))
            Column(verticalArrangement = Arrangement.spacedBy(1.dp)) {
                Text(
                    text = "设置",
                    style = MaterialTheme.typography.titleLarge,
                    color = MaterialTheme.colorScheme.onSurface,
                )
                Text(
                    text = "服务器、安全与宿主控制",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        } else {
            Spacer(Modifier.width(8.dp))
            BrandMark(size = 36.dp)
            Spacer(Modifier.width(12.dp))
            Column(verticalArrangement = Arrangement.spacedBy(1.dp)) {
                Text(
                    text = "连接配置",
                    style = MaterialTheme.typography.titleLarge,
                    color = MaterialTheme.colorScheme.onSurface,
                )
                Text(
                    text = "填写服务器信息并启动宿主",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    }
}

// ── 分区卡片 ────────────────────────────────────────────────────────────────

/** 卡片头：图标砖 + 标题 + 一句说明。 */
@Composable
private fun CardHeader(icon: ImageVector, title: String, subtitle: String?) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        IconTile(icon = icon, size = 38.dp, iconSize = 19.dp, shape = RoundedCornerShape(12.dp))
        Spacer(Modifier.width(12.dp))
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(1.dp)) {
            Text(
                text = title,
                style = MaterialTheme.typography.titleMedium,
                color = MaterialTheme.colorScheme.onSurface,
            )
            if (subtitle != null) {
                Text(
                    text = subtitle,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    }
}

@Composable
private fun ServerCard(
    server: String,
    onServerChange: (String) -> Unit,
    token: String,
    onTokenChange: (String) -> Unit,
    clientName: String,
    onClientNameChange: (String) -> Unit,
    showToken: Boolean,
    onToggleShowToken: () -> Unit,
    enabled: Boolean,
) {
    RtCard(
        modifier = Modifier.fillMaxWidth(),
        contentPadding = PaddingValues(18.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        CardHeader(
            icon = Icons.Rounded.Dns,
            title = "服务器",
            subtitle = "控制通道地址与接入凭证",
        )
        ConfigField(
            value = server,
            onValueChange = onServerChange,
            label = "服务器地址",
            placeholder = "192.168.1.10:3000",
            supporting = "host:port，服务端控制通道端口",
            enabled = enabled,
            keyboardType = KeyboardType.Uri,
        )
        ConfigField(
            value = token,
            onValueChange = onTokenChange,
            label = "客户端 Token",
            placeholder = "服务端 client_token",
            supporting = "位于服务端 Web 管理的接入配置",
            enabled = enabled,
            visualTransformation = if (showToken) {
                VisualTransformation.None
            } else {
                PasswordVisualTransformation()
            },
            trailingIcon = {
                IconButton(onClick = onToggleShowToken, enabled = enabled) {
                    Icon(
                        imageVector = if (showToken) Icons.Rounded.VisibilityOff else Icons.Rounded.Visibility,
                        contentDescription = if (showToken) "隐藏 Token" else "显示 Token",
                        tint = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            },
        )
        ConfigField(
            value = clientName,
            onValueChange = onClientNameChange,
            label = "客户端名",
            placeholder = "例如 android-tablet",
            supporting = "每台平板需唯一，同名会互相踢下线",
            enabled = enabled,
        )
    }
}

/** 圆角填充式输入框：统一底色、描边、标签与辅助文案配色。 */
@Composable
private fun ConfigField(
    value: String,
    onValueChange: (String) -> Unit,
    label: String,
    placeholder: String,
    supporting: String,
    enabled: Boolean,
    keyboardType: KeyboardType = KeyboardType.Text,
    visualTransformation: VisualTransformation = VisualTransformation.None,
    trailingIcon: (@Composable () -> Unit)? = null,
) {
    val scheme = MaterialTheme.colorScheme
    OutlinedTextField(
        value = value,
        onValueChange = onValueChange,
        label = { Text(label) },
        placeholder = { Text(placeholder) },
        supportingText = { Text(supporting) },
        singleLine = true,
        enabled = enabled,
        keyboardOptions = KeyboardOptions(keyboardType = keyboardType),
        visualTransformation = visualTransformation,
        trailingIcon = trailingIcon,
        shape = RoundedCornerShape(14.dp),
        colors = OutlinedTextFieldDefaults.colors(
            focusedBorderColor = scheme.primary,
            unfocusedBorderColor = scheme.outlineVariant,
            disabledBorderColor = LocalRt.current.hairline,
            focusedLabelColor = scheme.primary,
            unfocusedLabelColor = scheme.onSurfaceVariant,
            disabledLabelColor = scheme.onSurfaceVariant.copy(alpha = 0.5f),
            cursorColor = scheme.primary,
            focusedContainerColor = LocalRt.current.inputBg,
            unfocusedContainerColor = LocalRt.current.inputBg,
            disabledContainerColor = LocalRt.current.inputBg.copy(alpha = 0.55f),
            focusedTextColor = scheme.onSurface,
            unfocusedTextColor = scheme.onSurface,
            disabledTextColor = scheme.onSurface.copy(alpha = 0.55f),
            focusedPlaceholderColor = scheme.onSurfaceVariant.copy(alpha = 0.6f),
            unfocusedPlaceholderColor = scheme.onSurfaceVariant.copy(alpha = 0.6f),
            disabledPlaceholderColor = scheme.onSurfaceVariant.copy(alpha = 0.35f),
            focusedSupportingTextColor = scheme.onSurfaceVariant,
            unfocusedSupportingTextColor = scheme.onSurfaceVariant,
            disabledSupportingTextColor = scheme.onSurfaceVariant.copy(alpha = 0.45f),
            focusedTrailingIconColor = scheme.primary,
            unfocusedTrailingIconColor = scheme.onSurfaceVariant,
            disabledTrailingIconColor = scheme.onSurfaceVariant.copy(alpha = 0.4f),
        ),
        modifier = Modifier.fillMaxWidth(),
    )
}

@Composable
private fun SecurityCard(
    tls: Boolean,
    onTlsChange: (Boolean) -> Unit,
    insecure: Boolean,
    onInsecureChange: (Boolean) -> Unit,
    enabled: Boolean,
) {
    RtCard(
        modifier = Modifier.fillMaxWidth(),
        contentPadding = PaddingValues(18.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        CardHeader(
            icon = Icons.Rounded.Shield,
            title = "安全",
            subtitle = "控制通道加密与证书校验",
        )
        HorizontalDivider(color = LocalRt.current.hairline)
        SwitchRow(
            title = "使用 TLS",
            subtitle = "加密控制通道（推荐开启）",
            checked = tls,
            enabled = enabled,
            onCheckedChange = onTlsChange,
        )
        HorizontalDivider(color = LocalRt.current.hairline)
        SwitchRow(
            title = "允许自签证书",
            subtitle = "服务端默认使用自签名证书，内网环境建议开启",
            checked = insecure,
            enabled = enabled && tls,
            onCheckedChange = onInsecureChange,
        )
    }
}

@Composable
private fun AutoStartCard(
    checked: Boolean,
    onCheckedChange: (Boolean) -> Unit,
    autoReconnect: Boolean,
    onAutoReconnectChange: (Boolean) -> Unit,
) {
    RtCard(
        modifier = Modifier.fillMaxWidth(),
        contentPadding = PaddingValues(18.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        CardHeader(
            icon = Icons.Rounded.Bolt,
            title = "启动",
            subtitle = "应用启动后的宿主行为与断线恢复",
        )
        HorizontalDivider(color = LocalRt.current.hairline)
        SwitchRow(
            title = "打开应用时自动连接",
            subtitle = "配置完整时冷启动自动启动宿主；手动停止后本次不再自动拉起",
            checked = checked,
            enabled = true,
            onCheckedChange = onCheckedChange,
        )
        HorizontalDivider(color = LocalRt.current.hairline)
        SwitchRow(
            title = "远程会话断线自动重连",
            subtitle = "网络抖动导致会话异常断开后，按 1 / 2 / 4 / 8 / 15 秒退避自动重试（最多 5 次），" +
                "控制通道恢复后立即重连；重连需被控端再次确认，用户主动断开不会重试",
            checked = autoReconnect,
            enabled = true,
            onCheckedChange = onAutoReconnectChange,
        )
    }
}

@Composable
private fun SessionOptionsCard(
    clipboardAutoSync: Boolean,
    onClipboardAutoSyncChange: (Boolean) -> Unit,
    preferH265: Boolean,
    onPreferH265Change: (Boolean) -> Unit,
    prefer444: Boolean,
    onPrefer444Change: (Boolean) -> Unit,
) {
    // HEVC 4:4:4 能力要真实解码一次探测码流（首次几十毫秒），放到 IO 线程，结果进程内缓存。
    val hevc444Supported by produceState<Boolean?>(initialValue = null) {
        value = withContext(Dispatchers.IO) { Native.h265444Supported() }
    }
    RtCard(
        modifier = Modifier.fillMaxWidth(),
        contentPadding = PaddingValues(18.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        CardHeader(
            icon = Icons.Rounded.ContentPaste,
            title = "会话",
            subtitle = "剪贴板、编解码偏好与文字清晰度",
        )
        HorizontalDivider(color = LocalRt.current.hairline)
        SwitchRow(
            title = "剪贴板自动同步",
            subtitle = "会话中约每 1.5 秒检查本机文本剪贴板，与远端不一致时自动发送；收到远端剪贴板也会写回本机并避免回环。" +
                "剪贴板可能含密码等敏感内容，默认关闭",
            checked = clipboardAutoSync,
            enabled = true,
            onCheckedChange = onClipboardAutoSyncChange,
        )
        HorizontalDivider(color = LocalRt.current.hairline)
        SwitchRow(
            title = "优先 H.265（HEVC）",
            subtitle = "开启时优先协商 H.265/HEVC，本机或被控端不支持则自动回退 H.264；" +
                "关闭后只向被控端声明 H.264（VP9 兜底），由被控端选 H.264。只对下一次会话生效。",
            checked = preferH265,
            enabled = true,
            onCheckedChange = onPreferH265Change,
        )
        HorizontalDivider(color = LocalRt.current.hairline)
        SwitchRow(
            title = "文字优先 4:4:4（HEVC 硬解）",
            subtitle = if (!preferH265) {
                "需先开启「优先 H.265（HEVC）」；关闭时只声明 H.264，不会请求 HEVC 4:4:4。"
            } else when (hevc444Supported) {
                true -> "本机支持 HEVC 4:4:4 硬件解码。开启后协商时向被控端声明该能力；" +
                    "被控端也开启「文字优先」时使用 HEVC 4:4:4 硬编硬解（文字不彩边、不占 CPU），" +
                    "否则仍为 VP9 4:4:4 软件编码。只对下一次会话生效。"
                false -> "本机 MediaCodec 未探测到 HEVC 4:4:4 硬件解码（多数平板仅支持 4:2:0）。" +
                    "被控端开启「文字优先」时仍会走 VP9 4:4:4 软件编码。"
                null -> "正在探测本机 HEVC 4:4:4 硬件解码能力…"
            },
            checked = prefer444 && hevc444Supported != false && preferH265,
            enabled = hevc444Supported == true && preferH265,
            onCheckedChange = onPrefer444Change,
        )
    }
}

// ── 提示 / 状态件 ───────────────────────────────────────────────────────────

@Composable
private fun LockNotice() {
    val scheme = MaterialTheme.colorScheme
    Banner(
        icon = Icons.Rounded.Lock,
        text = "宿主运行中，连接配置已锁定；停止宿主后可修改。",
        container = LocalRt.current.accentSoft,
        contentColor = scheme.primary,
    )
}

@Composable
private fun NativeMissingBanner() {
    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Banner(
            icon = Icons.Rounded.ErrorOutline,
            text = "原生库 libandroid_jni.so 未加载：${Native.loadError ?: "未知原因"}",
            container = LocalRt.current.dangerContainer,
            contentColor = LocalRt.current.onDangerContainer,
        )
        Text(
            text = "请用 scripts/build-android-apk.sh 构建（会把 .so 打进 APK）。",
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@Composable
private fun Banner(
    icon: ImageVector,
    text: String,
    container: Color,
    contentColor: Color,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .background(container, RoundedCornerShape(14.dp))
            .padding(horizontal = 12.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Icon(icon, contentDescription = null, tint = contentColor, modifier = Modifier.height(18.dp).width(18.dp))
        Text(
            text = text,
            style = MaterialTheme.typography.bodySmall,
            color = contentColor,
            modifier = Modifier.weight(1f),
        )
    }
}

@Composable
private fun HintLine(icon: ImageVector, text: String, color: Color) {
    Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.Center,
    ) {
        Icon(icon, contentDescription = null, tint = color, modifier = Modifier.height(14.dp).width(14.dp))
        Spacer(Modifier.width(6.dp))
        Text(
            text = text,
            style = MaterialTheme.typography.bodySmall,
            color = color,
            textAlign = TextAlign.Center,
        )
    }
}

@Composable
private fun HostStatusCard(state: ControllerState) {
    RtCard(
        modifier = Modifier.fillMaxWidth(),
        containerColor = MaterialTheme.colorScheme.surfaceContainerLow,
        contentPadding = PaddingValues(16.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            StatusDot(connectionColor(state))
            Spacer(Modifier.width(6.dp))
            Text(
                text = "宿主运行状态",
                style = MaterialTheme.typography.titleSmall,
                color = MaterialTheme.colorScheme.onSurface,
            )
            Spacer(Modifier.weight(1f))
            Text(
                text = connectionShortText(state),
                style = MaterialTheme.typography.labelMedium,
                color = connectionColor(state),
                fontWeight = FontWeight.SemiBold,
            )
        }
        Text(
            text = connectionText(state),
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        state.error?.let {
            Text(
                text = "最近错误：$it",
                style = MaterialTheme.typography.bodySmall,
                color = LocalRt.current.danger,
            )
        }
    }
}

@Composable
private fun VersionFooter() {
    Text(
        text = "Rust Tunnel for Android · v${BuildConfig.VERSION_NAME}\n仅作为控制端，不开放本机被控端口",
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.7f),
        textAlign = TextAlign.Center,
        modifier = Modifier
            .fillMaxWidth()
            .padding(vertical = 6.dp),
    )
}
