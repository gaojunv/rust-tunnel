package com.rusttunnel.controller

import android.content.Context
import com.rusttunnel.controller.audio.RemoteAudioPlayer
import com.rusttunnel.controller.model.ControllerState
import com.rusttunnel.controller.model.RemoteDisplay
import com.rusttunnel.controller.model.StateParser
import com.rusttunnel.controller.stats.StatsRecorder
import java.io.File
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow

/** 协议键位码 / 修饰键位（与 `crates/android-jni/src/keycode.rs` 逐值一致）。 */
private const val PROTO_KEY_SHIFT = 41
private const val PROTO_MOD_SHIFT = 1 shl 2

/**
 * 进程级控制器宿主门面。
 *
 * - 宿主句柄（[handle]）是 Rust `nativeStart` 返回的不透明 `Long`，`0` 表示未启动；
 * - 所有原生调用都经 [Native]（库缺失/异常时不崩溃）；
 * - Rust 回调（[NativeEvents]）只在这里落成 `StateFlow`/`SharedFlow`，Compose 侧收集。
 */
object HostController {
    /** 远端画面逻辑尺寸（[NativeEvents.onFrameInfo]）。 */
    data class FrameInfo(val width: Int, val height: Int, val display: Int)

    /** 需要以 Snackbar / 对话框呈现的一次性事件。 */
    sealed interface Event {
        data class Info(val message: String) : Event
        data class Error(val message: String) : Event
        data class ClipboardReceived(val text: String) : Event
        data class SessionEnded(val reason: String) : Event
    }

    /**
     * 压测计划（`adb shell am start ... --es rt_debug_target HOME-PC`）。
     *
     * 目的：把「连哪个对端、60 fps、高清、记录 N 秒」变成一条命令，避免在平板上逐个点
     * 工具条按钮（压测要反复跑多组参数，手点既慢又容易点偏）。只走既有 [connect] /
     * [setFrameRate] / [setQuality] / [selectDisplay] API，与 UI 操作等价。
     */
    data class DebugPlan(
        /** 目标对端（client_name 或显示名）。 */
        val target: String,
        /** 帧率上限（0 = 不改）。 */
        val fps: Int = 0,
        /** 画质档位（0 均衡 / 1 流畅 / 2 高清 / 3 原生；-1 = 不改）。 */
        val quality: Int = -1,
        /** 目标显示器 id（-1 = 不改）。 */
        val display: Int = -1,
        /** 是否自动开始性能记录（CSV）。 */
        val record: Boolean = true,
        /** 自动结束的秒数（0 = 一直跑，直到收到 stop 命令）。 */
        val seconds: Int = 0,
        /** `RemoteMode`：0 完全控制 / 1 仅观看 / 2 仅文件。 */
        val mode: Int = 0,
    )

    private lateinit var appContext: Context
    private val startLock = Any()

    /** 压测计划与阶段（0 = 等待对端，1 = 已发起连接，2 = 会话已建立并应用参数）。 */
    private val debugLock = Any()
    private var debugPlan: DebugPlan? = null
    private var debugStage = 0
    private var debugStopScheduled = false
    private var debugRecorder: StatsRecorder? = null
    private var debugFile: File? = null

    private val _handle = MutableStateFlow(0L)
    val handle: StateFlow<Long> = _handle.asStateFlow()

    /** 自动启动进行中（宿主尚未就绪）。 */
    private val _starting = MutableStateFlow(false)
    val starting: StateFlow<Boolean> = _starting.asStateFlow()

    private val _state = MutableStateFlow(ControllerState())
    val state: StateFlow<ControllerState> = _state.asStateFlow()

    private val _frameInfo = MutableStateFlow(FrameInfo(0, 0, 0))
    val frameInfo: StateFlow<FrameInfo> = _frameInfo.asStateFlow()

    private val _displays = MutableStateFlow<List<RemoteDisplay>>(emptyList())
    val displays: StateFlow<List<RemoteDisplay>> = _displays.asStateFlow()

    private val _display = MutableStateFlow(0)
    val display: StateFlow<Int> = _display.asStateFlow()

