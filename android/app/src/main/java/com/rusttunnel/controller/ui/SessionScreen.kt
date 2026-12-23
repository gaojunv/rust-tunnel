package com.rusttunnel.controller.ui

import android.app.Activity
import android.content.Context
import android.content.ContextWrapper
import android.graphics.Color as AndroidColor
import android.view.PointerIcon
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.WindowManager
import android.widget.FrameLayout
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.FolderOpen
import androidx.compose.material.icons.rounded.Lock
import androidx.compose.material.icons.rounded.Monitor
import androidx.compose.material.icons.rounded.PowerSettingsNew
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.positionChange
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.rusttunnel.controller.HostController
import com.rusttunnel.controller.Native
import com.rusttunnel.controller.Prefs
import com.rusttunnel.controller.input.InputMode
import com.rusttunnel.controller.input.RemoteInputView
import com.rusttunnel.controller.input.RemoteTextInputView
import com.rusttunnel.controller.input.hasPointerDevice
import com.rusttunnel.controller.stats.StatsRecorder
import java.io.File
import kotlin.math.roundToInt
import kotlinx.coroutines.delay

/** 无操作 6 秒后自动隐藏工具条（契约 §6）；锁定模式例外，见下。 */
private const val AUTO_HIDE_DELAY_MS = 6_000L

/** 隐藏态悬浮胶囊距屏幕右下边缘的默认边距（dp）。 */
private const val PILL_MARGIN_DP = 12f

/** 会话页持有的原生 View 引用（在 [AndroidView] 的 factory 里填充）。 */
private class SessionViewRefs {
    var surfaceView: SurfaceView? = null
    var inputView: RemoteInputView? = null
    var textView: RemoteTextInputView? = null
}

/**
 * 会话页：全屏渲染 Surface + 浮动可折叠工具栏。
 *
 * - Surface 的创建/销毁/Activity 前后台都走 `nativeSetSurface(handle, surface|null)`；
 * - 手势层（[RemoteInputView]）覆盖整个 Surface，按 [InputMode] 翻译触摸/鼠标事件；
 * - 顶部是状态胶囊（断开 / 目标 / 模式标识 / 路径 / fps / 延迟），底部是浮动控制条；
 * - 工具栏 6 秒无操作自动隐藏；隐藏态只保留右下角可点击 / 可拖动的悬浮胶囊（点它或按系统
 *   返回键唤出），不再铺全宽透明热区——那样会吞掉对远端任务栏 / 标签页的点击；
 * - 「仅文件传输」模式不渲染画面，直接展示文件传输面板（[FileTransferPanel]）；
 * - 性能记录每秒把会话状态写进 CSV（[StatsRecorder]）。
 */
