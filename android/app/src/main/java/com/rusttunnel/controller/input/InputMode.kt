package com.rusttunnel.controller.input

/**
 * 远程会话的输入模式（契约 §1）。
 *
 * - [Touch]：现有触摸手势（单指点按/拖动、长按右键、双指滚动/缩放）；物理鼠标按绝对位置工作。
 * - [Trackpad]：触摸变成整屏相对触控板（虚拟光标）；物理鼠标仍按绝对位置工作。
 * - [Lock]：物理鼠标用 `requestPointerCapture()` 做相对移动；触摸仍按绝对位置工作。
 *
 * 持久化值见 `Prefs.inputMode`（`"touch"` / `"trackpad"` / `"lock"`）。
 */
enum class InputMode { Touch, Trackpad, Lock }