    private val _cursor = MutableStateFlow(-1)
    val cursorShape: StateFlow<Int> = _cursor.asStateFlow()

    private val _quality = MutableStateFlow(0)
    val quality: StateFlow<Int> = _quality.asStateFlow()

    private val _frameRate = MutableStateFlow(30)
    val frameRate: StateFlow<Int> = _frameRate.asStateFlow()

    private val _events = MutableSharedFlow<Event>(extraBufferCapacity = 32)
    val events: SharedFlow<Event> = _events.asSharedFlow()

    /** 远端声音开关（用户偏好；默认开，对应桌面控制端的 `remote_audio_enabled`）。 */
    private val _soundEnabled = MutableStateFlow(true)
    val soundEnabled: StateFlow<Boolean> = _soundEnabled.asStateFlow()

    @Volatile
    private var polling = false

    @Volatile
    private var pollGeneration = 0

    @Volatile
    private var lastEndNoticeAt = 0L

    /** `stop()` 后置位，本次进程运行内不再自动拉起宿主（用户手动启动会复位）。 */
    @Volatile
    private var suppressAutoStart = false

    /** 自动启动参数快照（在锁内读取，避免线程里再碰 SharedPreferences）。 */
    private data class AutoStartArgs(
        val server: String,
        val token: String,
        val clientName: String,
        val tls: Boolean,
        val insecure: Boolean,
    )

    fun attach(context: Context) {
        if (!::appContext.isInitialized) {
            appContext = context.applicationContext
            _soundEnabled.value = Prefs(appContext).audioEnabled
        }
    }

    fun isRunning(): Boolean = _handle.value != 0L

    /**
     * 启动时自动连接：配置齐全且未被本次运行禁止时，在后台线程拉起宿主。
     *
     * 只读 [Prefs]；`start()` 会建 Tokio runtime，不能在主线程调用，因此这里自起线程。
     * 重复调用安全：已在启动 / 已运行 / 已禁止时直接返回。
     */
    fun autoStartIfConfigured(context: Context) {
        attach(context)
        val args = synchronized(startLock) {
            if (_handle.value != 0L || _starting.value || suppressAutoStart) {
                return@synchronized null
            }
            val prefs = Prefs(context.applicationContext)
            if (!prefs.autoStart) return@synchronized null
            val server = prefs.server.trim()
            val token = prefs.token
            val clientName = prefs.clientName.trim()
            if (server.isEmpty() || token.isEmpty() || clientName.isEmpty()) {
                return@synchronized null
            }
            _starting.value = true
            AutoStartArgs(server, token, clientName, prefs.tls, prefs.insecure)
        } ?: return

        val thread = Thread({
            try {
                val error = start(
                    server = args.server,
                    token = args.token,
                    clientName = args.clientName,
                    tls = args.tls,
                    insecure = args.insecure,
                )
                if (error != null) {
                    _events.tryEmit(Event.Error(error))
                }
            } finally {
                _starting.value = false
            }
        }, "rust-tunnel-autostart").apply { isDaemon = true }
        try {
            thread.start()
        } catch (t: Throwable) {
            // 线程都起不来时兜底归位，避免界面永远停在「启动中」。
            _starting.value = false
            _events.tryEmit(Event.Error("自动启动失败：${t.message ?: t.javaClass.simpleName}"))
        }
    }

