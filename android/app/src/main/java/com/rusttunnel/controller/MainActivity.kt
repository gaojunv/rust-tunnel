package com.rusttunnel.controller

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.view.KeyEvent
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import com.rusttunnel.controller.ui.AppRoot
import com.rusttunnel.controller.ui.RustTunnelTheme

/**
 * 唯一的 Activity：Compose 界面 + 硬件键盘转发。
 *
 * 旋转/分屏等配置变更由 Manifest 的 `configChanges` 吃掉，Activity 不重建；
 * 宿主句柄在 [App] 上，因此 Surface 重建不会影响会话。
 */
class MainActivity : ComponentActivity() {
    /** 已转达「按下」的协议键位码（窗口失焦/退后台时回收，避免远端卡键）。 */
    private val forwardedKeys = mutableSetOf<Int>()
    private var lastModifiers = 0

    /** Android 13+ 通知权限：保活前台服务的常驻通知需要它才可见（拒绝也不影响连接）。 */
    private val notificationPermissionLauncher =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) { _ -> }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        setContent {
            RustTunnelTheme {
                AppRoot()
            }
        }
        requestNotificationPermissionOnce()
        handleDebugIntent(intent)
    }

    /** 首次启动时申请一次通知权限（后续由用户在系统设置里管理）。 */
    private fun requestNotificationPermissionOnce() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return
        if (checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED) {
            return
        }
        val prefs = Prefs(this)
        if (prefs.notificationPrompted) return
        prefs.notificationPrompted = true
        try {
            notificationPermissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
        } catch (_: Throwable) {
            // 无法弹窗（极端生命周期状态）：忽略，保活服务仍可运行。
        }
    }

    /**
     * 单例 Activity 的新 intent（`adb shell am start -n ... --es rt_debug_target HOME-PC`）。
     *
     * 压测参数（目标对端 / 帧率 / 画质 / 记录秒数）走 intent extra，省掉在平板上逐个点
     * 工具条按钮——同一组参数要反复跑多轮时，手点既慢又容易点偏。
     */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleDebugIntent(intent)
    }

    /** 解析压测 intent；非压测启动（普通点图标）时什么都不做。 */
    private fun handleDebugIntent(intent: Intent?) {
        intent ?: return
        if (intent.getStringExtra("rt_debug_action") == "stop") {
            HostController.stopDebugRun()
            return
        }
        val target = intent.getStringExtra("rt_debug_target")?.trim().orEmpty()
        if (target.isEmpty()) return
        HostController.setDebugPlan(
            HostController.DebugPlan(
                target = target,
                fps = intent.getIntExtra("rt_debug_fps", 0),
                quality = intent.getIntExtra("rt_debug_quality", -1),
                display = intent.getIntExtra("rt_debug_display", -1),
                record = intent.getBooleanExtra("rt_debug_record", true),
                seconds = intent.getIntExtra("rt_debug_seconds", 0),
                mode = intent.getIntExtra("rt_debug_mode", 0),
            ),
        )
    }

    /**
     * 硬件键盘：会话已建立时把按键映射成协议键位码转发，未映射的键交还系统。
     *
     * 软键盘的输入走 [com.rusttunnel.controller.input.RemoteTextInputView] 的
     * `InputConnection`，不会经过这里，因此不会重复发送。
     */
    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        // 返回键永远留给系统/Compose（BackHandler 负责弹断开确认）。
        if (event.keyCode == KeyEvent.KEYCODE_BACK) {
            return super.dispatchKeyEvent(event)
        }
        val handle = HostController.handle.value
        val active = handle != 0L && HostController.state.value.isFocusedSessionActive &&
            HostController.allowsRemoteInput()
        if (active && Native.loaded) {
            val code = Native.mapKey(event.keyCode)
            if (code >= 0) {
                val modifiers = Native.modifiers(event.metaState)
                lastModifiers = modifiers
                when (event.action) {
                    KeyEvent.ACTION_DOWN -> {
                        // 自动重复照原样再发「按下」：与桌面 InputGate 一致——注入的 keydown
                        // 是否在远端触发重复取决于被控端前台程序，折成单次会丢掉长按重复。
                        forwardedKeys.add(code)
                        Native.sendKey(handle, code, true, modifiers)
                    }

                    KeyEvent.ACTION_UP -> {
                        forwardedKeys.remove(code)
                        Native.sendKey(handle, code, false, modifiers)
                    }

                    // 长按重复已由反复到来的 ACTION_DOWN 承载；ACTION_MULTIPLE 显式忽略，
                    // 避免同一次重复被发送两遍（也不参与 forwardedKeys 的按下/抬起配对）。
                    KeyEvent.ACTION_MULTIPLE -> Unit
                }
                return true
            }
        }
        return super.dispatchKeyEvent(event)
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        if (!hasFocus) releaseForwardedKeys()
        super.onWindowFocusChanged(hasFocus)
    }

    override fun onStart() {
        super.onStart()
        // 冷启动时若保活服务被后台启动限制拦下，回到前台立刻补拉。
        HostController.ensureKeepAlive()
    }

    override fun onPause() {
        releaseForwardedKeys()
        super.onPause()
    }

    /** 回收所有「已转达按下」的键：Android 在失焦时不会补发 ACTION_UP。 */
    private fun releaseForwardedKeys() {
        if (forwardedKeys.isEmpty()) return
        val handle = HostController.handle.value
        if (handle != 0L) {
            for (code in forwardedKeys.toList()) {
                Native.sendKey(handle, code, false, lastModifiers)
            }
        }
        forwardedKeys.clear()
    }
}