@Composable
fun SessionScreen(modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val activity = remember(context) { context.findActivity() }
    val rt = LocalRt.current
    val prefs = remember(context) { Prefs(context) }
    val recorder = remember { StatsRecorder() }
    val views = remember { SessionViewRefs() }
    val lifecycleOwner = LocalLifecycleOwner.current

    val state by HostController.state.collectAsState()
    val frameInfo by HostController.frameInfo.collectAsState()
    val displays by HostController.displays.collectAsState()
    val currentDisplay by HostController.display.collectAsState()
    val quality by HostController.quality.collectAsState()
    val frameRate by HostController.frameRate.collectAsState()
    val cursor by HostController.cursorShape.collectAsState()
    val soundEnabled by HostController.soundEnabled.collectAsState()
    val audioVolume by HostController.audioVolume.collectAsState()
    val sessionMode by HostController.activeMode.collectAsState()
    val density = LocalDensity.current
    val fileTransferMode = sessionMode == HostController.Mode.FILE_TRANSFER
    val modeBadge = when (sessionMode) {
        HostController.Mode.VIEW_ONLY -> "仅观看"
        HostController.Mode.FILE_TRANSFER -> "仅文件传输"
        else -> null
    }

    // 所选显示器的物理像素尺寸（输入坐标系）。在组合期读取，变化时由下面的 effect 更新。
    // id 对不上时（快照里可能是默认 0 或列表更新瞬间）回退主显示器/第一台：**绝不能**
    // 回退到编码帧尺寸，那会让输入落点整体偏移。
    val inputDisplay = displays.firstOrNull { it.id == currentDisplay }
        ?: displays.firstOrNull { it.primary }
        ?: displays.firstOrNull()

    // **必须用 LaunchedEffect 而不是 AndroidView.update**：update 只在视图布局时触发，
    // `onDisplays` 晚于会话页首次组合到达时不会重跑（实测会导致输入坐标一直按编码帧尺寸算，
    // 落点整体偏移）。effect 以尺寸为 key，显示器列表/所选显示器/编码帧变化都会重新执行。
    LaunchedEffect(frameInfo.width, frameInfo.height) {
        views.inputView?.setRemoteSize(frameInfo.width, frameInfo.height)
    }
    LaunchedEffect(inputDisplay?.width, inputDisplay?.height) {
        views.inputView?.setInputSize(inputDisplay?.width ?: 0, inputDisplay?.height ?: 0)
    }

    // ── 输入模式 / 灵敏度 ────────────────────────────────────────────────
    val initialPointer = remember(context) { hasPointerDevice(context) }
    val initialMode = remember {
        val saved = parseInputMode(prefs.inputMode)
        // 没有外接鼠标时锁定模式无意义，本次会话回退到触控板（下次有鼠标仍可重新选锁定）。
        if (saved == InputMode.Lock && !initialPointer) InputMode.Trackpad else saved
    }
    var inputMode by remember { mutableStateOf(initialMode) }
    var sensitivity by remember { mutableStateOf(prefs.trackpadSensitivity.coerceIn(0.5f, 2.5f)) }
    var pointerAvailable by remember { mutableStateOf(initialPointer) }

    // ── 工具栏 / 统计 / 记录状态 ─────────────────────────────────────────
    var chromeVisible by remember { mutableStateOf(true) }
    var interactTick by remember { mutableIntStateOf(0) }
    var statsVisible by remember { mutableStateOf(false) }
    var zoom by remember { mutableStateOf(1f) }
    var confirmDisconnect by remember { mutableStateOf(false) }
    var confirmLock by remember { mutableStateOf(false) }
    var showFileSwitchDialog by remember { mutableStateOf(false) }
    // 多开：会话切换覆层（点工具条「会话」按钮或文件传输模式右上角入口展开）。
    var switcherOpen by remember { mutableStateOf(false) }
    // 首次进入会话页的手势提示（确认后写 Prefs.sessionHintSeen；之后仍可在「更多」里查看）。
    var hintDismissed by remember { mutableStateOf(prefs.sessionHintSeen) }
    var rootSize by remember { mutableStateOf(IntSize.Zero) }
    var pillSize by remember { mutableStateOf(IntSize.Zero) }
    // 隐藏态悬浮胶囊的位置：默认右下角，拖动偏移（px）持久化为 dp。
    var pillOffsetX by remember {
        mutableFloatStateOf(with(density) { prefs.pillOffsetX.dp.toPx() })
    }
    var pillOffsetY by remember {
        mutableFloatStateOf(with(density) { prefs.pillOffsetY.dp.toPx() })
    }
    var recording by remember { mutableStateOf(false) }
    var recordingFile by remember { mutableStateOf<File?>(null) }
    // 会话时长（统计 HUD 头部显示）：仅在活跃会话期间每秒递增，离开会话/切焦点归零。
    val focusKey = state.sessionId ?: state.focusedSession?.sessionId
    var sessionSecs by remember { mutableLongStateOf(0L) }
    LaunchedEffect(state.session, focusKey) {
        if (state.session == "active") {
            sessionSecs = 0L
            while (true) {
                delay(1_000L)
                sessionSecs += 1L
            }
        } else {
            sessionSecs = 0L
        }
    }

    /** 工具栏上的任何操作都刷新自动隐藏计时。 */
    fun pokeChrome() {
        interactTick++
        chromeVisible = true
    }

    fun toggleKeyboard() {
        val text = views.textView
        if (text == null) {
            HostController.info("键盘输入视图尚未就绪")
        } else if (text.isKeyboardVisible()) {
            text.hideKeyboard()
        } else {
            text.showKeyboard()
        }
    }

    fun applySensitivity(value: Float) {
        val clamped = value.coerceIn(0.5f, 2.5f)
        sensitivity = clamped
        prefs.trackpadSensitivity = clamped
        views.inputView?.sensitivity = clamped
    }

    fun toggleRecording() {
        if (recording) {
            recorder.stop()
            recording = false
            HostController.info("性能记录已停止")
            return
        }
        val file = recorder.start(
            context = context,
            stateProvider = { HostController.state.value },
            modeProvider = { inputMode.name.lowercase() },
        )
        if (file == null) {
            HostController.info("无法创建性能记录文件（存储不可用？）")
        } else {
            recordingFile = file
            recording = true
            HostController.info("性能记录已开始：${file.name}")
        }
    }

    // 模式/灵敏度变化同步到原生手势层，并持久化输入模式。
    LaunchedEffect(inputMode) {
        views.inputView?.inputMode = inputMode
        prefs.inputMode = inputMode.name.lowercase()
    }
    LaunchedEffect(sensitivity) {
        views.inputView?.sensitivity = sensitivity
    }

    // 6 秒无操作自动隐藏。锁定模式下不隐藏（指针被捕获后无法再唤出）；
    // 统计卡片打开时也不隐藏，否则数值刚出现就消失，无法持续观察。
    LaunchedEffect(chromeVisible, interactTick, inputMode, statsVisible, switcherOpen) {
        if (chromeVisible && inputMode != InputMode.Lock && !statsVisible && !switcherOpen) {
            delay(AUTO_HIDE_DELAY_MS)
            chromeVisible = false
        }
    }

    // 旋转 / 分屏导致屏幕尺寸变化后，把持久化的胶囊偏移钳回屏幕内。
    LaunchedEffect(rootSize, pillSize) {
        if (rootSize.width <= 0 || rootSize.height <= 0 || pillSize.width <= 0) return@LaunchedEffect
        val margin = with(density) { PILL_MARGIN_DP.dp.toPx() }
        val minX = -(rootSize.width - pillSize.width - margin * 2f).coerceAtLeast(0f)
        val minY = -(rootSize.height - pillSize.height - margin * 2f).coerceAtLeast(0f)
        pillOffsetX = pillOffsetX.coerceIn(minX, 0f)
        pillOffsetY = pillOffsetY.coerceIn(minY, 0f)
    }

    // 每次工具栏出现时重新探测外接鼠标（可能刚插上/拔掉）。
    LaunchedEffect(chromeVisible) {
        if (chromeVisible) pointerAvailable = hasPointerDevice(context)
    }

    // 会话结束时停止记录、释放指针捕获。
    LaunchedEffect(state.session) {
        if (state.session != "active") {
            recorder.stop()
            recording = false
            views.inputView?.exitPointerCapture()
        }
    }

    fun attachSurface() {
        val surface = views.surfaceView?.holder?.surface ?: return
        val handle = HostController.handle.value
        if (handle != 0L && surface.isValid) {
            Native.setSurface(handle, surface)
        }
    }

    fun detachSurface() {
        val handle = HostController.handle.value
        if (handle != 0L) {
            Native.setSurface(handle, null)
        }
    }

    // 会话期间保持屏幕常亮 + 沉浸式（工具条仍显示在画面之上）。
    DisposableEffect(activity) {
        activity?.window?.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        activity?.applyImmersive()
        onDispose {
            activity?.window?.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            activity?.clearImmersive()
        }
    }

    // SurfaceView 的 surface 在前后台切换时会被销毁重建；Activity 生命周期也兜一层。
    DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            when (event) {
                Lifecycle.Event.ON_STOP -> {
                    detachSurface()
                    views.inputView?.exitPointerCapture()
                }

                Lifecycle.Event.ON_START -> {
                    attachSurface()
                    // exitPointerCapture() 会把原生视图重置成 Touch；回到前台时按 UI 状态重新下发。
                    views.inputView?.inputMode = inputMode
                    views.inputView?.sensitivity = sensitivity
                }

                else -> Unit
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
            detachSurface()
        }
    }

    // 页面销毁：停止记录并释放指针捕获。
    DisposableEffect(Unit) {
        onDispose {
            recorder.stop()
            views.inputView?.exitPointerCapture()
        }
    }

    // 光标形状跟随（协议 v9；只影响本机指针图标）。
    LaunchedEffect(cursor) {
        views.inputView?.pointerIcon = pointerIconFor(context, cursor)
    }

    BackHandler(enabled = true) {
        when {
            // 会话切换面板打开时，返回键先收起面板（不误触断开确认）。
            switcherOpen -> switcherOpen = false
            // 文件传输模式没有隐藏态工具条：返回键直接弹断开确认。
            fileTransferMode -> confirmDisconnect = true
            !chromeVisible -> pokeChrome()
            else -> confirmDisconnect = true
        }
    }

    val bar = SessionBarState(
        quality = quality,
        frameRate = frameRate,
        display = currentDisplay,
        displays = displays,
        inputMode = inputMode,
        pointerAvailable = pointerAvailable,
        sensitivity = sensitivity,
        zoom = zoom,
        statsVisible = statsVisible,
        recording = recording,
        audioAvailable = state.audioAvailable,
        audioEnabled = soundEnabled,
        audioVolume = audioVolume,
        sessionCount = state.sessions.size,
        sessionsOpen = switcherOpen,
        peerPlatform = state.focusedSession?.platform.orEmpty(),
    )
    val actions = SessionBarActions(
        onQuality = { pokeChrome(); HostController.setQuality(it) },
        onFrameRate = { pokeChrome(); HostController.setFrameRate(it) },
        onSelectDisplay = { pokeChrome(); HostController.selectDisplay(it) },
        onInputMode = { pokeChrome(); inputMode = it },
        onSensitivity = { pokeChrome(); applySensitivity(it) },
        onKeyboard = { pokeChrome(); toggleKeyboard() },
        onSendClipboard = {
            pokeChrome()
            val text = readClipboardText(context)
            if (text == null) {
                HostController.info("本机剪贴板为空或不是文本")
            } else {
                HostController.sendClipboard(text)
                HostController.info("已发送本机剪贴板（${text.length} 字）")
            }
        },
        onRequestClipboard = { pokeChrome(); HostController.requestClipboard() },
        onLockScreen = { pokeChrome(); confirmLock = true },
        onToggleStats = { pokeChrome(); statsVisible = !statsVisible },
        onResetZoom = { pokeChrome(); views.inputView?.resetZoom() },
        onToggleRecording = { pokeChrome(); toggleRecording() },
        onToggleAudio = { pokeChrome(); HostController.setAudioEnabled(!soundEnabled) },
        onAudioVolume = { pokeChrome(); HostController.setAudioVolume(it) },
        onFiles = { pokeChrome(); showFileSwitchDialog = true },
        onSessions = { pokeChrome(); switcherOpen = !switcherOpen },
        onCopyRemote = { pokeChrome(); HostController.copyFromRemote() },
        onPasteRemote = {
            pokeChrome()
            val text = readClipboardText(context)
            if (text == null) {
                HostController.info("本机剪贴板为空或不是文本")
            } else {
                HostController.pasteToRemote(text)
                HostController.info("已粘贴本机剪贴板（${text.length} 字）")
            }
        },
        onSelectAll = { pokeChrome(); HostController.selectAllOnRemote() },
        onUndo = { pokeChrome(); HostController.undoOnRemote() },
        onCapsLock = { pokeChrome(); HostController.toggleCapsLock() },
    )

    Box(
        modifier = modifier
            .fillMaxSize()
            .background(Color.Black)
            .onSizeChanged { rootSize = it },
    ) {
        if (fileTransferMode) {
            // 「仅文件传输」模式不采集画面：面板即主界面，顶部保留状态胶囊用于断开。
            FileTransferPanel(
                state = state,
                onListDir = { HostController.listRemoteDir(it) },
                onDownload = { HostController.downloadRemoteFile(it) },
                onUpload = { localPath, remotePath ->
                    HostController.uploadLocalFile(localPath, remotePath)
                },
                onCancelTransfer = { HostController.cancelTransfer(it) },
                modifier = Modifier.fillMaxSize(),
            )
            SessionStatusPill(
                state = state,
                recording = false,
                onDisconnect = { confirmDisconnect = true },
                modeBadge = "仅文件传输",
                modifier = Modifier.align(Alignment.TopCenter),
            )
            // 文件传输模式没有底部工具条：多开时在右上角（状态胶囊下方）给会话切换入口。
            if (state.sessions.size > 1) {
                SessionSwitchTrigger(
                    count = state.sessions.size,
                    selected = switcherOpen,
                    onClick = { switcherOpen = !switcherOpen },
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .statusBarsPadding()
                        .padding(top = 58.dp, end = 12.dp),
                )
            }
        } else {
            AndroidView(
                modifier = Modifier.fillMaxSize(),
                factory = { ctx ->
                    FrameLayout(ctx).apply {
                        setBackgroundColor(AndroidColor.BLACK)
                        val surface = SurfaceView(ctx)
                        val input = RemoteInputView(ctx)
                        val text = RemoteTextInputView(ctx)

                        input.bindSurface(surface)
                        input.inputMode = inputMode
                        input.sensitivity = sensitivity
                        input.listener = object : RemoteInputView.Listener {
                            override fun onRemoteMove(x: Float, y: Float) {
                                HostController.sendMouseMove(x, y)
                            }

                            override fun onRemoteButton(button: Int, pressed: Boolean) {
                                HostController.sendMouseButton(button, pressed)
                            }

                            override fun onRemoteWheel(dx: Float, dy: Float) {
                                HostController.sendWheel(dx, dy)
                            }
                        }
                        input.onModeChanged = { mode ->
                            inputMode = mode
                            prefs.inputMode = mode.name.lowercase()
                            pokeChrome()
                        }
                        input.onZoomChanged = { zoom = it }

                        addView(
                            surface,
                            FrameLayout.LayoutParams(
                                FrameLayout.LayoutParams.MATCH_PARENT,
                                FrameLayout.LayoutParams.MATCH_PARENT,
                            ),
                        )
                        addView(
                            input,
                            FrameLayout.LayoutParams(
                                FrameLayout.LayoutParams.MATCH_PARENT,
                                FrameLayout.LayoutParams.MATCH_PARENT,
                            ),
                        )
                        addView(
                            text,
                            FrameLayout.LayoutParams(1, 1),
                        )

                        views.surfaceView = surface
                        views.inputView = input
                        views.textView = text

                        surface.holder.addCallback(object : SurfaceHolder.Callback {
                            override fun surfaceCreated(holder: SurfaceHolder) {
                                val handle = HostController.handle.value
                                if (handle != 0L) {
                                    Native.setSurface(handle, holder.surface)
                                }
                            }

                            override fun surfaceChanged(
                                holder: SurfaceHolder,
                                format: Int,
                                width: Int,
                                height: Int,
                            ) {
                                val handle = HostController.handle.value
                                if (handle != 0L) {
                                    Native.setSurface(handle, holder.surface)
                                }
                            }

                            override fun surfaceDestroyed(holder: SurfaceHolder) {
                                val handle = HostController.handle.value
                                if (handle != 0L) {
                                    Native.setSurface(handle, null)
                                }
                            }
                        })
                    }
                },
                update = {
                    // 渲染 contain 几何用**编码帧**尺寸，输入坐标用**所选显示器**的物理像素：
                    // 两者在高 DPI / 画质降档 / 主机没开原生分辨率时差一个缩放因子，混用会让
                    // 远端鼠标落点整体偏移（GUI 控制端同样用 DisplayInfo，见 client-gui `input_target_size`）。
                    views.inputView?.setRemoteSize(frameInfo.width, frameInfo.height)
                    views.inputView?.setInputSize(
                        inputDisplay?.width ?: 0,
                        inputDisplay?.height ?: 0,
                    )
                },
            )

            if (frameInfo.width == 0) {
                Column(
                    modifier = Modifier.align(Alignment.Center),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Surface(
                        shape = CircleShape,
                        color = rt.glass,
                        border = BorderStroke(1.dp, rt.glassBorder),
                        shadowElevation = 8.dp,
                    ) {
                        Box(
                            modifier = Modifier.size(72.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            Icon(
                                imageVector = Icons.Rounded.Monitor,
                                contentDescription = null,
                                tint = Color.White.copy(alpha = 0.88f),
                                modifier = Modifier.size(30.dp),
                            )
                        }
                    }
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        CircularProgressIndicator(
                            modifier = Modifier.size(18.dp),
                            strokeWidth = 2.dp,
                            color = MaterialTheme.colorScheme.primary,
                            trackColor = Color.White.copy(alpha = 0.12f),
                        )
                        Spacer(Modifier.width(8.dp))
                        Text(
                            text = "正在接收远程画面",
                            style = MaterialTheme.typography.titleSmall,
                            color = Color.White.copy(alpha = 0.92f),
                        )
                    }
                    Text(
                        text = "首帧到达后自动显示",
                        style = MaterialTheme.typography.labelSmall,
                        color = Color.White.copy(alpha = 0.55f),
                    )
                }
            }

            if (chromeVisible) {
                SessionStatusPill(
                    state = state,
                    recording = recording,
                    onDisconnect = { confirmDisconnect = true },
                    modeBadge = modeBadge,
                    modifier = Modifier.align(Alignment.TopCenter),
                )

                if (statsVisible) {
                    SessionStatsCard(
                        state = state,
                        frameWidth = frameInfo.width,
                        frameHeight = frameInfo.height,
                        displayWidth = inputDisplay?.width ?: 0,
                        displayHeight = inputDisplay?.height ?: 0,
                        display = currentDisplay,
                        displayCount = displays.size.coerceAtLeast(1),
                        cursor = cursor,
                        zoom = zoom,
                        inputMode = inputMode,
                        sessionSecs = sessionSecs,
                        recording = recording,
                        recordingFile = recordingFile,
                        audioEnabled = soundEnabled,
                        onToggleRecording = actions.onToggleRecording,
                        modifier = Modifier
                            .align(Alignment.TopEnd)
                            .statusBarsPadding()
                            .padding(top = 62.dp, end = 10.dp),
                    )
                }

                SessionControlBar(
                    bar = bar,
                    actions = actions,
                    modifier = Modifier.align(Alignment.BottomCenter),
                )
            } else {
                // 隐藏态：只保留右下角可点击 / 可拖动的悬浮胶囊，不铺全宽透明热区
                // （全宽热区会把点在远端任务栏 / 浏览器标签上的触摸吞成「唤出工具栏」）。
                Box(
                    modifier = Modifier
                        .align(Alignment.BottomEnd)
                        .padding(end = PILL_MARGIN_DP.dp, bottom = PILL_MARGIN_DP.dp)
                        .onSizeChanged { pillSize = it }
                        .offset { IntOffset(pillOffsetX.roundToInt(), pillOffsetY.roundToInt()) }
                        .pointerInput(rootSize, pillSize) {
                            val marginPx = with(density) { PILL_MARGIN_DP.dp.toPx() }
                            val minX = -(rootSize.width - pillSize.width - marginPx * 2f)
                                .coerceAtLeast(0f)
                            val minY = -(rootSize.height - pillSize.height - marginPx * 2f)
                                .coerceAtLeast(0f)
                            awaitEachGesture {
                                val down = awaitFirstDown(requireUnconsumed = false)
                                val startX = pillOffsetX
                                val startY = pillOffsetY
                                var dragging = false
                                var total = Offset.Zero
                                while (true) {
                                    val event = awaitPointerEvent()
                                    val change = event.changes.firstOrNull { it.id == down.id } ?: break
                                    if (!change.pressed) break
                                    total += change.positionChange()
                                    if (!dragging && total.getDistance() > viewConfiguration.touchSlop) {
                                        dragging = true
                                    }
                                    if (dragging) {
                                        change.consume()
                                        pillOffsetX = (startX + total.x).coerceIn(minX, 0f)
                                        pillOffsetY = (startY + total.y).coerceIn(minY, 0f)
                                    }
                                }
                                if (dragging) {
                                    // 松手后持久化位置（dp），下次进入会话沿用。
                                    prefs.pillOffsetX = with(density) { pillOffsetX.toDp().value }
                                    prefs.pillOffsetY = with(density) { pillOffsetY.toDp().value }
                                } else if (total.getDistance() <= viewConfiguration.touchSlop) {
                                    // 轻点（几乎没移动）才唤出工具栏；拖动不误触。
                                    pokeChrome()
                                }
                            }
                        },
                ) {
                    ChromeRevealPill(
                        latencyMs = state.latencyMs,
                        fps = state.fps,
                        statusColor = if (state.isActiveSession) rt.success else connectionColor(state),
                        modeTag = modeBadge,
                    )
                }
            }
        } // end else (!fileTransferMode)

        // 首次进入会话页的手势提示卡（只覆盖卡片自身区域，不接管整屏输入）。
        if (!fileTransferMode && !hintDismissed) {
            SessionHintCard(
                onDismiss = {
                    prefs.sessionHintSeen = true
                    hintDismissed = true
                },
                modifier = Modifier
                    .align(Alignment.Center)
                    .padding(horizontal = 24.dp),
            )
        }

        // 多开会话切换覆层：半透明遮罩拦截远端输入，面板列出全部会话（切焦点 / 断开）。
        if (switcherOpen && state.sessions.size > 1) {
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .background(Color.Black.copy(alpha = 0.32f))
                    .clickable(role = Role.Button, onClick = { switcherOpen = false }),
                contentAlignment = Alignment.Center,
            ) {
                SessionSwitcherPanel(
                    sessions = state.sessions,
                    onSelect = { session ->
                        switcherOpen = false
                        if (!session.focused) HostController.focusSession(session.sessionId)
                    },
                    onDisconnect = { session ->
                        if (session.focused) {
                            // 焦点会话走既有二次确认（与顶部断开按钮一致）。
                            switcherOpen = false
                            confirmDisconnect = true
                        } else {
                            // 非焦点会话直接断开即可，当前画面不受影响。
                            HostController.abortSession(session.sessionId)
                            HostController.info("已断开：${session.label}")
                        }
                    },
                    modifier = Modifier.padding(horizontal = 20.dp),
                )
            }
        }
    }

    if (confirmDisconnect) {
        RtDialog(
            icon = Icons.Rounded.PowerSettingsNew,
            title = if (fileTransferMode) "断开文件传输会话？" else "断开远程会话？",
            message = if (fileTransferMode) {
                "文件传输会话会立即结束（被控端不受影响）。未完成的传输会中断。"
            } else {
                "画面与控制会立即结束（被控端不受影响）。会话中未完成的文件传输会中断。"
            },
            confirmLabel = "断开",
            tone = RtTone.Danger,
            onConfirm = {
                confirmDisconnect = false
                HostController.cancelSession()
            },
            onDismiss = { confirmDisconnect = false },
        )
    }

    if (showFileSwitchDialog) {
        RtDialog(
            icon = Icons.Rounded.FolderOpen,
            title = "切换到「仅文件传输」？",
            message = "文件传输面板只在「仅文件传输」模式下可用。切换会结束当前远程会话并以" +
                "仅文件传输模式重新连接，被控端需要再次确认。",
            confirmLabel = "切换并重连",
            tone = RtTone.Primary,
            onConfirm = {
                showFileSwitchDialog = false
                HostController.switchModeAndReconnect(HostController.Mode.FILE_TRANSFER)
            },
            onDismiss = { showFileSwitchDialog = false },
        )
    }

    if (confirmLock) {
        RtDialog(
            icon = Icons.Rounded.Lock,
            title = "锁定远端屏幕？",
            message = "被控端会立即锁定。GUI 模式的被控端锁屏后无法继续采集画面，会话可能需要重新连接。",
            confirmLabel = "锁定",
            tone = RtTone.Danger,
            onConfirm = {
                confirmLock = false
                HostController.lockScreen()
            },
            onDismiss = { confirmLock = false },
        )
    }
}