    /**
     * 启动宿主。返回 `null` 表示成功，否则返回可直接展示的错误文案。
     * 建议在 IO 线程调用（Rust 侧要建 Tokio runtime 并起控制通道）。
     */
    fun start(
        server: String,
        token: String,
        clientName: String,
        tls: Boolean,
        insecure: Boolean,
    ): String? = synchronized(startLock) {
        if (_handle.value != 0L) return null
        if (!::appContext.isInitialized) return "应用上下文未初始化"
        if (!Native.loaded) {
            return "原生库 libandroid_jni.so 未加载：${Native.loadError ?: "未知原因"}"
        }
        val downloadDir = File(appContext.filesDir, "downloads")
        if (!downloadDir.exists() && !downloadDir.mkdirs()) {
            return "无法创建下载目录：${downloadDir.absolutePath}"
        }
        val handle = Native.start(
            server = server.trim(),
            token = token,
            clientName = clientName.trim(),
            downloadDir = downloadDir.absolutePath,
            tls = tls,
            tlsInsecure = insecure,
        )
        if (handle == 0L) {
            return Native.lastError?.let { "启动失败：$it" } ?: "启动失败（地址或 token 无效？）"
        }
        // 把持久化的声音开关同步给引擎：引擎在注入播放器时默认「自动请求转发声音」，
        // 静音偏好必须在下一次会话发出 SetAudioEnabled{true} 之前落到偏好原子位。
        Native.setAudioEnabled(handle, _soundEnabled.value)
        _handle.value = handle
        // 手动启动成功即恢复自动启动资格（`stop()` 曾禁止过）。
        suppressAutoStart = false
        _state.value = ControllerState(connection = "connecting")
        _frameInfo.value = FrameInfo(0, 0, 0)
        _displays.value = emptyList()
        _display.value = 0
        _cursor.value = -1
        _quality.value = 0
        _frameRate.value = 30
        refreshSnapshot()
        startPolling()
        null
    }

    /** 停止宿主；建议在 IO 线程调用（`nativeStop` 最多等待数秒收尾）。 */
    fun stop() {
        // 用户显式停止后，本次进程运行内不再自动拉起。
        suppressAutoStart = true
        RemoteAudioPlayer.stop()
        synchronized(startLock) {
            val handle = _handle.value
            if (handle == 0L) return
            stopPolling()
            Native.setSurface(handle, null)
            Native.stop(handle)
            _handle.value = 0L
            _state.value = ControllerState()
            _frameInfo.value = FrameInfo(0, 0, 0)
            _displays.value = emptyList()
            _display.value = 0
            _cursor.value = -1
        }
    }

    // ── 命令 ────────────────────────────────────────────────────────────────

    fun connect(peer: com.rusttunnel.controller.model.PeerInfo, mode: Int = 0) {
        val handle = _handle.value
        if (handle == 0L) return
        Native.connect(handle, peer.clientName, mode)
    }

    fun cancelSession() {
        val handle = _handle.value
        if (handle == 0L) return
        Native.cancelSession(handle)
    }

    fun sendMouseMove(x: Float, y: Float) {
        val handle = _handle.value
        if (handle == 0L) return
        Native.mouseMove(handle, x, y, _display.value)
    }

    fun sendMouseButton(button: Int, pressed: Boolean) {
        val handle = _handle.value
        if (handle == 0L) return
        Native.mouseButton(handle, button, pressed, _display.value)
    }

    fun sendWheel(dy: Float) = sendWheel(0f, dy)

    /** 横向 + 纵向滚轮（一格 = 1.0）。 */
    fun sendWheel(dx: Float, dy: Float) {
        val handle = _handle.value
        if (handle == 0L) return
        Native.wheel(handle, dx, dy)
    }

    fun sendKey(code: Int, pressed: Boolean, modifiers: Int) {
        val handle = _handle.value
        if (handle == 0L) return
        Native.sendKey(handle, code, pressed, modifiers)
    }

    /** 把 Android `KeyEvent` 的键码映射后按「按下+抬起」点按发送（软键盘用）。 */
    fun sendAndroidKeyTap(androidKeyCode: Int) {
        val handle = _handle.value
        if (handle == 0L) return
        val code = Native.mapKey(androidKeyCode)
        if (code < 0) return
        val modifiers = Native.modifiers(0)
        Native.sendKey(handle, code, true, modifiers)
        Native.sendKey(handle, code, false, modifiers)
    }

