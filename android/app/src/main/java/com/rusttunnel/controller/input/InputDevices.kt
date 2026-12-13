package com.rusttunnel.controller.input

import android.content.Context
import android.hardware.input.InputManager
import android.view.InputDevice

/**
 * 外接输入设备探测（纯 Kotlin，无需权限）。
 *
 * 只用 [InputManager] 遍历系统已注册的设备，不申请任何权限；用于界面提示与
 * 自动选择输入模式（有物理鼠标时提示可用触控板/锁定模式等）。
 */

/** 是否存在可用的鼠标 / 触控板类指针设备（不含触摸屏）。 */
fun hasPointerDevice(context: Context): Boolean {
    val manager = context.getSystemService(Context.INPUT_SERVICE) as? InputManager
        ?: return false
    return manager.inputDeviceIds.any { id ->
        val device = manager.getInputDevice(id) ?: return@any false
        val pointerSources = InputDevice.SOURCE_MOUSE or InputDevice.SOURCE_TOUCHPAD
        device.isEnabled && (device.sources and pointerSources) != 0
    }
}

/** 是否存在可用的物理键盘（排除 `SOURCE_VIRTUAL` 的软键盘 / 虚拟输入设备）。 */
fun hasPhysicalKeyboard(context: Context): Boolean {
    val manager = context.getSystemService(Context.INPUT_SERVICE) as? InputManager
        ?: return false
    return manager.inputDeviceIds.any { id ->
        val device = manager.getInputDevice(id) ?: return@any false
        val isKeyboard = (device.sources and InputDevice.SOURCE_KEYBOARD) != 0
        device.isEnabled && isKeyboard && !device.isVirtual
    }
}
