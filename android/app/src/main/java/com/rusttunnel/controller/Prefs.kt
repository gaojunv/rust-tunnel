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
    }
}