    /**
     * 按**协议键位码**点按一次原始按键（软键盘「被控端输入法」模式用）。
     *
     * `shift = true` 时合成「Shift 按下 → 键点按 → Shift 抬起」，与桌面控制器转发修饰键的
     * 方式一致：被控端收到的是真实的上档按键（`!` 即 Shift+1），由它自己的布局与输入法决定字符。
     */
    fun sendRawKeyTap(code: Int, shift: Boolean = false) {
        val handle = _handle.value
        if (handle == 0L) return
        if (!shift) {
            Native.sendKey(handle, code, true, 0)
            Native.sendKey(handle, code, false, 0)
            return
        }
        Native.sendKey(handle, PROTO_KEY_SHIFT, true, PROTO_MOD_SHIFT)
        Native.sendKey(handle, code, true, PROTO_MOD_SHIFT)
        Native.sendKey(handle, code, false, PROTO_MOD_SHIFT)
        Native.sendKey(handle, PROTO_KEY_SHIFT, false, 0)
    }

    fun sendText(text: String) {
        if (text.isEmpty()) return
        val handle = _handle.value
        if (handle == 0L) return
        Native.sendText(handle, text)
    }

    fun setQuality(preset: Int) {
        val handle = _handle.value
        if (handle == 0L) return
        val clamped = preset.coerceIn(0, 3)
        _quality.value = clamped
        Native.setQuality(handle, clamped)
    }

    fun setFrameRate(fps: Int) {
        val handle = _handle.value
        if (handle == 0L) return
        val clamped = fps.coerceIn(15, 120)
        _frameRate.value = clamped
        Native.setFrameRate(handle, clamped)
    }

    fun selectDisplay(display: Int) {
        val handle = _handle.value
        if (handle == 0L) return
        _display.value = display
        Native.selectDisplay(handle, display)
    }

    fun sendClipboard(text: String) {
        val handle = _handle.value
        if (handle == 0L) return
        Native.sendClipboard(handle, text)
    }

    fun requestClipboard() {
        val handle = _handle.value
        if (handle == 0L) return
        Native.requestClipboard(handle)
    }

    fun lockScreen() {
        val handle = _handle.value
        if (handle == 0L) return
        Native.lockScreen(handle)
    }

    /** 开关远端声音：立即作用于当前会话（被控端起停采集）并持久化为下次默认值。 */
    fun setAudioEnabled(enabled: Boolean) {
        if (::appContext.isInitialized) {
            Prefs(appContext).audioEnabled = enabled
        }
        _soundEnabled.value = enabled
        val handle = _handle.value
        if (handle != 0L) {
            Native.setAudioEnabled(handle, enabled)
        }
        if (!enabled) {
            // 立即静音：丢弃已缓冲的包并释放播放器；重新开启后新包会自动重启播放线程。
            RemoteAudioPlayer.stop()
        }
    }

    fun refreshSnapshot() {
        val handle = _handle.value
        if (handle == 0L) return
        val json = Native.snapshot(handle)
        if (json.isNotBlank()) onState(json)
    }

    /** 从界面发一条提示（Snackbar）。 */
    fun info(message: String) {
        _events.tryEmit(Event.Info(message))
    }

    // ── 压测计划（adb 驱动） ────────────────────────────────────────────────

    /**
     * 下发一份压测计划并立即尝试推进。
     *
     * 幂等：重复调用会从「等待对端」重新开始（已在会话中则直接进入「应用参数」阶段）。
     */
    fun setDebugPlan(plan: DebugPlan) {
        synchronized(debugLock) {
            debugPlan = plan
            debugStage = 0
            debugStopScheduled = false
        }
        android.util.Log.i(
            "rt_debug",
            "plan target=${plan.target} fps=${plan.fps} quality=${plan.quality} " +
                "display=${plan.display} record=${plan.record} seconds=${plan.seconds} mode=${plan.mode}",
        )
        maybeRunDebugPlan(_state.value)
    }

    /** 结束压测：取消会话、停止记录。记录文件留在原处，用 adb pull 取走。 */
    fun stopDebugRun() {
        val active = synchronized(debugLock) {
            val had = debugPlan != null
            debugPlan = null
            debugStage = 0
            had
        }
        if (!active) return
        cancelSession()
        stopDebugRecording()
        android.util.Log.i("rt_debug", "stopped by command")
    }

