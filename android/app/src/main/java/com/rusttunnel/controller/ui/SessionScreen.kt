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
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.material.icons.Icons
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
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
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
import kotlinx.coroutines.delay

/** 无操作 4 秒后自动隐藏工具条（契约 §6）；锁定模式例外，见下。 */
private const val AUTO_HIDE_DELAY_MS = 6_000L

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
 * - 顶部是状态胶囊（断开 / 目标 / 路径 / fps / 延迟），底部是浮动控制条；
 * - 工具栏 4 秒无操作自动隐藏，点顶部/底部边缘或「工具栏」小胶囊唤出；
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
    var recording by remember { mutableStateOf(false) }
    var recordingFile by remember { mutableStateOf<File?>(null) }
    // 会话时长（统计 HUD 头部显示）：仅在活跃会话期间每秒递增，离开会话归零。
    var sessionSecs by remember { mutableLongStateOf(0L) }
    LaunchedEffect(state.session) {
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

    // 4 秒无操作自动隐藏。锁定模式下不隐藏（指针被捕获后无法再唤出）；
    // 统计卡片打开时也不隐藏，否则数值刚出现就消失，无法持续观察。
    LaunchedEffect(chromeVisible, interactTick, inputMode, statsVisible) {
        if (chromeVisible && inputMode != InputMode.Lock && !statsVisible) {
            delay(AUTO_HIDE_DELAY_MS)
            chromeVisible = false
        }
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
        if (!chromeVisible) pokeChrome() else confirmDisconnect = true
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
    )

    Box(
        modifier = modifier
            .fillMaxSize()
            .background(Color.Black),
    ) {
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
            // 隐藏态：顶部/底部边缘轻点唤出工具栏，另有一个浮动小胶囊。
            Box(
                modifier = Modifier
                    .align(Alignment.TopCenter)
                    .fillMaxWidth()
                    .height(26.dp)
                    .pointerInput(Unit) { detectTapGestures { pokeChrome() } },
            )
            Box(
                modifier = Modifier
                    .align(Alignment.BottomCenter)
                    .fillMaxWidth()
                    .height(34.dp)
                    .pointerInput(Unit) { detectTapGestures { pokeChrome() } },
            )
            ChromeRevealPill(
                latencyMs = state.latencyMs,
                fps = state.fps,
                onReveal = { pokeChrome() },
                statusColor = if (state.isActiveSession) rt.success else connectionColor(state),
                modifier = Modifier
                    .align(Alignment.BottomCenter)
                    .navigationBarsPadding()
                    .padding(bottom = 12.dp),
            )
        }
    }

    if (confirmDisconnect) {
        RtDialog(
            icon = Icons.Rounded.PowerSettingsNew,
            title = "断开远程会话？",
            message = "画面与控制会立即结束（被控端不受影响）。会话中未完成的文件传输会中断。",
            confirmLabel = "断开",
            tone = RtTone.Danger,
            onConfirm = {
                confirmDisconnect = false
                HostController.cancelSession()
            },
            onDismiss = { confirmDisconnect = false },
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
