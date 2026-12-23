package com.rusttunnel.controller

import android.view.Surface

/**
 * JNI 方法声明。
 *
 * 类名、包名、方法名与签名必须与 `android/JNI_CONTRACT.md` 逐字一致——Rust 侧
 * （`crates/android-jni`）按这些名字导出符号。任何改动都要同步契约与 Rust。
 */
@Suppress("TooManyFunctions")
object NativeBridge {
    @JvmStatic
    external fun nativeStart(
        server: String,
        token: String,
        clientName: String,
        downloadDir: String,
        tls: Boolean,
        tlsInsecure: Boolean,
    ): Long

    @JvmStatic
    external fun nativeStop(handle: Long)

    @JvmStatic
    external fun nativeSetSurface(handle: Long, surface: Surface?)

    /**
     * 切换硬解输出通路（进程级开关，`handle` 仅用于签名对齐）：`true` = Surface
     * 零拷贝（默认），`false` = ByteBuffer（回退/对照）。下一次 `decode()` 起生效。
     */
    @JvmStatic
    external fun nativeSetSurfaceDecode(handle: Long, enabled: Boolean)

    @JvmStatic
    external fun nativeConnect(handle: Long, targetClient: String, mode: Int)

    @JvmStatic
    external fun nativeCancelSession(handle: Long)

    /** 切换渲染焦点会话（多开：画面与工具条跟随该会话；会话不存在时静默忽略）。 */
    @JvmStatic
    external fun nativeFocusSession(handle: Long, sessionId: String)

    /** 只断开指定会话（不影响其它会话；会话不存在时幂等忽略）。 */
    @JvmStatic
    external fun nativeAbortSession(handle: Long, sessionId: String)

    /** 列出被控端共享目录（`path == ""` 视为虚拟根）；结果经 `onState` 的状态 JSON 推回。 */
    @JvmStatic
    external fun nativeListDir(handle: Long, path: String)

    /** 下载被控端文件到宿主下载目录；参数错误经 `onError` 上报。 */
    @JvmStatic
    external fun nativeDownloadFile(handle: Long, path: String)

    /** 上传本机文件到被控端（`remotePath` 为含文件名的远端虚拟路径）。 */
    @JvmStatic
    external fun nativeUploadFile(handle: Long, localPath: String, remotePath: String)

    /** 取消一次在途传输（`id` 来自状态 JSON 的 `transfers[].id`）。 */
    @JvmStatic
    external fun nativeCancelTransfer(handle: Long, id: Long)

    @JvmStatic
    external fun nativeSendMouseMove(handle: Long, x: Float, y: Float, display: Int)

    @JvmStatic
    external fun nativeSendMouseButton(handle: Long, button: Int, pressed: Boolean, display: Int)

    @JvmStatic
    external fun nativeSendWheel(handle: Long, dx: Float, dy: Float)

    @JvmStatic
    external fun nativeSendKey(handle: Long, code: Int, pressed: Boolean, modifiers: Int)

    @JvmStatic
    external fun nativeMapKey(androidKeyCode: Int): Int

    @JvmStatic
    external fun nativeModifiers(androidMetaState: Int): Int

    @JvmStatic
    external fun nativeSendText(handle: Long, text: String)

    @JvmStatic
    external fun nativeSetQuality(handle: Long, preset: Int)

    @JvmStatic
    external fun nativeSetFrameRate(handle: Long, fps: Int)

    @JvmStatic
    external fun nativeSelectDisplay(handle: Long, display: Int)

    @JvmStatic
    external fun nativeSendClipboard(handle: Long, text: String)

    @JvmStatic
    external fun nativeRequestClipboard(handle: Long)

    @JvmStatic
    external fun nativeLockScreen(handle: Long)

    @JvmStatic
    external fun nativeSnapshot(handle: Long): String

    /** 请求被控端启停声音转发（控制端本地播放开关；`false` 同时是静音）。 */
    @JvmStatic
    external fun nativeSetAudioEnabled(handle: Long, enabled: Boolean)

    /** 按会话 id 启停声音转发（多开时把非焦点会话逐一静音；不依赖引擎当前焦点）。 */
    @JvmStatic
    external fun nativeSetAudioEnabledFor(handle: Long, sessionId: String, enabled: Boolean)

    /**
     * 设置控制端是否优先请求 H.265/HEVC（只影响下一次会话的 CodecOffer）。
     * 关闭后 offer 只声明 H.264 + VP9，被控端回退选 H.264。
     */
    @JvmStatic
    external fun nativeSetPreferH265(handle: Long, enabled: Boolean)

    /**
     * 设置是否向被控端声明 HEVC 4:4:4 解码能力（只影响下一次会话的 CodecOffer）。
     * 关闭时即使设备支持也不声明，协商回退 VP9 4:4:4 或 H.265 4:2:0。
     */
    @JvmStatic
    external fun nativeSetPrefer444(handle: Long, enabled: Boolean)

    /** 本机 MediaCodec 是否真的能解 HEVC 4:4:4（真实解码探测，结果进程内缓存）。 */
    @JvmStatic
    external fun nativeH265444Supported(): Boolean
}

/**
 * 原生库的安全门面：库缺失或符号解析失败时不崩溃，返回中性值并记录原因。
 *
 * `System.loadLibrary("android_jni")` 在 [App.onCreate] 里调用一次（契约 §1）；
 * 失败时界面会显示原因，配置页的「启动」按钮保持禁用。
 */
@Suppress("TooManyFunctions")
object Native {
    @Volatile
    var loaded: Boolean = false
        private set

    @Volatile
    var loadError: String? = null
        private set