    /** 推进压测计划（由 [onState] 在每次状态更新后调用）。 */
    private fun maybeRunDebugPlan(state: ControllerState) {
        val plan = synchronized(debugLock) { debugPlan } ?: return
        if (!state.isActiveSession) {
            // 已发起连接但会话没起来：保持在阶段 1，等它成功或用户手动结束。
            if (synchronized(debugLock) { debugStage } != 0) return
            if (state.connection != "connected") return
            val peer = state.peers.firstOrNull {
                it.clientName == plan.target || it.label == plan.target
            } ?: return
            synchronized(debugLock) {
                if (debugStage != 0) return
                debugStage = 1
            }
            android.util.Log.i("rt_debug", "connect -> ${peer.clientName}")
            connect(peer, plan.mode)
            return
        }
        // 会话已建立：应用参数只做一次。
        synchronized(debugLock) {
            if (debugStage >= 2) return
            debugStage = 2
        }
        if (plan.fps in 15..120) setFrameRate(plan.fps)
        if (plan.quality in 0..3) setQuality(plan.quality)
        if (plan.display >= 0) selectDisplay(plan.display)
        if (plan.record) startDebugRecording()
        if (plan.seconds > 0) scheduleDebugStop(plan.seconds)
        android.util.Log.i(
            "rt_debug",
            "active: fps=${_frameRate.value} quality=${_quality.value} display=${_display.value}",
        )
    }

    /** 开始压测 CSV 记录（与 UI 的「性能记录」同一实现）。 */
    private fun startDebugRecording() {
        synchronized(debugLock) {
            if (debugRecorder?.isRecording == true) return
        }
        val recorder = StatsRecorder()
        val file = recorder.start(appContext, { _state.value }, { "debug" })
        synchronized(debugLock) {
            debugRecorder = recorder
            debugFile = file
        }
        android.util.Log.i("rt_debug", "recording -> ${file?.absolutePath}")
        if (file != null) _events.tryEmit(Event.Info("压测记录：${file.name}"))
    }

    /** 停止压测 CSV 记录（幂等）。 */
    private fun stopDebugRecording() {
        val recorder = synchronized(debugLock) {
            debugRecorder.also { debugRecorder = null }
        } ?: return
        recorder.stop()
        android.util.Log.i("rt_debug", "recording stopped -> ${recorder.currentFile?.absolutePath}")
    }

    /** 到点自动结束（只调度一次）。 */
    private fun scheduleDebugStop(seconds: Int) {
        synchronized(debugLock) {
            if (debugStopScheduled) return
            debugStopScheduled = true
        }
        Thread({
            try {
                Thread.sleep(seconds * 1000L)
            } catch (_: InterruptedException) {
                return@Thread
            }
            val file = synchronized(debugLock) { debugFile }
            cancelSession()
            stopDebugRecording()
            synchronized(debugLock) {
                debugPlan = null
                debugStage = 0
            }
            android.util.Log.i("rt_debug", "run finished -> ${file?.absolutePath}")
            _events.tryEmit(Event.Info("压测结束：${file?.name ?: "无记录文件"}"))
        }, "rt-debug-stop").apply { isDaemon = true }.start()
    }

    // ── Rust 回调 ───────────────────────────────────────────────────────────

