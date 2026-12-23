package com.rusttunnel.controller

import android.content.ClipboardManager
import android.content.Context
import android.os.Handler
import android.os.Looper
import com.rusttunnel.controller.audio.RemoteAudioPlayer
import com.rusttunnel.controller.model.ControllerState
import com.rusttunnel.controller.model.PeerInfo
import com.rusttunnel.controller.model.RemoteDisplay
import com.rusttunnel.controller.model.RemoteSession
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
private const val PROTO_KEY_CAPS_LOCK = 16
private const val PROTO_KEY_CTRL = 40
private const val PROTO_KEY_META = 43
private const val PROTO_MOD_CTRL = 1 shl 1
private const val PROTO_MOD_META = 1 shl 3
private const val PROTO_KEY_LETTER_A = 0x100
private const val PROTO_KEY_LETTER_C = PROTO_KEY_LETTER_A + 2
private const val PROTO_KEY_LETTER_V = PROTO_KEY_LETTER_A + 21
private const val PROTO_KEY_LETTER_Z = PROTO_KEY_LETTER_A + 25

/** 剪贴板快捷键的等待：先让文本经控制通道到达被控端并写入系统剪贴板，再发组合键/拉取。 */
private const val CLIPBOARD_SHORTCUT_DELAY_MS = 250L

/** 异常断线自动重连：延迟序列（秒）与最大尝试次数。 */
private val RECONNECT_BACKOFF_MS = longArrayOf(1_000L, 2_000L, 4_000L, 8_000L, 15_000L)
private const val RECONNECT_MAX_ATTEMPTS = 5

/** 重连 connect 发出后多久仍处于非活跃/非等待态就视为这次尝试失败（继续退避）。 */
private const val RETRY_WATCHDOG_MS = 4_000L

/**
 * 退避到点后若控制通道仍未恢复，最多等这么久再判这次尝试超时；
 * 等待期间控制通道一变为 connected 就立刻发出 connect。
 */
private const val RETRY_CONNECT_WAIT_MS = 12_000L

/** 剪贴板自动同步：轮询间隔与文本上限（256 KiB）。 */
private const val CLIPBOARD_POLL_MS = 1_500L
private const val CLIPBOARD_MAX_CHARS = 256 * 1024

/**
 * 进程级控制器宿主门面。
 *
 * - 宿主句柄（[handle]）是 Rust `nativeStart` 返回的不透明 `Long`，`0` 表示未启动；
 * - 所有原生调用都经 [Native]（库缺失/异常时不崩溃）；
 * - Rust 回调（[NativeEvents]）只在这里落成 `StateFlow`/`SharedFlow`，Compose 侧收集。
 */
object HostController {
    /** 连接模式（与 `nativeConnect(handle, target, mode)` 契约 §2 一致）。 */
    object Mode {
        const val CONTROL = 0
        const val VIEW_ONLY = 1
        const val FILE_TRANSFER = 2
    }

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

    /** 优先 H.265/HEVC（默认开）：关闭后向被控端声明的只有 H.264（+ VP9），回退选 H.264。 */
    private val _preferH265 = MutableStateFlow(true)
    val preferH265: StateFlow<Boolean> = _preferH265.asStateFlow()

    /** 文字优先 4:4:4（默认关）：开启且本机探测支持时向被控端声明 HEVC 4:4:4 解码能力。 */
    private val _prefer444 = MutableStateFlow(false)
    val prefer444: StateFlow<Boolean> = _prefer444.asStateFlow()

    /** 当前会话模式（[Mode] 之一）；状态 JSON 的 `mode` 非空时以引擎为准同步。 */
    private val _activeMode = MutableStateFlow(Mode.CONTROL)
    val activeMode: StateFlow<Int> = _activeMode.asStateFlow()

    /** 断线自动重连提示（非 null 时界面显示提示条 +「停止重连」）；无重连 / 已停止时为 null。 */
    private val _reconnectNotice = MutableStateFlow<String?>(null)
    val reconnectNotice: StateFlow<String?> = _reconnectNotice.asStateFlow()

    /** 远端声音播放音量（0..100）。 */
    private val _audioVolume = MutableStateFlow(100)
    val audioVolume: StateFlow<Int> = _audioVolume.asStateFlow()

    // ── 自动重连状态（全部在 reconnectLock 内读写；lastPeer/lastMode 例外标注 volatile） ──
    private val reconnectLock = Any()
    @Volatile
    private var lastPeer: PeerInfo? = null
    @Volatile
    private var lastMode: Int = Mode.CONTROL

    /** 当前（或本轮重连前的）会话是否曾达到 active。 */
    private var sessionWasActive = false

    /** 是否处于自动重连周期（包含等待延迟与重试连接中）。 */
    private var reconnectActive = false

    /**
     * 本轮自动重连开始前就存在的会话 ID 快照。
     *
     * 多开时焦点可能停在另一条已在运行的会话上：只有焦点落到**不在该快照里**的新会话
     * 才说明重连真的建立了（不能把另一条活动的旧会话误判为「重连成功」）。
     */
    private var retryBaselineIds: Set<String> = emptySet()

    /** 本轮已发出的重连次数（0..[RECONNECT_MAX_ATTEMPTS]）。 */
    private var reconnectAttempts = 0

    /** 已发出重连 connect、尚未到达 active / 再次结束。 */
    private var retryInFlight = false

    /** 用户主动断开 / 停止宿主 / 切换模式等：抑制自动重连。 */
    private var userEnded = false

    /** 重连令牌：自增即作废所有在途等待与看门狗。 */
    private var reconnectToken = 0