/** 持久化字符串 → [InputMode]；非法值回退触控（契约 §1）。 */
private fun parseInputMode(value: String): InputMode = when (value.lowercase()) {
    "trackpad" -> InputMode.Trackpad
    "lock" -> InputMode.Lock
    else -> InputMode.Touch
}

private fun pointerIconFor(context: Context, shape: Int): PointerIcon = PointerIcon.getSystemIcon(
    context,
    when (shape) {
        1 -> PointerIcon.TYPE_TEXT
        2 -> PointerIcon.TYPE_HAND
        3 -> PointerIcon.TYPE_CROSSHAIR
        4, 5 -> PointerIcon.TYPE_WAIT
        6 -> PointerIcon.TYPE_HELP
        7 -> PointerIcon.TYPE_VERTICAL_DOUBLE_ARROW
        8 -> PointerIcon.TYPE_HORIZONTAL_DOUBLE_ARROW
        9 -> PointerIcon.TYPE_TOP_LEFT_DIAGONAL_DOUBLE_ARROW
        10 -> PointerIcon.TYPE_TOP_RIGHT_DIAGONAL_DOUBLE_ARROW
        11 -> PointerIcon.TYPE_ALL_SCROLL
        12 -> PointerIcon.TYPE_NO_DROP
        else -> PointerIcon.TYPE_ARROW
    },
)

private fun Context.findActivity(): Activity? {
    var ctx: Context? = this
    while (ctx is ContextWrapper) {
        if (ctx is Activity) return ctx
        ctx = ctx.baseContext
    }
    return null
}

private fun Activity.applyImmersive() {
    val controller = WindowCompat.getInsetsController(window, window.decorView)
    controller.systemBarsBehavior =
        WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
    controller.hide(WindowInsetsCompat.Type.systemBars())
}

private fun Activity.clearImmersive() {
    val controller = WindowCompat.getInsetsController(window, window.decorView)
    controller.show(WindowInsetsCompat.Type.systemBars())
}