    fun onState(json: String) {
        val previous = _state.value
        val parsed = StateParser.parse(json, previous)
        _state.value = parsed
        if (parsed.remoteWidth > 0 && parsed.remoteHeight > 0 && _frameInfo.value.width == 0) {
            _frameInfo.value = FrameInfo(
                parsed.remoteWidth,
                parsed.remoteHeight,
                _display.value,
            )
        }
        // Rust 的快照带 quality 字符串；以引擎为准同步工具条选中态。
        val qualityPreset = when (parsed.quality) {
            "smooth" -> 1
            "balanced" -> 0
            "hd" -> 2
            "native" -> 3
            else -> null
        }
        if (qualityPreset != null && _quality.value != qualityPreset) {
            _quality.value = qualityPreset
        }
        // 工具条选中的是「帧率上限」：必须读 target_fps（引擎的 frame_rate），不能用实测 fps
        // （实测帧率随时间变化，拿它同步会把选项选成 30/60 之外甚至乱跳）。
        val targetFps = parsed.targetFps
        if (targetFps != null && targetFps in 15..120 && _frameRate.value != targetFps) {
            _frameRate.value = targetFps
        }
        // 只接受**列表里存在**的显示器 id：快照的 `selected_display` 在会话初期是 0
        // （引擎默认值），拿它覆盖会破坏输入坐标与显示器尺寸的匹配。
        if (parsed.display >= 0 &&
            _display.value != parsed.display &&
            _displays.value.any { it.id == parsed.display }
        ) {
            _display.value = parsed.display
        }
        val sessionChanged = previous.session != parsed.session
        if (sessionChanged && parsed.session == "ended") {
            notifySessionEnded(parsed.reason ?: "会话已结束")
        } else if (sessionChanged && previous.isActiveSession && parsed.session == "none") {
            notifySessionEnded(parsed.reason ?: "会话已结束")
        }
        if (sessionChanged && !parsed.isActiveSession) {
            _frameInfo.value = FrameInfo(0, 0, _display.value)
            RemoteAudioPlayer.stop()
        }
        maybeRunDebugPlan(parsed)
    }

    fun onFrameInfo(width: Int, height: Int, display: Int) {
        if (width <= 0 || height <= 0) return
        _frameInfo.value = FrameInfo(width, height, display)
        if (display >= 0 && _display.value != display) {
            _display.value = display
        }
    }

    fun onDisplays(json: String) {
        val parsed = StateParser.parseDisplays(json)
        if (parsed.isNotEmpty()) {
            _displays.value = parsed
            // 当前显示器必须落在列表里：引擎的快照 `selected_display` 在会话初期可能仍是
            // 默认值 0，而显示器 id 来自平台（Windows 是 HMONITOR 值）。用一个不存在的 id
            // 去找输入尺寸会失败，输入坐标就会退回编码帧尺寸 → 鼠标落点整体偏移。
            if (parsed.none { it.id == _display.value }) {
                _display.value = parsed.firstOrNull { it.primary }?.id ?: parsed.first().id
            }
        }
    }

    fun onClipboard(text: String) {
        _events.tryEmit(Event.ClipboardReceived(text))
    }

    fun onCursor(shape: Int) {
        _cursor.value = shape
    }

    fun onSessionEnded(reason: String) {
        notifySessionEnded(reason.ifBlank { "会话已结束" })
    }

    fun onError(message: String) {
        _events.tryEmit(Event.Error(message))
    }

    /** Rust 引擎线程回调：远端 Opus 包（只入队，不阻塞）。 */
    fun onAudioPacket(seq: Long, data: ByteArray) {
        RemoteAudioPlayer.onPacket(seq, data)
    }

    /** Rust 引擎线程回调：被控端音频能力/启停状态（日志用于现场核对；UI 可用性来自状态 JSON）。 */
    fun onAudioStatus(available: Boolean, enabled: Boolean, reason: String?) {
        android.util.Log.i(
            "rt_audio",
            "远端音频状态：available=$available enabled=$enabled reason=${reason ?: "-"}",
        )
    }

    private fun notifySessionEnded(reason: String) {
        val now = System.currentTimeMillis()
        if (now - lastEndNoticeAt < 2000L) return
        lastEndNoticeAt = now
        _events.tryEmit(Event.SessionEnded(reason))
    }

    // ── 快照轮询（onState 是推送，这里兜底；每秒一次）─────────────────────

    private fun startPolling() {
        if (polling) return
        polling = true
        val generation = ++pollGeneration
        Thread({
            while (polling && generation == pollGeneration) {
                try {
                    Thread.sleep(1000)
                } catch (_: InterruptedException) {
                    break
                }
                val handle = _handle.value
                if (handle == 0L) break
                val json = Native.snapshot(handle)
                if (json.isNotBlank() && json.trimStart().startsWith("{")) {
                    onState(json)
                }
            }
        }, "rust-tunnel-snapshot").apply { isDaemon = true }.start()
    }

    private fun stopPolling() {
        polling = false
        pollGeneration++
    }
}