    /** 最近一次调用原生方法抛出的异常（用于界面上给出可读错误）。 */
    @Volatile
    var lastError: String? = null
        private set

    fun load() {
        if (loaded) return
        try {
            System.loadLibrary("android_jni")
            loaded = true
            loadError = null
        } catch (t: Throwable) {
            loadError = t.message ?: t.javaClass.simpleName
        }
    }

    private inline fun <T> guard(default: T, block: () -> T): T {
        if (!loaded) return default
        return try {
            block()
        } catch (t: Throwable) {
            lastError = t.message ?: t.javaClass.simpleName
            default
        }
    }

    fun start(
        server: String,
        token: String,
        clientName: String,
        downloadDir: String,
        tls: Boolean,
        tlsInsecure: Boolean,
    ): Long {
        lastError = null
        return guard(0L) {
            NativeBridge.nativeStart(server, token, clientName, downloadDir, tls, tlsInsecure)
        }
    }

    fun stop(handle: Long) = guard(Unit) { NativeBridge.nativeStop(handle) }

    fun setSurface(handle: Long, surface: Surface?) =
        guard(Unit) { NativeBridge.nativeSetSurface(handle, surface) }

    fun setSurfaceDecode(handle: Long, enabled: Boolean) =
        guard(Unit) { NativeBridge.nativeSetSurfaceDecode(handle, enabled) }

    fun connect(handle: Long, target: String, mode: Int) =
        guard(Unit) { NativeBridge.nativeConnect(handle, target, mode) }

    fun cancelSession(handle: Long) = guard(Unit) { NativeBridge.nativeCancelSession(handle) }

    fun focusSession(handle: Long, sessionId: String) =
        guard(Unit) { NativeBridge.nativeFocusSession(handle, sessionId) }

    fun abortSession(handle: Long, sessionId: String) =
        guard(Unit) { NativeBridge.nativeAbortSession(handle, sessionId) }

    fun listDir(handle: Long, path: String) =
        guard(Unit) { NativeBridge.nativeListDir(handle, path) }

    fun downloadFile(handle: Long, path: String) =
        guard(Unit) { NativeBridge.nativeDownloadFile(handle, path) }

    fun uploadFile(handle: Long, localPath: String, remotePath: String) =
        guard(Unit) { NativeBridge.nativeUploadFile(handle, localPath, remotePath) }

    fun cancelTransfer(handle: Long, id: Long) =
        guard(Unit) { NativeBridge.nativeCancelTransfer(handle, id) }

    fun mouseMove(handle: Long, x: Float, y: Float, display: Int) =
        guard(Unit) { NativeBridge.nativeSendMouseMove(handle, x, y, display) }

    fun mouseButton(handle: Long, button: Int, pressed: Boolean, display: Int) =
        guard(Unit) { NativeBridge.nativeSendMouseButton(handle, button, pressed, display) }

    fun wheel(handle: Long, dx: Float, dy: Float) =
        guard(Unit) { NativeBridge.nativeSendWheel(handle, dx, dy) }

    fun sendKey(handle: Long, code: Int, pressed: Boolean, modifiers: Int) =
        guard(Unit) { NativeBridge.nativeSendKey(handle, code, pressed, modifiers) }

    /** 纯函数，不需要 handle；不支持的键返回 `-1`。 */
    fun mapKey(androidKeyCode: Int): Int = guard(-1) { NativeBridge.nativeMapKey(androidKeyCode) }

    /** 纯函数：Android `metaState` → 协议 modifiers 位图。 */
    fun modifiers(androidMetaState: Int): Int =
        guard(0) { NativeBridge.nativeModifiers(androidMetaState) }

    fun sendText(handle: Long, text: String) = guard(Unit) { NativeBridge.nativeSendText(handle, text) }

    fun setQuality(handle: Long, preset: Int) = guard(Unit) { NativeBridge.nativeSetQuality(handle, preset) }

    fun setFrameRate(handle: Long, fps: Int) = guard(Unit) { NativeBridge.nativeSetFrameRate(handle, fps) }

    fun selectDisplay(handle: Long, display: Int) =
        guard(Unit) { NativeBridge.nativeSelectDisplay(handle, display) }

    fun sendClipboard(handle: Long, text: String) =
        guard(Unit) { NativeBridge.nativeSendClipboard(handle, text) }

    fun requestClipboard(handle: Long) = guard(Unit) { NativeBridge.nativeRequestClipboard(handle) }

    fun lockScreen(handle: Long) = guard(Unit) { NativeBridge.nativeLockScreen(handle) }

    fun snapshot(handle: Long): String = guard("") { NativeBridge.nativeSnapshot(handle) }

    fun setAudioEnabled(handle: Long, enabled: Boolean) =
        guard(Unit) { NativeBridge.nativeSetAudioEnabled(handle, enabled) }

    /** 按会话 id 启停声音转发（不依赖引擎当前焦点；多开时把非焦点会话静音）。 */
    fun setAudioEnabledFor(handle: Long, sessionId: String, enabled: Boolean) =
        guard(Unit) { NativeBridge.nativeSetAudioEnabledFor(handle, sessionId, enabled) }

    fun setPreferH265(handle: Long, enabled: Boolean) =
        guard(Unit) { NativeBridge.nativeSetPreferH265(handle, enabled) }

    fun setPrefer444(handle: Long, enabled: Boolean) =
        guard(Unit) { NativeBridge.nativeSetPrefer444(handle, enabled) }

    /** 本机 HEVC 4:4:4 硬解能力（真实解码探测，结果进程内缓存；首次调用请在 IO 线程）。 */
    fun h265444Supported(): Boolean = guard(false) { NativeBridge.nativeH265444Supported() }
}
