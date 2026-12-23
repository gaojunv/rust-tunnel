package com.rusttunnel.controller

import android.content.Context

/**
 * 配置持久化（SharedPreferences）。
 *
 * 客户端名默认 `android-tablet`，但服务端按名字唯一标识客户端，同名会互相踢，
 * 因此配置页会显式提示用户改成每台平板唯一的名称。
 */
class Prefs(context: Context) {
    private val sp = context.applicationContext
        .getSharedPreferences("rust_tunnel_controller", Context.MODE_PRIVATE)

    var server: String
        get() = sp.getString(KEY_SERVER, "") ?: ""
        set(value) = sp.edit().putString(KEY_SERVER, value).apply()

    var token: String
        get() = sp.getString(KEY_TOKEN, "") ?: ""
        set(value) = sp.edit().putString(KEY_TOKEN, value).apply()

    var clientName: String
        get() = sp.getString(KEY_CLIENT_NAME, DEFAULT_CLIENT_NAME) ?: DEFAULT_CLIENT_NAME
        set(value) = sp.edit().putString(KEY_CLIENT_NAME, value).apply()

    var tls: Boolean
        get() = sp.getBoolean(KEY_TLS, true)
        set(value) = sp.edit().putBoolean(KEY_TLS, value).apply()

    var insecure: Boolean
        get() = sp.getBoolean(KEY_INSECURE, true)
        set(value) = sp.edit().putBoolean(KEY_INSECURE, value).apply()

    /** 启动时自动连接宿主（配置齐全时）。 */
    var autoStart: Boolean
        get() = sp.getBoolean(KEY_AUTO_START, true)
        set(value) = sp.edit().putBoolean(KEY_AUTO_START, value).apply()

    /** 输入模式："touch" / "trackpad" / "lock"。 */
    var inputMode: String
        get() = sp.getString(KEY_INPUT_MODE, DEFAULT_INPUT_MODE) ?: DEFAULT_INPUT_MODE
        set(value) = sp.edit().putString(KEY_INPUT_MODE, value).apply()

    /** 触控板/锁定模式的相对移动灵敏度（0.5..2.5）。 */
    var trackpadSensitivity: Float
        get() = sp.getFloat(KEY_TRACKPAD_SENSITIVITY, 1.0f)
        set(value) = sp.edit().putFloat(KEY_TRACKPAD_SENSITIVITY, value).apply()

    /** 远端声音开关（默认开启；与桌面控制端 `remote_audio_enabled` 默认一致）。 */
    var audioEnabled: Boolean
        get() = sp.getBoolean(KEY_AUDIO_ENABLED, true)
        set(value) = sp.edit().putBoolean(KEY_AUDIO_ENABLED, value).apply()

    /** 远端声音播放音量（0..100，默认 100）。 */
    var audioVolume: Int
        get() = sp.getInt(KEY_AUDIO_VOLUME, 100).coerceIn(0, 100)
        set(value) = sp.edit().putInt(KEY_AUDIO_VOLUME, value.coerceIn(0, 100)).apply()

    /** 远程会话异常断线后自动重连（默认开启；用户主动断开不重连）。 */
    var autoReconnect: Boolean
        get() = sp.getBoolean(KEY_AUTO_RECONNECT, true)
        set(value) = sp.edit().putBoolean(KEY_AUTO_RECONNECT, value).apply()

    /** 剪贴板自动同步（默认关闭：剪贴板可能含敏感内容）。 */
    var clipboardAutoSync: Boolean
        get() = sp.getBoolean(KEY_CLIPBOARD_AUTO_SYNC, false)
        set(value) = sp.edit().putBoolean(KEY_CLIPBOARD_AUTO_SYNC, value).apply()

    /** 文字优先 4:4:4（默认关闭）：开启且本机探测支持时向被控端声明 HEVC 4:4:4 解码能力。 */
    var prefer444: Boolean
        get() = sp.getBoolean(KEY_PREFER_444, false)
        set(value) = sp.edit().putBoolean(KEY_PREFER_444, value).apply()

    /** 优先 H.265/HEVC（默认开启）：关闭后协商只声明 H.264（+ VP9），只对下一次会话生效。 */
    var preferH265: Boolean
        get() = sp.getBoolean(KEY_PREFER_H265, true)
        set(value) = sp.edit().putBoolean(KEY_PREFER_H265, value).apply()

    /** 画质档位（0 均衡 / 1 流畅 / 2 高清 / 3 原生；与引擎 preset 数值一致）。 */
    var quality: Int
        get() = sp.getInt(KEY_QUALITY, 0).coerceIn(0, 3)
        set(value) = sp.edit().putInt(KEY_QUALITY, value.coerceIn(0, 3)).apply()

    /** 帧率上限（15..120，默认 30）。 */
    var frameRate: Int
        get() = sp.getInt(KEY_FRAME_RATE, 30).coerceIn(15, 120)
        set(value) = sp.edit().putInt(KEY_FRAME_RATE, value.coerceIn(15, 120)).apply()

    /** 首次进入会话页的手势提示是否已确认过。 */
    var sessionHintSeen: Boolean
        get() = sp.getBoolean(KEY_SESSION_HINT_SEEN, false)
        set(value) = sp.edit().putBoolean(KEY_SESSION_HINT_SEEN, value).apply()

    /** 工具栏隐藏时悬浮胶囊相对默认位置（底部靠右）的偏移（dp，≤ 0）。 */
    var pillOffsetX: Float
        get() = sp.getFloat(KEY_PILL_OFFSET_X, 0f)
        set(value) = sp.edit().putFloat(KEY_PILL_OFFSET_X, value).apply()

    var pillOffsetY: Float
        get() = sp.getFloat(KEY_PILL_OFFSET_Y, 0f)
        set(value) = sp.edit().putFloat(KEY_PILL_OFFSET_Y, value).apply()

    /** 是否已弹过一次 Android 13+ 通知权限申请（保活前台服务的常驻通知用）。 */
    var notificationPrompted: Boolean
        get() = sp.getBoolean(KEY_NOTIFICATION_PROMPTED, false)
        set(value) = sp.edit().putBoolean(KEY_NOTIFICATION_PROMPTED, value).apply()

    companion object {
        const val DEFAULT_CLIENT_NAME = "android-tablet"
        const val DEFAULT_INPUT_MODE = "touch"
        private const val KEY_SERVER = "server"
        private const val KEY_TOKEN = "token"
        private const val KEY_CLIENT_NAME = "client_name"
        private const val KEY_TLS = "tls"
        private const val KEY_INSECURE = "tls_insecure"
        private const val KEY_AUTO_START = "auto_start"
        private const val KEY_INPUT_MODE = "input_mode"
        private const val KEY_TRACKPAD_SENSITIVITY = "trackpad_sensitivity"
        private const val KEY_AUDIO_ENABLED = "audio_enabled"
        private const val KEY_AUDIO_VOLUME = "audio_volume"
        private const val KEY_AUTO_RECONNECT = "auto_reconnect"
        private const val KEY_CLIPBOARD_AUTO_SYNC = "clipboard_auto_sync"
        private const val KEY_PREFER_444 = "prefer_444"
        private const val KEY_PREFER_H265 = "prefer_h265"
        private const val KEY_QUALITY = "quality"
        private const val KEY_FRAME_RATE = "frame_rate"
        private const val KEY_SESSION_HINT_SEEN = "session_hint_seen"
        private const val KEY_PILL_OFFSET_X = "pill_offset_x"
        private const val KEY_PILL_OFFSET_Y = "pill_offset_y"
        private const val KEY_NOTIFICATION_PROMPTED = "notification_prompted"
    }
}