    private data class RetryPlan(
        val token: Int,
        val attempt: Int,
        val delayMs: Long,
        val peer: PeerInfo,
        val mode: Int,
    )

    // ── 剪贴板自动同步 ────────────────────────────────────────────────────
    private val clipboardLock = Any()
    private var clipboardBaseline: String? = null
    private var clipboardBaselineReady = false

    /** 最近一次收到远端剪贴板内容的时间（写入本机剪贴板有短暂异步，留宽限期避免把旧内容发回）。 */
    private var clipboardRemoteAt = 0L
    private val clipboardLifecycleLock = Any()
    @Volatile
    private var clipboardRunning = false
    @Volatile
    private var clipboardGeneration = 0

    @Volatile
    private var polling = false

    @Volatile
    private var pollGeneration = 0

    @Volatile
    private var lastEndNoticeAt = 0L

    /** `stop()` 后置位，本次进程运行内不再自动拉起宿主（用户手动启动会复位）。 */
    @Volatile
    private var suppressAutoStart = false

    /** 上次下发给保活通知的状态键（`sessionActive|text`，用于去重）。 */
    @Volatile
    private var lastKeepAliveKey: String? = null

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
            val prefs = Prefs(appContext)
            _soundEnabled.value = prefs.audioEnabled
            _audioVolume.value = prefs.audioVolume
            _preferH265.value = prefs.preferH265
            _prefer444.value = prefs.prefer444
            RemoteAudioPlayer.setVolume(_audioVolume.value)
        }
    }

    fun isRunning(): Boolean = _handle.value != 0L

    /**
     * 宿主已在运行但保活服务尚未拉起时补拉一次。
     *
     * 冷启动瞬间（`Application.onCreate` 里自动启动宿主）若被 Android 12+ 的后台启动限制
     * 拦下，回到 Activity 前台时补上；服务已在运行时为空操作。
     */
    fun ensureKeepAlive() {
        if (_handle.value == 0L || !::appContext.isInitialized) return
        KeepAliveService.start(appContext)
    }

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
        val prefs = Prefs(appContext)
        val savedQuality = prefs.quality
        val savedFrameRate = prefs.frameRate
        val savedSound = prefs.audioEnabled
        val savedPreferH265 = prefs.preferH265
        val savedPrefer444 = prefs.prefer444
        // 把持久化的声音开关 / 音量 / 画质 / 帧率 / H.265 与 4:4:4 开关同步给引擎：引擎在注入
        // 播放器时默认「自动请求转发声音」，偏好必须在下一会话发出命令之前落到引擎偏好与 UI 镜像。
        Native.setAudioEnabled(handle, savedSound)
        Native.setQuality(handle, savedQuality)
        Native.setFrameRate(handle, savedFrameRate)
        Native.setPreferH265(handle, savedPreferH265)
        // 4:4:4 依赖优先 H.265：关闭 H.265 时不得再声明 HEVC 4:4:4。
        Native.setPrefer444(handle, savedPrefer444 && savedPreferH265)
        _soundEnabled.value = savedSound
        _preferH265.value = savedPreferH265
        _prefer444.value = savedPrefer444 && savedPreferH265
        _audioVolume.value = prefs.audioVolume
        RemoteAudioPlayer.setVolume(_audioVolume.value)
        _handle.value = handle
        // 手动启动成功即恢复自动启动资格（`stop()` 曾禁止过）。
        suppressAutoStart = false
        _state.value = ControllerState(connection = "connecting")
        _frameInfo.value = FrameInfo(0, 0, 0)
        _displays.value = emptyList()
        _display.value = 0
        _cursor.value = -1
        _quality.value = savedQuality
        _frameRate.value = savedFrameRate
        synchronized(reconnectLock) {
            lastPeer = null
            lastMode = Mode.CONTROL
            sessionWasActive = false
            userEnded = false
            cancelReconnectLocked()
        }
        _reconnectNotice.value = null
        _activeMode.value = Mode.CONTROL
        refreshSnapshot()
        startPolling()
        startClipboardMonitor()
        // 前台保活服务：宿主运行期间常驻；最小化后进程不被冻结，控制通道/会话心跳不断。
        KeepAliveService.start(appContext)
        lastKeepAliveKey = null
        updateKeepAlive(_state.value)
        null
    }

    /** 停止宿主；建议在 IO 线程调用（`nativeStop` 最多等待数秒收尾）。 */
    fun stop() {
        // 用户显式停止后，本次进程运行内不再自动拉起。
        suppressAutoStart = true
        RemoteAudioPlayer.stop()
        stopClipboardMonitor()
        if (::appContext.isInitialized) {
            lastKeepAliveKey = null
            KeepAliveService.stop(appContext)
        }
        synchronized(reconnectLock) {
            lastPeer = null
            lastMode = Mode.CONTROL
            sessionWasActive = false
            userEnded = true
            cancelReconnectLocked()
        }
        _reconnectNotice.value = null
        _activeMode.value = Mode.CONTROL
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

    /**
     * 连接在线设备。[mode] 见 [Mode]（0 完全控制 / 1 仅观看 / 2 仅文件传输）。
     *
     * 每次用户（或压测计划）主动发起连接都会终止上一轮自动重连并清空重试计数；
     * 最近一次的对端与模式供断线自动重连使用。
     */
    fun connect(peer: PeerInfo, mode: Int = Mode.CONTROL) {
        val handle = _handle.value
        if (handle == 0L) return
        val clamped = mode.coerceIn(Mode.CONTROL, Mode.FILE_TRANSFER)
        synchronized(reconnectLock) {
            cancelReconnectLocked()
            sessionWasActive = false
            userEnded = false
            lastPeer = peer
            lastMode = clamped
        }
        _reconnectNotice.value = null
        _activeMode.value = clamped
        Native.connect(handle, peer.clientName, clamped)
    }

    /** 用户主动取消 / 断开当前**焦点**会话：抑制本次会话的自动重连（多开时其余会话保持运行）。 */
    fun cancelSession() {
        val handle = _handle.value
        synchronized(reconnectLock) {
            userEnded = true
            cancelReconnectLocked()
        }
        _reconnectNotice.value = null
        if (handle == 0L) return
        Native.cancelSession(handle)
    }

    /**
     * 切换焦点会话（多开）：画面/工具条跟随该会话，其余会话仍在后台保持连接。
     *
     * 纯切焦点不算会话结束：取消上一场等待中的自动重连并清提示，把新焦点记为后续自动
     * 重连目标；新会话是否已 active 决定它之后的断线是否走自动重连。
     */
    fun focusSession(sessionId: String) {
        val handle = _handle.value
        if (handle == 0L || sessionId.isBlank()) return
        val state = _state.value
        if (focusSessionId(state) == sessionId) return
        val target = state.sessions.firstOrNull { it.sessionId == sessionId } ?: return
        synchronized(reconnectLock) {
            cancelReconnectLocked()
            sessionWasActive = target.isActive
            userEnded = false
            syncReconnectTargetLocked(target)
        }
        _reconnectNotice.value = null
        // 乐观更新工具条模式；几何读数不在这里清——切换失败（目标刚好结束）时旧会话仍在
        // 播帧，Rust 侧不会重发 onFrameInfo，清掉会让画面一直停在「正在接收远程画面」。
        // 真正切换后由 Rust 复位几何并在新焦点首帧回调 onFrameInfo，onState 再同步其余状态。
        modeFromState(target.mode)?.let { _activeMode.value = it }
        Native.focusSession(handle, sessionId)
    }

    /**
     * 只断开指定会话（不影响其它会话）。
     *
     * 断开的是当前焦点会话时同步取消自动重连并清提示（与 [cancelSession] 一致）；
     * 非焦点会话直接让引擎移除，当前画面不受影响。
     */
    fun abortSession(sessionId: String) {
        val handle = _handle.value
        if (handle == 0L || sessionId.isBlank()) return
        if (focusSessionId(_state.value) == sessionId) {
            synchronized(reconnectLock) {
                userEnded = true
                cancelReconnectLocked()
            }
            _reconnectNotice.value = null
        }
        Native.abortSession(handle, sessionId)
    }

    /** 界面「停止重连」：终止自动重连周期；若正在等待被控端确认则一并取消本次连接。 */
    fun stopReconnect() {
        val handle = _handle.value
        val cancelPending = synchronized(reconnectLock) {
            userEnded = true
            cancelReconnectLocked()
            handle != 0L && _state.value.isPendingSession
        }
        _reconnectNotice.value = null
        if (cancelPending) Native.cancelSession(handle)
    }

    /**
     * 结束当前会话并以另一模式重新连接同一对端（例如从完全控制切到仅文件传输）。
     *
     * 先取消当前会话并等它真正结束（最多 3 秒）再发起新连接，避免与旧会话清理竞争；
     * 这是一次用户显式操作，不会触发自动重连循环。
     */
    fun switchModeAndReconnect(mode: Int) {
        val handle = _handle.value
        if (handle == 0L) return
        val peer = synchronized(reconnectLock) { lastPeer } ?: return
        val clamped = mode.coerceIn(Mode.CONTROL, Mode.FILE_TRANSFER)
        synchronized(reconnectLock) {
            userEnded = true
            cancelReconnectLocked()
        }
        _reconnectNotice.value = null
        Native.cancelSession(handle)
        Thread({
            val deadline = System.currentTimeMillis() + 3_000L
            while (System.currentTimeMillis() < deadline && _handle.value == handle) {
                val session = _state.value.session
                if (session != "active" && session != "awaiting_approval" && session != "connecting") break
                try {
                    Thread.sleep(80L)
                } catch (_: InterruptedException) {
                    return@Thread
                }
            }
            try {
                Thread.sleep(120L)
            } catch (_: InterruptedException) {
                return@Thread
            }
            if (_handle.value != handle) return@Thread
            connect(peer, clamped)
        }, "rust-tunnel-mode-switch").apply { isDaemon = true }.start()
    }

    /** 当前会话是否允许向远端发送输入（仅观看 / 仅文件传输出不发送鼠标 / 键盘 / 滚轮 / 文本）。 */
    fun allowsRemoteInput(): Boolean {
        val parsed = modeFromState(_state.value.mode)
        if (parsed != null) return parsed == Mode.CONTROL
        return _activeMode.value == Mode.CONTROL
    }

    fun sendMouseMove(x: Float, y: Float) {
        if (!allowsRemoteInput()) return
        val handle = _handle.value
        if (handle == 0L) return
        Native.mouseMove(handle, x, y, _display.value)
    }

    fun sendMouseButton(button: Int, pressed: Boolean) {
        if (!allowsRemoteInput()) return
        val handle = _handle.value
        if (handle == 0L) return
        Native.mouseButton(handle, button, pressed, _display.value)
    }

    fun sendWheel(dy: Float) = sendWheel(0f, dy)

    /** 横向 + 纵向滚轮（一格 = 1.0）。 */
    fun sendWheel(dx: Float, dy: Float) {
        if (!allowsRemoteInput()) return
        val handle = _handle.value
        if (handle == 0L) return
        Native.wheel(handle, dx, dy)
    }

    fun sendKey(code: Int, pressed: Boolean, modifiers: Int) {
        if (!allowsRemoteInput()) return
        val handle = _handle.value
        if (handle == 0L) return
        Native.sendKey(handle, code, pressed, modifiers)
    }

    /** 把 Android `KeyEvent` 的键码映射后按「按下+抬起」点按发送（软键盘用）。 */
    fun sendAndroidKeyTap(androidKeyCode: Int) {
        if (!allowsRemoteInput()) return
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
        if (!allowsRemoteInput()) return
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
        if (text.isEmpty() || !allowsRemoteInput()) return
        val handle = _handle.value
        if (handle == 0L) return
        Native.sendText(handle, text)
    }

    /** 剪贴板快捷键的延时发送队列（主线程 Looper，只在内存里等，不阻塞调用方）。 */
    private val shortcutHandler = Handler(Looper.getMainLooper())

    /** 焦点会话被控端的平台标识（`macos` / `windows` / `linux`…）；无会话或未知为空串。 */
    fun focusedPeerPlatform(): String {
        val state = _state.value
        val session = state.focusedSession ?: return ""
        if (session.platform.isNotBlank()) return session.platform
        val client = session.peerClient
        if (client.isBlank()) return ""
        return state.peers.firstOrNull { it.clientName == client }?.platform.orEmpty()
    }

    /** 被控端是 macOS 用 ⌘（协议 META），其余平台用 Ctrl。返回 (协议键位码, 修饰键位)。 */
    private fun primaryModifier(): Pair<Int, Int> {
        val platform = focusedPeerPlatform().lowercase()
        return if (platform.contains("mac") || platform.contains("darwin")) {
            PROTO_KEY_META to PROTO_MOD_META
        } else {
            PROTO_KEY_CTRL to PROTO_MOD_CTRL
        }
    }

    /**
     * 发送一次「主修饰键 + 键」组合（macOS 为 ⌘，Windows / Linux 为 Ctrl）。
     *
     * 顺序：修饰按下 → 键按下 → 键抬起 → 修饰抬起；修饰键与键带同一修饰位图，与被控端
     * `InputGate` 的按下/抬起配对约定一致（不会把修饰键留在按下状态）。
     */
    fun sendPrimaryShortcut(code: Int) {
        if (!allowsRemoteInput()) return
        val handle = _handle.value
        if (handle == 0L) return
        val (modKey, modBit) = primaryModifier()
        Native.sendKey(handle, modKey, true, modBit)
        Native.sendKey(handle, code, true, modBit)
        Native.sendKey(handle, code, false, modBit)
        Native.sendKey(handle, modKey, false, 0)
    }

    /**
     * 复制远端所选：发 {⌘/Ctrl}+C，稍等再拉取远端剪贴板（`ClipboardReceived` 会把文本写进
     * 本机剪贴板并提示）。
     */
    fun copyFromRemote() {
        if (!allowsRemoteInput()) return
        val handle = _handle.value
        if (handle == 0L) return
        sendPrimaryShortcut(PROTO_KEY_LETTER_C)
        shortcutHandler.postDelayed({
            if (_handle.value == handle) requestClipboard()
        }, CLIPBOARD_SHORTCUT_DELAY_MS)
    }

    /** 粘贴文本到远端：先把文本写进远端剪贴板，稍等再发 {⌘/Ctrl}+V（否则会贴到旧内容）。 */
    fun pasteToRemote(text: String) {
        if (text.isEmpty() || !allowsRemoteInput()) return
        val handle = _handle.value
        if (handle == 0L) return
        sendClipboard(text)
        shortcutHandler.postDelayed({
            if (_handle.value == handle) sendPrimaryShortcut(PROTO_KEY_LETTER_V)
        }, CLIPBOARD_SHORTCUT_DELAY_MS)
    }

    /** 全选（{⌘/Ctrl}+A）。 */
    fun selectAllOnRemote() = sendPrimaryShortcut(PROTO_KEY_LETTER_A)

    /** 撤销（{⌘/Ctrl}+Z）。 */
    fun undoOnRemote() = sendPrimaryShortcut(PROTO_KEY_LETTER_Z)

    /** 切换被控端大小写锁定（Caps Lock 点按；协议键位码 16）。 */
    fun toggleCapsLock() {
        if (!allowsRemoteInput()) return
        val handle = _handle.value
        if (handle == 0L) return
        Native.sendKey(handle, PROTO_KEY_CAPS_LOCK, true, 0)
        Native.sendKey(handle, PROTO_KEY_CAPS_LOCK, false, 0)
    }

    /** 画质档位：立即下发并持久化（下次启动宿主沿用）。 */
    fun setQuality(preset: Int) {
        val handle = _handle.value
        if (handle == 0L) return
        val clamped = preset.coerceIn(0, 3)
        _quality.value = clamped
        if (::appContext.isInitialized) Prefs(appContext).quality = clamped
        Native.setQuality(handle, clamped)
    }

    /** 帧率上限：立即下发并持久化（下次启动宿主沿用；引擎允许 15..120）。 */
    fun setFrameRate(fps: Int) {
        val handle = _handle.value
        if (handle == 0L) return
        val clamped = fps.coerceIn(15, 120)
        _frameRate.value = clamped
        if (::appContext.isInitialized) Prefs(appContext).frameRate = clamped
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

    // ── 文件浏览 / 传输（结果与进度由状态 JSON 的 remote_* / transfers 字段异步推回） ──

    /** 列出被控端目录（`path == ""` 为虚拟根）；条目经 [state] 更新。 */
    fun listRemoteDir(path: String) {
        val handle = _handle.value
        if (handle == 0L) return
        Native.listDir(handle, path)
    }

    /** 下载被控端文件到宿主下载目录。 */
    fun downloadRemoteFile(path: String) {
        val handle = _handle.value
        if (handle == 0L) return
        Native.downloadFile(handle, path)
    }

    /** 上传本机文件到被控端（`remotePath` 为含文件名的远端虚拟路径）。 */
    fun uploadLocalFile(localPath: String, remotePath: String) {
        val handle = _handle.value
        if (handle == 0L || localPath.isBlank() || remotePath.isBlank()) return
        Native.uploadFile(handle, localPath, remotePath)
    }

    /** 取消一次在途传输（`id` 取自状态 JSON 的 `transfers[].id`；负数忽略）。 */
    fun cancelTransfer(id: Long) {
        val handle = _handle.value
        if (handle == 0L || id < 0L) return
        Native.cancelTransfer(handle, id)
    }

    /** 设置远端声音播放音量（0..100）：立即作用于当前播放器并持久化。 */
    fun setAudioVolume(percent: Int) {
        val clamped = percent.coerceIn(0, 100)
        _audioVolume.value = clamped
        if (::appContext.isInitialized) Prefs(appContext).audioVolume = clamped
        RemoteAudioPlayer.setVolume(clamped)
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

    /** 开关「优先 H.265」：持久化，并在宿主运行时立即作用于下一次会话的编解码协商。 */
    fun setPreferH265(enabled: Boolean) {
        if (::appContext.isInitialized) {
            Prefs(appContext).preferH265 = enabled
        }
        _preferH265.value = enabled
        val handle = _handle.value
        if (handle != 0L) {
            Native.setPreferH265(handle, enabled)
        }
        // 关闭 H.265 时联动关闭 4:4:4（HEVC 4:4:4 依赖优先 H.265）。
        if (!enabled && _prefer444.value) {
            setPrefer444(false)
        }
    }

    /** 开关文字优先 4:4:4：持久化，并在宿主运行时立即作用于下一次会话的编解码协商。 */
    fun setPrefer444(enabled: Boolean) {
        // HEVC 4:4:4 依赖优先 H.265：关闭 H.265 时不允许打开 4:4:4。
        val effective = enabled && _preferH265.value
        if (::appContext.isInitialized) {
            Prefs(appContext).prefer444 = effective
        }
        _prefer444.value = effective
        val handle = _handle.value
        if (handle != 0L) {
            Native.setPrefer444(handle, effective)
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
        // 会话模式：状态 JSON 的 `mode` 非空时以引擎为准，同步工具条 / 输入抑制判断。
        val parsedMode = modeFromState(parsed.mode)
        if (parsedMode != null && _activeMode.value != parsedMode) {
            _activeMode.value = parsedMode
        }

        // ── 多开会话生命周期（焦点语义） ─────────────────────────────────────
        val prevFocusId = focusSessionId(previous)
        val newFocusId = focusSessionId(parsed)
        val sessionsKnown = parsed.sessions.isNotEmpty() || previous.sessions.isNotEmpty()
        val focusChanged = prevFocusId != newFocusId
        // 只有焦点会话真的从 sessions 消失（或旧版不带 sessions 时阶段从进行中转结束）
        // 才算「焦点会话结束」；纯切焦点（旧会话仍在 sessions 里）不算结束，不触发重连/提示。
        val focusedVanished = sessionsKnown && prevFocusId != null &&
            parsed.sessions.none { it.sessionId == prevFocusId }
        val legacyEnded = !sessionsKnown && parsed.session != previous.session &&
            isSessionEndTransition(previous, parsed)
        if (focusedVanished || legacyEnded) {
            val reason = sessionEndReason(previous, parsed, prevFocusId)
            onSessionEndedInternal(reason)
            notifySessionEnded(reason)
        }
        // 这次焦点变化是不是自动重连 connect 出的新会话（重连开始后才出现的新 id）？
        val retriedArrival = newFocusId != null && synchronized(reconnectLock) {
            retryInFlight && newFocusId !in retryBaselineIds
        }
        if (focusChanged) {
            // 焦点切换（含焦点会话消失后引擎把焦点移交给另一条）：停播上一场的缓冲声音。
            // 不清 `_frameInfo`——Rust 复位几何后会为新焦点首帧回调 onFrameInfo（它可能
            // 先于 onState 到达，在这里清掉会把新几何又抹成 0）；几何只由 onFrameInfo 更新。
            RemoteAudioPlayer.stop()
            synchronized(reconnectLock) {
                if (!focusedVanished && !retriedArrival && (sessionsKnown || newFocusId != null)) {
                    // 用户/新连接切到另一条会话：取消上一场的重连等待，把新焦点记为重连目标。
                    cancelReconnectLocked()
                    sessionWasActive = parsed.isFocusedSessionActive
                    parsed.focusedSession?.let { syncReconnectTargetLocked(it) }
                    if (newFocusId != null) userEnded = false
                } else if (retriedArrival) {
                    // 重连出的新会话刚出现（可能还在等待确认）：它尚未 active，重新计。
                    sessionWasActive = false
                    parsed.focusedSession?.let { syncReconnectTargetLocked(it) }
                }
            }
            if (!focusedVanished && !retriedArrival) _reconnectNotice.value = null
            // 声音只跟焦点会话走：引擎的 AudioSink 是全局的，多开时若其它会话也在请求转发，
            // 两路音频会混在同一个播放器里。按会话 id 把其余会话逐一静音（不依赖焦点，避免
            // 在切焦点完成前后误伤新焦点），再按用户当前的声音开关恢复新焦点。
            val handle = _handle.value
            if (handle != 0L && newFocusId != null) {
                for (session in parsed.sessions) {
                    if (session.sessionId != newFocusId) {
                        Native.setAudioEnabledFor(handle, session.sessionId, false)
                    }
                }
                Native.setAudioEnabled(handle, _soundEnabled.value)
            }
        }
        if (parsed.isFocusedSessionActive) {
            onSessionBecameActive(newFocusId)
            // 旧焦点会话结束且未进入重连（用户主动断开 / 不该重连）时，把新焦点记为重连目标；
            // 若正在为旧会话重连则保留原 lastPeer，重连成功前不覆盖。
            if (focusedVanished) {
                synchronized(reconnectLock) {
                    if (!reconnectActive && !retryInFlight) {
                        parsed.focusedSession?.let { syncReconnectTargetLocked(it) }
                    }
                }
            }
        }
        // 离开 active（切到等待中的新会话 / 全部结束）：按既有语义清掉画面几何读数并停播
        // 旧会话声音（连接本身保持运行/由重连状态机处理）。
        if (parsed.session != previous.session && !parsed.isFocusedSessionActive) {
            _frameInfo.value = FrameInfo(0, 0, _display.value)
            RemoteAudioPlayer.stop()
        }
        updateKeepAlive(parsed)
        maybeRunDebugPlan(parsed)
    }

    /**
     * 把连接/会话状态同步给保活服务：会话进行中才持 partial wake lock（切后台/锁屏时
     * CPU 不休眠，数据面 1s 心跳不断），其余时间只保留前台服务本身（防进程冻结）。
     * 状态没变时不打扰系统。
     */
    @Synchronized
    private fun updateKeepAlive(state: ControllerState) {
        if (!::appContext.isInitialized) return
        val active = state.isFocusedSessionActive || state.isPendingSession
        val text = when {
            state.isFocusedSessionActive -> {
                // 多开时在文案里带会话总数；设备名取焦点会话摘要（缺失回落到顶层 target）。
                val total = state.sessions.size
                val name = (state.focusedSession?.label ?: state.target).orEmpty()
                val title = if (total > 1) "远程控制会话进行中（$total 个）" else "远程控制会话进行中"
                if (name.isNotBlank()) "$title：$name" else title
            }

            state.session == "awaiting_approval" -> "等待被控端确认…"
            state.session == "connecting" -> "正在建立远程会话…"
            state.connection == "connected" -> "控制通道已连接，切到后台也保持在线"
            state.connection == "connecting" -> "正在连接服务器…"
            state.connection == "disconnected" -> "连接已断开，正在自动重连…"
            state.connection == "rejected" -> "注册被拒绝，请检查配置"
            else -> "控制通道保持在线"
        }
        val key = "$active|$text"
        if (key == lastKeepAliveKey) return
        lastKeepAliveKey = key
        KeepAliveService.update(appContext, sessionActive = active, text = text)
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
        // 把刚收到的远端内容记为同步基线：自动同步不会再把它发回远端（防回环）。
        // 自动同步关闭时保持「未就绪」，下次开启先以当前剪贴板为基线，避免旧内容被立刻外发。
        val autoSync = ::appContext.isInitialized && Prefs(appContext).clipboardAutoSync
        synchronized(clipboardLock) {
            clipboardBaseline = text
            clipboardBaselineReady = autoSync
            clipboardRemoteAt = System.currentTimeMillis()
        }
        _events.tryEmit(Event.ClipboardReceived(text))
    }

    fun onCursor(shape: Int) {
        _cursor.value = shape
    }

    fun onSessionEnded(reason: String) {
        val text = reason.ifBlank { "会话已结束" }
        onSessionEndedInternal(text)
        notifySessionEnded(text)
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

    // ── 自动重连 ────────────────────────────────────────────────────────────

    private fun modeFromState(value: String?): Int? = when (value?.lowercase()) {
        "control" -> Mode.CONTROL
        "view_only" -> Mode.VIEW_ONLY
        "file_transfer" -> Mode.FILE_TRANSFER
        else -> null
    }

    /** 焦点会话 ID（优先 `sessions` 里的焦点摘要，兜底顶层 `session_id`）。 */
    private fun focusSessionId(state: ControllerState): String? =
        state.focusedSession?.sessionId ?: state.sessionId

    /**
     * 焦点会话消失时的展示原因：只有引擎的 `reason` 确实属于刚结束的那一场时才采用
     * （焦点已移交到另一条活动会话时，顶层 `reason` 可能仍是上一场残留）。
     */
    private fun sessionEndReason(
        previous: ControllerState,
        current: ControllerState,
        prevFocusId: String?,
    ): String {
        val fromEngine = current.reason?.takeIf { it.isNotBlank() }
        if (fromEngine != null) {
            val belongsToEnded = current.session != "active" ||
                current.sessionId == null || current.sessionId == prevFocusId
            if (belongsToEnded) return fromEngine
        }
        return when {
            previous.isFocusedSessionActive -> "连接已断开"
            previous.isPendingSession -> "连接已取消"
            else -> "会话已结束"
        }
    }

    /** 把焦点会话摘要记为自动重连目标（必须在 [reconnectLock] 内调用）。 */
    private fun syncReconnectTargetLocked(session: RemoteSession) {
        val client = session.peerClient.ifBlank { session.peerName }
        if (client.isBlank()) return
        val peers = _state.value.peers
        lastPeer = peers.firstOrNull { it.clientName == client } ?: PeerInfo(
            clientName = client,
            displayName = session.peerName,
            platform = "",
            displays = 1,
        )
        modeFromState(session.mode)?.let { lastMode = it }
    }

    /** 会话从进行中转入结束（`ended`，或直接从 `active/pending` 掉回 `none`）。 */
    private fun isSessionEndTransition(previous: ControllerState, current: ControllerState): Boolean {
        if (current.session == "active") return false
        if (current.session == "ended") return true
        return current.session == "none" && (previous.isActiveSession || previous.isPendingSession)
    }

    /** 必须在 [reconnectLock] 内调用：作废在途等待 / 看门狗并清零计数。 */
    private fun cancelReconnectLocked() {
        reconnectToken++
        reconnectActive = false
        reconnectAttempts = 0
        retryInFlight = false
        retryBaselineIds = emptySet()
    }

    private fun autoReconnectEnabled(): Boolean =
        if (::appContext.isInitialized) Prefs(appContext).autoReconnect else true

    /**
     * 焦点会话到达 active：结束重连周期（若刚从重连恢复则清除提示并通知一次）。
     *
     * 多开时重连周期中焦点可能仍停在另一条早已 active 的会话上：只有焦点落到本轮重连
     * 才出现的新会话（id 不在 [retryBaselineIds] 里）才算重连成功。
     */
    private fun onSessionBecameActive(focusedId: String?) {
        var recovered = false
        synchronized(reconnectLock) {
            val retriedArrival = focusedId != null && focusedId !in retryBaselineIds
            if (reconnectActive && !retriedArrival) {
                sessionWasActive = true
                return
            }
            sessionWasActive = true
            retryInFlight = false
            if (reconnectActive || reconnectAttempts > 0) {
                recovered = true
                reconnectToken++
                reconnectActive = false
                reconnectAttempts = 0
                retryBaselineIds = emptySet()
            }
        }
        if (recovered) {
            _reconnectNotice.value = null
            _events.tryEmit(Event.Info("自动重连成功"))
        }
    }

    /**
     * 会话结束（状态机推进或 `onSessionEnded` 回调，二者可能重复到达）。
     *
     * 幂等：同一轮结束只调度一次重连。仅当本轮会话曾到达 active（或这是一次重连尝试）
     * 且不是用户主动结束时才进入退避重试；次数用尽/关闭开关/主动取消时清理提示。
     */
    private fun onSessionEndedInternal(reason: String) {
        val handle = _handle.value
        var plan: RetryPlan? = null
        var giveUp = false
        var clearOnly = false
        synchronized(reconnectLock) {
            val relevant = sessionWasActive || retryInFlight
            sessionWasActive = false
            retryInFlight = false
            if (!relevant) return
            if (userEnded || handle == 0L || _state.value.connection == "stopped") {
                cancelReconnectLocked()
                clearOnly = true
                return@synchronized
            }
            val peer = lastPeer
            if (peer == null || !autoReconnectEnabled()) {
                cancelReconnectLocked()
                clearOnly = true
                return@synchronized
            }
            val next = reconnectAttempts + 1
            if (next > RECONNECT_MAX_ATTEMPTS) {
                cancelReconnectLocked()
                giveUp = true
                return@synchronized
            }
            reconnectAttempts = next
            reconnectActive = true
            // 基准：当前仍存在的会话 id（重连出的新会话不在其中 → 可识别为「重连到达」）。
            retryBaselineIds = _state.value.sessions.map { it.sessionId }.toSet()
            val token = ++reconnectToken
            plan = RetryPlan(
                token = token,
                attempt = next,
                delayMs = RECONNECT_BACKOFF_MS[(next - 1).coerceIn(0, RECONNECT_BACKOFF_MS.lastIndex)],
                peer = peer,
                mode = lastMode,
            )
        }
        when {
            giveUp -> {
                _reconnectNotice.value = null
                _events.tryEmit(
                    Event.Info("自动重连失败：已重试 $RECONNECT_MAX_ATTEMPTS 次（$reason）"),
                )
            }

            clearOnly -> _reconnectNotice.value = null
            plan != null -> {
                val p = plan!!
                _reconnectNotice.value =
                    "连接中断，${p.delayMs / 1000} 秒后自动重连（第 ${p.attempt}/$RECONNECT_MAX_ATTEMPTS 次）"
                launchRetry(p)
            }
        }
    }

    /**
     * 等待退避延迟后发起一次重连 connect；等待期间令牌变化（用户取消 / 新连接）即放弃。
     *
     * 退避到点后先确认控制通道已恢复（`connection == "connected"`）再发 connect：控制通道
     * 自己也在重连，若此时盲目 `Native.connect`，引擎会因上行通道尚未 attach 而静默丢弃
     * 这条请求，只能等 4 秒看门狗判失败、再吃一档退避——这是以前「回到前台要等十几秒才连上」
     * 的主要原因。现在等待期间控制通道一就绪就立刻发起 connect。
     */
    private fun launchRetry(plan: RetryPlan) {
        Thread({
            try {
                Thread.sleep(plan.delayMs)
            } catch (_: InterruptedException) {
                return@Thread
            }
            val deadline = System.currentTimeMillis() + RETRY_CONNECT_WAIT_MS
            while (true) {
                var waitControl = false
                var controlTimedOut = false
                val ready = synchronized(reconnectLock) {
                    val handle = _handle.value
                    when {
                        !reconnectActive || reconnectToken != plan.token || handle == 0L ||
                            userEnded || !autoReconnectEnabled() -> false

                        _state.value.connection == "connected" -> {
                            retryInFlight = true
                            true
                        }

                        System.currentTimeMillis() >= deadline -> {
                            retryInFlight = true
                            controlTimedOut = true
                            false
                        }

                        else -> {
                            waitControl = true
                            false
                        }
                    }
                }
                if (ready) break
                if (controlTimedOut) {
                    _reconnectNotice.value =
                        "正在自动重连（第 ${plan.attempt}/$RECONNECT_MAX_ATTEMPTS 次）…"
                    // retryInFlight 已置位：onSessionEndedInternal 据此按失败排下一档退避。
                    onSessionEndedInternal("等待控制通道恢复超时")
                    return@Thread
                }
                if (waitControl) {
                    _reconnectNotice.value =
                        "正在自动重连（第 ${plan.attempt}/$RECONNECT_MAX_ATTEMPTS 次），等待网络恢复…"
                    try {
                        Thread.sleep(100L)
                    } catch (_: InterruptedException) {
                        return@Thread
                    }
                    continue
                }
                // 令牌变化 / 用户取消 / 开关关闭 / 句柄失效：结束本轮重连并清掉提示。
                val stale = synchronized(reconnectLock) {
                    if (reconnectToken == plan.token) {
                        cancelReconnectLocked()
                        true
                    } else {
                        false
                    }
                }
                if (stale) _reconnectNotice.value = null
                return@Thread
            }
            val handle = _handle.value
            _reconnectNotice.value = "正在自动重连（第 ${plan.attempt}/$RECONNECT_MAX_ATTEMPTS 次）…"
            _activeMode.value = plan.mode
            Native.connect(handle, plan.peer.clientName, plan.mode)
            launchRetryWatchdog(plan.token)
        }, "rust-tunnel-reconnect").apply { isDaemon = true }.start()
    }

    /**
     * 重连 connect 发出后若 4 秒仍停在非活跃且非等待态（服务端/引擎没有响应这次请求），
     * 视为这次尝试失败并继续下一档退避；等待被控端确认（awaiting_approval）/ 建连中则不计。
     */
    private fun launchRetryWatchdog(token: Int) {
        Thread({
            try {
                Thread.sleep(RETRY_WATCHDOG_MS)
            } catch (_: InterruptedException) {
                return@Thread
            }
            val failed = synchronized(reconnectLock) {
                val state = _state.value
                val focusedId = focusSessionId(state)
                // 只有焦点落到本轮重连新建立的会话才说明 connect 生效；停在多开的另一条
                // 旧会话上不代表这次重连成功，超时仍按失败进入下一档退避。
                val retriedArrival = focusedId != null && focusedId !in retryBaselineIds
                reconnectActive && retryInFlight && reconnectToken == token && _handle.value != 0L &&
                    !retriedArrival
            }
            if (failed) onSessionEndedInternal("重连超时")
        }, "rust-tunnel-reconnect-watchdog").apply { isDaemon = true }.start()
    }

    // ── 剪贴板自动同步（会话 active 且开关开启时轮询本机剪贴板；与基线不同才发） ──

    private fun startClipboardMonitor() {
        synchronized(clipboardLifecycleLock) {
            if (clipboardRunning) return
            clipboardRunning = true
            val generation = ++clipboardGeneration
            Thread({ clipboardLoop(generation) }, "rust-tunnel-clipboard").apply {
                isDaemon = true
                start()
            }
        }
    }

    private fun stopClipboardMonitor() {
        synchronized(clipboardLifecycleLock) {
            clipboardRunning = false
            clipboardGeneration++
        }
        synchronized(clipboardLock) {
            clipboardBaseline = null
            clipboardBaselineReady = false
        }
    }

    private fun clipboardLoop(generation: Int) {
        while (clipboardRunning && generation == clipboardGeneration) {
            try {
                Thread.sleep(CLIPBOARD_POLL_MS)
            } catch (_: InterruptedException) {
                break
            }
            if (!clipboardRunning || generation != clipboardGeneration) break
            val handle = _handle.value
            if (handle == 0L) break
            if (!_state.value.isActiveSession || !Prefs(appContext).clipboardAutoSync) {
                // 未开启自动同步 / 会话未活跃：下次启用时重新以当前剪贴板为基线（不立刻外发旧内容）。
                synchronized(clipboardLock) { clipboardBaselineReady = false }
                continue
            }
            val local = readSystemClipboardText(appContext)
            val now = System.currentTimeMillis()
            var outgoing: String? = null
            synchronized(clipboardLock) {
                if (!clipboardBaselineReady) {
                    clipboardBaseline = local
                    clipboardBaselineReady = true
                } else if (
                    local != null &&
                    local != clipboardBaseline &&
                    isSyncableClipboardText(local)
                ) {
                    // 刚收到远端剪贴板后 1.5 秒内本机可能还在写回：先跳过，避免把旧内容发回去。
                    if (now - clipboardRemoteAt >= CLIPBOARD_POLL_MS) {
                        clipboardBaseline = local
                        outgoing = local
                    }
                }
            }
            val text = outgoing
            if (text != null) Native.sendClipboard(handle, text)
        }
    }

    private fun readSystemClipboardText(context: Context): String? = try {
        val manager = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
        val clip = manager?.primaryClip
        if (clip == null || clip.itemCount == 0) {
            null
        } else {
            clip.getItemAt(0).coerceToText(context)?.toString()
        }
    } catch (_: Throwable) {
        // Android 10+ 无焦点时读取可能被拒；静默跳过本轮。
        null
    }

    private fun isSyncableClipboardText(text: String): Boolean {
        if (text.isEmpty() || text.length > CLIPBOARD_MAX_CHARS) return false
        // 跳过纯控制字符内容（换行 / 制表符以外的控制字符不算有意义的文本）。
        return text.any { ch -> !ch.isISOControl() || ch == '\n' || ch == '\r' || ch == '\t' }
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
