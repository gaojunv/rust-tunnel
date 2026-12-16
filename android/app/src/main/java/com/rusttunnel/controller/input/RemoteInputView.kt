package com.rusttunnel.controller.input

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.PointF
import android.os.Build
import android.view.InputDevice
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.min

/**
 * 覆盖在渲染 Surface 之上的透明输入层，把触摸 / 物理鼠标翻译成远端的鼠标事件。
 *
 * 协议侧只有**绝对** `MouseMove`、`MouseButton`、`Wheel`、`Key`（见 `crates/remote/src/screen.rs`
 * 的 `InputEvent`），因此触控板与指针锁定都只能在本机维护一个虚拟光标、把相对位移累加后
 * 发绝对坐标。
 *
 * 坐标换算分两步：
 * 1. 本视图的本地缩放/平移（`scale`/`tx`/`ty`，只作用于 [bindSurface] 绑定的渲染视图）；
 * 2. Rust 渲染按 contain 适配把远端画面居中缩放（[contentRect]）。
 *
 * **渲染几何与输入坐标系是两套尺寸**（绝不能混用）：
 * - [setRemoteSize] 收的是 `onFrameInfo` 的**编码帧尺寸**（如 1920×1080），只用来算
 *   contain 矩形，与 Rust 渲染器的适配规则一致；
 * - [setInputSize] 收的是所选显示器的**物理像素尺寸**（`onDisplays` 的 width/height，如
 *   3840×2160），最终发给 Rust 的坐标落在这个坐标系里——被控端注入端（`enigo` /
 *   `SendInput`）用的是显示器全局坐标，按编码帧尺寸发会让落点整体偏移（「流畅」档/高 DPI/
 *   `native_resolution` 关闭时的缩放因子同阶）。尺寸未知时回退到帧尺寸。
 *
 * [toRemote] 会把坐标钳制到画面内，[toRemoteInside] 则在指针落在黑边（contain 矩形外）时
 * 返回 `null`（悬停/滚轮/鼠标点击不产生事件）。
 *
 * 手势契约（Touch 模式，与重构前逐行为一致）：
 * - 单指轻点 → 左键点按；单指拖动 → 左键拖动；长按 → 右键点按；
 * - 双指上下滑 → 滚轮（1.0 = 一格）；双指轻点 → 右键点按；
 * - 双指捏合 → **本机**缩放/平移（只变换 Surface，不发事件）。
 *
 * Trackpad 模式（整屏当触控板，虚拟光标）：
 * - 单指拖动 → 相对移动；单指点按 → 左键；长按 → 右键；
 * - 双指拖动 → 滚轮（横向 + 纵向）；双指轻点（<400ms）→ 右键；双指捏合**不**缩放；
 * - 三指点按（<300ms）→ 中键。触控板模式不修改 Surface 的变换。
 *
 * Lock 模式：物理鼠标被 `requestPointerCapture()` 捕获，用 `AXIS_RELATIVE_X/Y`（缺省回退
 * `event.x/y`）做相对移动；触摸仍走上面的绝对手势。失焦/切页/会话结束必须释放捕获并回收按键。
 *
 * 物理鼠标 / 触控板按键与滚动（所有模式）：
 * - 按键按 `event.buttonState`（并参考 `actionButton`）**逐个同步**到远端：AOSP TouchpadInputMapper
 *   对任意键都会先发 `ACTION_DOWN`（`actionButton=0`，键在 `buttonState` 里）再发
 *   `ACTION_BUTTON_PRESS`，不能把 `ACTION_DOWN` 一律当左键——否则右键变成左键 + 右键。
 * - 触控板双指滑动由 AOSP GestureConverter 转成单指假手势（source=MOUSE、classification=
 *   `TWO_FINGER_SWIPE`、值在 `AXIS_GESTURE_SCROLL_X/Y_DISTANCE`，单位显示像素、增量式），
 *   这里转成滚轮（一格 = `wheelStep` 像素），不再落入单指拖动/点击路径。
 */
@SuppressLint("ClickableViewAccessibility")
class RemoteInputView(context: Context) : View(context) {
    /** 手势回调（都由 `SessionScreen` 直接转发给 [com.rusttunnel.controller.HostController]）。 */
    interface Listener {
        /** 远端像素绝对坐标。 */
        fun onRemoteMove(x: Float, y: Float)

        /** 0=左 1=右 2=中。 */
        fun onRemoteButton(button: Int, pressed: Boolean)

        /** 一格 = 1.0；`dy > 0` 向上、`dx > 0` 向右（与 Windows `WHEEL_DELTA` 同号）。 */
        fun onRemoteWheel(dx: Float, dy: Float)
    }

    var listener: Listener? = null

    /** 远端**编码帧**尺寸（渲染 contain 几何用，来自 `onFrameInfo`）。 */
    var remoteWidth: Int = 0
        private set
    var remoteHeight: Int = 0
        private set

    /** 远端**输入坐标系**尺寸（所选显示器物理像素，来自 `onDisplays`）；0 = 未知，回退帧尺寸。 */
    var inputWidth: Int = 0
        private set
    var inputHeight: Int = 0
        private set

    /** 本地缩放变化回调（只用于界面角标，不影响远端）。 */
    var onZoomChanged: ((Float) -> Unit)? = null

    /** 内部状态回写 UI（目前只在指针捕获意外丢失、回退 Touch 时触发）。 */
    var onModeChanged: ((InputMode) -> Unit)? = null

    /** 本地缩放倍率（只读，SessionScreen 用于角标/按钮状态）。 */
    val zoomScale: Float
        get() = scale

    /** 触控板/锁定的相对移动灵敏度，0.5..2.5，默认 1.0。 */
    var sensitivity: Float = 1f
        set(value) {
            if (value.isNaN()) return
            field = value.coerceIn(MIN_SENSITIVITY, MAX_SENSITIVITY)
        }

    /**
     * 输入模式。setter 立即生效：
     * - 进入 [InputMode.Lock] 时申请焦点与指针捕获（失败自动回退 [InputMode.Touch] 并回调）；
     * - 离开 Lock 时释放捕获；
     * - 任何切换都会回收未抬起的按键与进行中的手势，避免远端卡键。
     */
    var inputMode: InputMode = InputMode.Touch
        set(value) {
            if (field == value) return
            val previous = field
            field = value
            resetTouchGesture()
            resetTrackpadGesture()
            resetGestureScroll()
            mouseWheelAccumX = 0f
            mouseWheelAccumY = 0f
            if (previous == InputMode.Lock) leaveLockInternal()
            releaseAllButtons()
            if (value == InputMode.Lock) enterLockInternal()
            invalidate()
        }

    private var surfaceView: View? = null

    private var scale = 1f
    private var tx = 0f
    private var ty = 0f

    private val touchSlop = ViewConfiguration.get(context).scaledTouchSlop.toFloat()
    private val longPressTimeout = ViewConfiguration.getLongPressTimeout().toLong()
    private val wheelStep = 56f * resources.displayMetrics.density

    /** 远端已按下的键（含物理鼠标与触摸手势），任何失焦/切模式都要成对抬起。 */
    private val pressedButtons = mutableSetOf<Int>()

    // ── 虚拟光标（Trackpad / Lock 共用）───────────────────────────────────────
    private var virtualX = 0f
    private var virtualY = 0f
    private var virtualValid = false

    // ── 物理鼠标滚轮累积（一格 = 1.0）─────────────────────────────────────────
    private var mouseWheelAccumX = 0f
    private var mouseWheelAccumY = 0f

    // ── Touch 模式手势状态 ───────────────────────────────────────────────────
    private enum class TouchMode { Idle, OneFinger, TwoFinger, Transform, Wheel, Ignore }

    private var touchMode = TouchMode.Idle
    private var downTime = 0L
    private var downX = 0f
    private var downY = 0f
    private var moved = false
    private var leftDown = false
    private var longPressFired = false
    private var suppressTap = false

    private var twoStartTime = 0L
    private var twoStartDist = 1f
    private val twoStartCentroid = PointF()
    private var lastCentroidY = 0f
    private var wheelAccum = 0f

    private var transformStartScale = 1f
    private val anchorSurface = PointF()

    private val longPressRunnable = Runnable {
        if (inputMode != InputMode.Trackpad &&
            touchMode == TouchMode.OneFinger &&
            !moved
        ) {
            longPressFired = true
            sendRightClick(lastTouchX, lastTouchY)
        }
    }

    private var lastTouchX = 0f
    private var lastTouchY = 0f

    /** 物理鼠标/触控板按键路径当前按住的远端键（保证 UP/CANCEL 时成对抬起）。 */
    private val mouseTrackedButtons = mutableSetOf<Int>()

    // ── 物理触控板双指滚动手势（AOSP GestureConverter::handleScroll）──────────
    /** 累积的滚轮格数（一格 = 1.0）；轴增量单位是显示像素，按 `wheelStep` 折算。 */
    private var gestureScrollAccumX = 0f
    private var gestureScrollAccumY = 0f

    // ── Trackpad 模式手势状态 ────────────────────────────────────────────────
    private enum class TrackpadMode { Idle, One, Two, Three, Ignore }

    private var tpMode = TrackpadMode.Idle
    private var tpDownTime = 0L
    private var tpDownX = 0f
    private var tpDownY = 0f
    private var tpLastX = 0f
    private var tpLastY = 0f
    private var tpMoved = false
    private var tpLongPressFired = false
    private var tpSuppressTap = false
    private val tpStartCentroid = PointF()
    private var tpLastCentroidX = 0f
    private var tpLastCentroidY = 0f
    private var tpTwoStartTime = 0L
    private var tpTwoStartDist = 1f
    private var tpTwoMoved = false
    private var tpThreeStartTime = 0L
    private var tpThreeMoved = false
    private var tpWheelAccumX = 0f
    private var tpWheelAccumY = 0f

    private val trackpadLongPressRunnable = Runnable {
        if (inputMode == InputMode.Trackpad &&
            tpMode == TrackpadMode.One &&
            !tpMoved
        ) {
            tpLongPressFired = true
            sendRightClickVirtual()
        }
    }

    // ── 指针捕获（Lock 模式）─────────────────────────────────────────────────
    /**
     * `true` 表示本次捕获释放是**主动**的（切模式/失焦/销毁），此时系统回调
     * [onPointerCaptureChange]`(false)` 不应该再回退一次，否则会重复回调 UI。
     */
    private var captureReleaseExpected = true

    /**
     * `View.requestPointerCapture()` 没有返回值，捕获失败不会同步告知；申请后延迟复查
     * 一次，若窗口仍有焦点却始终没拿到捕获，就回退 Touch，避免界面停在「锁定」但
     * 鼠标事件被吞掉的状态。
     */
    private val captureCheckRunnable = Runnable {
        if (inputMode == InputMode.Lock &&
            isAttachedToWindow &&
            hasWindowFocus() &&
            !hasPointerCapture()
        ) {
            fallbackToTouch()
        }
    }

    init {
        isClickable = true
        isFocusable = false
        setBackgroundColor(0x00000000)
    }

    /** 绑定被本地缩放的渲染视图（通常就是 `SurfaceView`）。 */
    fun bindSurface(view: View) {
        surfaceView = view
        view.pivotX = 0f
        view.pivotY = 0f
        applyTransform()
    }

    /** 远端**编码帧**尺寸变化时调用（`onFrameInfo`），只影响 contain 几何。 */
    fun setRemoteSize(width: Int, height: Int) {
        if (remoteWidth == width && remoteHeight == height) return
        remoteWidth = width.coerceAtLeast(0)
        remoteHeight = height.coerceAtLeast(0)
        clampVirtualCursor()
        clampPan()
        applyTransform()
    }

    /**
     * 远端**输入坐标系**尺寸变化时调用（`onDisplays` 里所选显示器的物理像素）。
     *
     * 与 [setRemoteSize] 分开：屏幕是 4K/2K 而编码帧被压到 1920 宽时，两者差一个缩放因子，
     * 用帧尺寸发绝对坐标会让鼠标落点整体偏移。`0` 表示未知（回退帧尺寸）。
     */
    fun setInputSize(width: Int, height: Int) {
        val w = width.coerceAtLeast(0)
        val h = height.coerceAtLeast(0)
        if (inputWidth == w && inputHeight == h) return
        inputWidth = w
        inputHeight = h
        clampVirtualCursor()
    }

    /** 输入坐标系宽度：优先所选显示器的物理像素，未知时回退编码帧宽度。 */
    private fun targetWidth(): Int = if (inputWidth > 0 && inputHeight > 0) inputWidth else remoteWidth

    /** 输入坐标系高度：优先所选显示器的物理像素，未知时回退编码帧高度。 */
    private fun targetHeight(): Int =
        if (inputWidth > 0 && inputHeight > 0) inputHeight else remoteHeight

    fun resetZoom() {
        scale = 1f
        tx = 0f
        ty = 0f
        applyTransform()
        onZoomChanged?.invoke(scale)
    }

    /**
     * 会话结束/页面销毁时调用：释放指针捕获、回收所有按下的键、回到 [InputMode.Touch]。
     *
     * 这里**不**回调 [onModeChanged]——调用方（会话页）自己会重置持久化状态。
     */
    fun exitPointerCapture() {
        resetTouchGesture()
        resetTrackpadGesture()
        resetGestureScroll()
        releaseAllButtons()
        if (inputMode == InputMode.Lock) {
            captureReleaseExpected = true
            if (hasPointerCapture()) releasePointerCapture()
            isFocusable = false
            isFocusableInTouchMode = false
            clearFocus()
            inputMode = InputMode.Touch
        } else if (hasPointerCapture()) {
            captureReleaseExpected = true
            releasePointerCapture()
        }
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        if (inputMode == InputMode.Lock && !hasPointerCapture()) {
            enterLockInternal()
        }
    }

    override fun onDetachedFromWindow() {
        removeCallbacks(longPressRunnable)
        removeCallbacks(trackpadLongPressRunnable)
        resetTouchGesture()
        resetTrackpadGesture()
        resetGestureScroll()
        releaseAllButtons()
        captureReleaseExpected = true
        if (hasPointerCapture()) releasePointerCapture()
        super.onDetachedFromWindow()
    }

    override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
        super.onWindowFocusChanged(hasWindowFocus)
        if (!hasWindowFocus) {
            resetTouchGesture()
            resetTrackpadGesture()
            resetGestureScroll()
            releaseAllButtons()
            if (inputMode == InputMode.Lock) {
                // 契约：失焦只释放捕获、回收按键，**不改模式**；回前台时再申请。
                captureReleaseExpected = true
                if (hasPointerCapture()) releasePointerCapture()
            }
        } else if (inputMode == InputMode.Lock && !hasPointerCapture()) {
            // 回到前台时重新申请一次捕获；失败回退。
            enterLockInternal()
        }
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        clampPan()
        applyTransform()
    }

    // ── 指针捕获 ────────────────────────────────────────────────────────────

    private fun enterLockInternal() {
        captureReleaseExpected = false
        isFocusable = true
        isFocusableInTouchMode = true
        requestFocus()
        // 未附着：onAttachedToWindow 再补；已附着但窗口没焦点：onWindowFocusChanged(true) 再补。
        // 这两种都不算「捕获失败」，不能回退——否则页面刚创建时切到 Lock 会被误判。
        if (!isAttachedToWindow || !hasWindowFocus()) return
        requestPointerCapture()
        removeCallbacks(captureCheckRunnable)
        postDelayed(captureCheckRunnable, POINTER_CAPTURE_CHECK_MS)
    }

    private fun leaveLockInternal() {
        captureReleaseExpected = true
        removeCallbacks(captureCheckRunnable)
        if (hasPointerCapture()) releasePointerCapture()
        isFocusable = false
        isFocusableInTouchMode = false
        clearFocus()
    }

    /** 捕获失败/意外丢失：回到 Touch 并通知 UI（UI 才好把分段按钮切回去）。 */
    private fun fallbackToTouch() {
        if (inputMode != InputMode.Lock) return
        captureReleaseExpected = true
        removeCallbacks(captureCheckRunnable)
        if (hasPointerCapture()) releasePointerCapture()
        isFocusable = false
        isFocusableInTouchMode = false
        clearFocus()
        releaseAllButtons()
        inputMode = InputMode.Touch // setter：previous=Lock → leaveLockInternal（不会重复回调）
        onModeChanged?.invoke(InputMode.Touch)
    }

    override fun onPointerCaptureChange(hasCapture: Boolean) {
        super.onPointerCaptureChange(hasCapture)
        if (hasCapture) {
            captureReleaseExpected = false
            removeCallbacks(captureCheckRunnable)
            return
        }
        // 窗口已失焦时捕获被收回属于可预期（见 onWindowFocusChanged），回前台会自动重申请。
        // 只有在窗口仍有焦点、又不是我们主动释放时，才当成意外丢失回退 Touch。
        if (inputMode == InputMode.Lock && !captureReleaseExpected && hasWindowFocus()) {
            fallbackToTouch()
        }
    }

    override fun onCapturedPointerEvent(event: MotionEvent): Boolean {
        if (inputMode != InputMode.Lock) return false
        when (event.actionMasked) {
            MotionEvent.ACTION_MOVE -> {
                // 指针捕获下优先用相对轴；两者都为 0 时退回 event.x/y（也是相对位移）。
                val relativeX = event.getAxisValue(MotionEvent.AXIS_RELATIVE_X)
                val relativeY = event.getAxisValue(MotionEvent.AXIS_RELATIVE_Y)
                if (relativeX != 0f || relativeY != 0f) {
                    moveVirtualBy(relativeX, relativeY)
                } else if (event.x != 0f || event.y != 0f) {
                    moveVirtualBy(event.x, event.y)
                }
            }

            MotionEvent.ACTION_BUTTON_PRESS -> handleLockedButton(event, pressed = true)
            MotionEvent.ACTION_BUTTON_RELEASE -> handleLockedButton(event, pressed = false)
            // 捕获态下 event.x/y 是相对量，滚轮不能再做「黑边内」判定。
            MotionEvent.ACTION_SCROLL -> handleMouseWheel(event, requireInside = false)
            // 捕获被系统打断：释放捕获、回收按键，并回退 Touch（让 UI 与实际状态一致）。
            MotionEvent.ACTION_CANCEL -> fallbackToTouch()
        }
        return true
    }

    // ── 物理鼠标（所有模式生效，Lock 除外）──────────────────────────────────

    override fun onHoverEvent(event: MotionEvent): Boolean {
        if (inputMode == InputMode.Lock) return super.onHoverEvent(event)
        return when (event.actionMasked) {
            MotionEvent.ACTION_HOVER_ENTER, MotionEvent.ACTION_HOVER_MOVE -> {
                // 悬停：只有落在 contain 矩形内才发；黑边不发。
                sendAbsoluteInside(event.x, event.y)
                true
            }

            MotionEvent.ACTION_HOVER_EXIT -> {
                // 契约：离开只做状态清理，不发任何事件。
                super.onHoverEvent(event)
                true
            }

            else -> super.onHoverEvent(event)
        }
    }

    override fun onGenericMotionEvent(event: MotionEvent): Boolean {
        if (inputMode == InputMode.Lock) return super.onGenericMotionEvent(event)
        if (!isPointerMotionSource(event)) return super.onGenericMotionEvent(event)
        when (event.actionMasked) {
            MotionEvent.ACTION_SCROLL -> {
                // 触控板滚动没有可靠的指针坐标（可能为 0,0），不做黑边判定。
                handleMouseWheel(event, requireInside = !isTouchpadSource(event))
                return true
            }

            MotionEvent.ACTION_BUTTON_PRESS -> {
                handleAbsoluteButton(event, pressed = true)
                return true
            }

            MotionEvent.ACTION_BUTTON_RELEASE -> {
                handleAbsoluteButton(event, pressed = false)
                return true
            }

            MotionEvent.ACTION_MOVE -> {
                // 按住拖动 / 部分设备的悬停移动会走这里。
                val inside = sendAbsoluteInside(event.x, event.y)
                if (isMouseEvent(event)) syncMouseButtons(event, canPress = inside)
                return true
            }
        }
        return super.onGenericMotionEvent(event)
    }

    /**
     * 物理鼠标 / 触控板经 `onTouchEvent` 送达的按键与指针移动。
     * Lock 模式下不走这里——那时由 [onCapturedPointerEvent] 接管相对移动。
     *
     * 按键以 `buttonState` 为准同步（不能用 ACTION_DOWN 猜左键：AOSP 触控板对右键同样先发
     * `ACTION_DOWN`，只是把 SECONDARY 放在 `buttonState` 里，紧接着才发 `ACTION_BUTTON_PRESS`）。
     */
    private fun handleMouseTouch(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_MOVE -> {
                val inside = sendAbsoluteInside(event.x, event.y)
                syncMouseButtons(event, canPress = inside)
            }

            MotionEvent.ACTION_UP -> {
                sendAbsoluteInside(event.x, event.y)
                releaseMouseTrackedButtons()
            }

            MotionEvent.ACTION_CANCEL -> releaseMouseTrackedButtons()
            MotionEvent.ACTION_BUTTON_PRESS -> handleAbsoluteButton(event, pressed = true)
            MotionEvent.ACTION_BUTTON_RELEASE -> handleAbsoluteButton(event, pressed = false)
        }
        return true
    }

    /** `buttonState` 位图 → 远端键集合（只认左/右/中；侧键忽略）。 */
    private fun mouseButtonsForState(state: Int): MutableSet<Int> = mutableSetOf<Int>().apply {
        if (state and MotionEvent.BUTTON_PRIMARY != 0) add(BUTTON_LEFT)
        if (state and MotionEvent.BUTTON_SECONDARY != 0) add(BUTTON_RIGHT)
        if (state and MotionEvent.BUTTON_TERTIARY != 0) add(BUTTON_MIDDLE)
    }

    /**
     * 把本次鼠标事件的按键状态同步到远端：
     * - 已不按下的键先成对抬起；
     * - 新按下的键在 `canPress`（指针落在画面内）时按下。
     */
    private fun syncMouseButtons(event: MotionEvent, canPress: Boolean) {
        val desired = mouseButtonsForState(event.buttonState)
        val actionButton = remoteButtonFor(event.actionButton)
        if (actionButton != null) {
            when (event.actionMasked) {
                MotionEvent.ACTION_BUTTON_PRESS -> desired.add(actionButton)
                MotionEvent.ACTION_BUTTON_RELEASE -> desired.remove(actionButton)
            }
        }
        for (button in mouseTrackedButtons.toList()) {
            if (button !in desired) {
                mouseTrackedButtons.remove(button)
                releaseButton(button)
            }
        }
        if (!canPress) return
        for (button in desired) {
            if (mouseTrackedButtons.add(button)) pressButton(button)
        }
    }

    /** 抬起所有由鼠标/触控板路径按下的远端键（UP / CANCEL / 失焦）。 */
    private fun releaseMouseTrackedButtons() {
        if (mouseTrackedButtons.isEmpty()) return
        val snapshot = mouseTrackedButtons.toList()
        mouseTrackedButtons.clear()
        for (button in snapshot) releaseButton(button)
    }

    /** 绝对坐标鼠标按键：按下要求指针在 content 矩形内；抬起总是放行（防卡键）。 */
    private fun handleAbsoluteButton(event: MotionEvent, pressed: Boolean) {
        val button = remoteButtonFor(event.actionButton)
            ?: mouseButtonsForState(event.buttonState).singleOrNull()
            ?: return
        if (pressed) {
            if (!sendAbsoluteInside(event.x, event.y)) return
            if (mouseTrackedButtons.add(button)) pressButton(button)
        } else {
            mouseTrackedButtons.remove(button)
            releaseButton(button)
        }
    }

    /** 指针捕获态鼠标按键：不依赖屏幕坐标，按下前先把虚拟光标同步给远端。 */
    private fun handleLockedButton(event: MotionEvent, pressed: Boolean) {
        val button = remoteButtonFor(event.actionButton)
            ?: (if (pressed) mouseButtonsForState(event.buttonState).singleOrNull() else null)
            ?: return
        if (pressed) {
            sendVirtualMove()
            pressButton(button)
        } else {
            releaseButton(button)
        }
    }

    // ── 物理触控板双指滚动（AOSP TouchpadInputMapper / GestureConverter）───────

    /**
     * AOSP 把触控板双指滑动转成**单指假手势**：source=MOUSE、`classification =
     * TWO_FINGER_SWIPE`，序列是 ACTION_DOWN → ACTION_MOVE* → ACTION_UP；滚动量在
     * `AXIS_GESTURE_SCROLL_X/Y_DISTANCE`（显示像素，增量式，正 = 向下/向右滚，已按系统
     * "自然滚动"设置取好方向）。必须抢在鼠标/触摸路径之前消费，否则会被当成左键拖拽或点击。
     */
    private fun isTouchpadScrollGesture(event: MotionEvent): Boolean {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q &&
            event.classification == MotionEvent.CLASSIFICATION_TWO_FINGER_SWIPE
        ) {
            return true
        }
        return event.actionMasked == MotionEvent.ACTION_MOVE &&
            (event.getAxisValue(MotionEvent.AXIS_GESTURE_SCROLL_X_DISTANCE) != 0f ||
                event.getAxisValue(MotionEvent.AXIS_GESTURE_SCROLL_Y_DISTANCE) != 0f)
    }

    private fun handleTouchpadScrollGesture(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> resetGestureScroll()
            MotionEvent.ACTION_MOVE -> {
                val scrollX = event.getAxisValue(MotionEvent.AXIS_GESTURE_SCROLL_X_DISTANCE)
                val scrollY = event.getAxisValue(MotionEvent.AXIS_GESTURE_SCROLL_Y_DISTANCE)
                if (scrollX != 0f || scrollY != 0f) {
                    // 轴增量已经是「应滚动距离」（显示像素，向下/向右为正），与协议 Wheel 的
                    // dy/dx 正方向一致；按一格 = wheelStep 累加成整格。
                    gestureScrollAccumX += scrollX / wheelStep
                    gestureScrollAccumY += scrollY / wheelStep
                    val dx = gestureScrollAccumX.toInt()
                    val dy = gestureScrollAccumY.toInt()
                    if (dx != 0) gestureScrollAccumX -= dx
                    if (dy != 0) gestureScrollAccumY -= dy
                    if (dx != 0 || dy != 0) listener?.onRemoteWheel(dx.toFloat(), dy.toFloat())
                }
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> resetGestureScroll()
        }
        return true
    }

    private fun resetGestureScroll() {
        gestureScrollAccumX = 0f
        gestureScrollAccumY = 0f
    }

    private fun isTouchpadSource(event: MotionEvent): Boolean =
        (event.source and InputDevice.SOURCE_TOUCHPAD) == InputDevice.SOURCE_TOUCHPAD

    /**
     * 实体鼠标滚轮：把 `AXIS_VSCROLL` / `AXIS_HSCROLL`（一格 = 1.0）累积成整格发出。
     * `requireInside` 为 `true` 时指针落在黑边直接丢弃。
     *
     * 方向：Android 的 `AXIS_VSCROLL` 正值 = 滚轮向前（向上滚），而协议 `InputEvent::Wheel`
     * 的 `dy` 正值在注入端是 `-dy * WHEEL_DELTA`（滚轮向后 = 向下滚），故纵向取反；
     * 横向 `AXIS_HSCROLL` 正值（向右倾）与协议 `dx` 正值的物理方向一致，不取反。
     */
    private fun handleMouseWheel(event: MotionEvent, requireInside: Boolean) {
        if (requireInside && toRemoteInside(event.x, event.y) == null) return
        val vertical = event.getAxisValue(MotionEvent.AXIS_VSCROLL)
        val horizontal = event.getAxisValue(MotionEvent.AXIS_HSCROLL)
        if (vertical == 0f && horizontal == 0f) return
        mouseWheelAccumX += horizontal
        mouseWheelAccumY -= vertical
        val dx = mouseWheelAccumX.toInt()
        val dy = mouseWheelAccumY.toInt()
        if (dx != 0) mouseWheelAccumX -= dx
        if (dy != 0) mouseWheelAccumY -= dy
        if (dx != 0 || dy != 0) listener?.onRemoteWheel(dx.toFloat(), dy.toFloat())
    }

    private fun remoteButtonFor(actionButton: Int): Int? = when (actionButton) {
        MotionEvent.BUTTON_PRIMARY -> BUTTON_LEFT
        MotionEvent.BUTTON_SECONDARY -> BUTTON_RIGHT
        MotionEvent.BUTTON_TERTIARY -> BUTTON_MIDDLE
        else -> null
    }

    // ── 触摸入口 ────────────────────────────────────────────────────────────

    override fun onTouchEvent(event: MotionEvent): Boolean {
        // 触控板双指滚动是带 classification 的假单指手势，必须先于鼠标/触摸分支消费。
        if (isTouchpadScrollGesture(event)) return handleTouchpadScrollGesture(event)
        if (isMouseEvent(event)) {
            // Lock 模式下鼠标由指针捕获处理；这里的残余鼠标触摸事件直接吞掉。
            if (inputMode == InputMode.Lock) return true
            return handleMouseTouch(event)
        }
        return when (inputMode) {
            InputMode.Trackpad -> handleTrackpadTouch(event)
            // Lock 的触摸仍按绝对位置工作，手势语义与 Touch 一致。
            InputMode.Touch, InputMode.Lock -> handleTouchEvent(event)
        }
    }

    private fun handleTouchEvent(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> handleDown(event)
            MotionEvent.ACTION_POINTER_DOWN -> if (event.pointerCount == 2) handleSecondDown(event)
            MotionEvent.ACTION_MOVE -> handleMove(event)
            MotionEvent.ACTION_POINTER_UP -> if (event.pointerCount == 2) handlePointerUp(event)
            MotionEvent.ACTION_UP -> handleUp(event)
            MotionEvent.ACTION_CANCEL -> cancelGesture()
        }
        return true
    }

    // ── Touch 模式手势（逐行为沿用重构前实现）────────────────────────────────

    private fun handleDown(event: MotionEvent) {
        touchMode = TouchMode.OneFinger
        downTime = System.currentTimeMillis()
        downX = event.x
        downY = event.y
        lastTouchX = event.x
        lastTouchY = event.y
        moved = false
        leftDown = false
        longPressFired = false
        suppressTap = false
        removeCallbacks(longPressRunnable)
        postDelayed(longPressRunnable, longPressTimeout)
        sendMove(event.x, event.y)
    }

    private fun handleSecondDown(event: MotionEvent) {
        removeCallbacks(longPressRunnable)
        if (leftDown) {
            leftDown = false
            releaseButton(BUTTON_LEFT)
        }
        val centroid = centroid(event)
        touchMode = TouchMode.TwoFinger
        moved = false
        suppressTap = false
        twoStartTime = System.currentTimeMillis()
        twoStartDist = spacing(event)
        twoStartCentroid.set(centroid.x, centroid.y)
        lastCentroidY = centroid.y
        wheelAccum = 0f
        transformStartScale = scale
        anchorSurface.set((centroid.x - tx) / scale, (centroid.y - ty) / scale)
    }

    private fun handleMove(event: MotionEvent) {
        when (touchMode) {
            TouchMode.OneFinger -> {
                lastTouchX = event.x
                lastTouchY = event.y
                if (!moved && hypot(event.x - downX, event.y - downY) > touchSlop) {
                    moved = true
                    removeCallbacks(longPressRunnable)
                }
                if (moved && !longPressFired && !leftDown) {
                    leftDown = true
                    pressButton(BUTTON_LEFT)
                }
                if (!longPressFired) {
                    sendMove(event.x, event.y)
                }
            }

            TouchMode.TwoFinger -> {
                val distance = spacing(event)
                val centroid = centroid(event)
                val distanceDelta = abs(distance - twoStartDist)
                val moveDelta = hypot(
                    centroid.x - twoStartCentroid.x,
                    centroid.y - twoStartCentroid.y,
                )
                if (distanceDelta > touchSlop * 1.2f) {
                    touchMode = TouchMode.Transform
                    moved = true
                    handleTransform(event)
                } else if (moveDelta > touchSlop) {
                    touchMode = TouchMode.Wheel
                    moved = true
                    wheelAccum = 0f
                    lastCentroidY = centroid.y
                }
            }

            TouchMode.Transform -> handleTransform(event)
            TouchMode.Wheel -> handleWheel(event)
            TouchMode.Idle, TouchMode.Ignore -> Unit
        }
    }

    private fun handleTransform(event: MotionEvent) {
        val distance = spacing(event)
        val centroid = centroid(event)
        val factor = (distance / twoStartDist).coerceIn(0.05f, 20f)
        val newScale = (transformStartScale * factor).coerceIn(MIN_SCALE, MAX_SCALE)
        scale = newScale
        tx = centroid.x - anchorSurface.x * newScale
        ty = centroid.y - anchorSurface.y * newScale
        clampPan()
        applyTransform()
        onZoomChanged?.invoke(scale)
    }

    private fun handleWheel(event: MotionEvent) {
        val centroid = centroid(event)
        val delta = lastCentroidY - centroid.y
        lastCentroidY = centroid.y
        wheelAccum += delta / wheelStep
        val notches = wheelAccum.toInt()
        if (notches != 0) {
            wheelAccum -= notches
            // 触摸双指滚动只有纵向分量。
            listener?.onRemoteWheel(0f, notches.toFloat())
        }
    }

    private fun handlePointerUp(event: MotionEvent) {
        if (touchMode == TouchMode.TwoFinger && !moved &&
            System.currentTimeMillis() - twoStartTime < TWO_FINGER_TAP_TIMEOUT_MS
        ) {
            val centroid = centroid(event)
            sendRightClick(centroid.x, centroid.y)
            suppressTap = true
        }
        touchMode = TouchMode.Ignore
    }

    private fun handleUp(event: MotionEvent) {
        removeCallbacks(longPressRunnable)
        if (touchMode == TouchMode.OneFinger) {
            if (leftDown) {
                leftDown = false
                releaseButton(BUTTON_LEFT)
            } else if (
                !moved &&
                !longPressFired &&
                !suppressTap &&
                System.currentTimeMillis() - downTime < longPressTimeout
            ) {
                performClick()
                sendLeftClick(event.x, event.y)
            }
        }
        resetTouchGesture()
    }

    private fun cancelGesture() {
        resetTouchGesture()
    }

    /** 清空 Touch 手势状态；若触摸手势还按着左键，先成对抬起。 */
    private fun resetTouchGesture() {
        removeCallbacks(longPressRunnable)
        if (leftDown) {
            leftDown = false
            releaseButton(BUTTON_LEFT)
        }
        touchMode = TouchMode.Idle
        moved = false
        longPressFired = false
        suppressTap = false
    }

    override fun performClick(): Boolean {
        super.performClick()
        return true
    }

    // ── Trackpad 模式手势（相对触控板）──────────────────────────────────────

    private fun handleTrackpadTouch(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> trackpadDown(event)
            MotionEvent.ACTION_POINTER_DOWN -> trackpadPointerDown(event)
            MotionEvent.ACTION_MOVE -> trackpadMove(event)
            MotionEvent.ACTION_POINTER_UP -> trackpadPointerUp(event)
            MotionEvent.ACTION_UP -> trackpadUp()
            MotionEvent.ACTION_CANCEL -> trackpadCancel()
        }
        return true
    }

    private fun trackpadDown(event: MotionEvent) {
        removeCallbacks(trackpadLongPressRunnable)
        tpMode = TrackpadMode.One
        tpDownTime = System.currentTimeMillis()
        tpDownX = event.x
        tpDownY = event.y
        tpLastX = event.x
        tpLastY = event.y
        tpMoved = false
        tpLongPressFired = false
        tpSuppressTap = false
        ensureVirtualCursor()
        // 长按判定与 Touch 模式共用系统超时。
        postDelayed(trackpadLongPressRunnable, longPressTimeout)
    }

    private fun trackpadPointerDown(event: MotionEvent) {
        removeCallbacks(trackpadLongPressRunnable)
        val count = event.pointerCount
        // 单指已经拖动过，就不再算作双指/三指点按。
        val alreadyMoved = tpMoved ||
            (tpMode == TrackpadMode.Two && tpTwoMoved) ||
            (tpMode == TrackpadMode.Three && tpThreeMoved)
        val centroid = centroid(event)
        when {
            count == 2 -> {
                tpMode = TrackpadMode.Two
                tpTwoMoved = alreadyMoved
                tpTwoStartTime = System.currentTimeMillis()
                tpTwoStartDist = spacing(event)
                tpStartCentroid.set(centroid.x, centroid.y)
                tpLastCentroidX = centroid.x
                tpLastCentroidY = centroid.y
                tpWheelAccumX = 0f
                tpWheelAccumY = 0f
            }

            count == 3 -> {
                tpMode = TrackpadMode.Three
                tpThreeMoved = alreadyMoved
                tpThreeStartTime = System.currentTimeMillis()
                tpStartCentroid.set(centroid.x, centroid.y)
            }

            else -> tpMode = TrackpadMode.Ignore
        }
    }

    private fun trackpadMove(event: MotionEvent) {
        when (tpMode) {
            TrackpadMode.One -> {
                val dx = event.x - tpLastX
                val dy = event.y - tpLastY
                tpLastX = event.x
                tpLastY = event.y
                if (!tpMoved && hypot(event.x - tpDownX, event.y - tpDownY) > touchSlop) {
                    tpMoved = true
                    removeCallbacks(trackpadLongPressRunnable)
                }
                if (tpMoved && !tpLongPressFired) {
                    moveVirtualBy(dx, dy)
                }
            }

            TrackpadMode.Two -> {
                val centroid = centroid(event)
                if (!tpTwoMoved) {
                    val distance = spacing(event)
                    val moveDelta = hypot(
                        centroid.x - tpStartCentroid.x,
                        centroid.y - tpStartCentroid.y,
                    )
                    // 双指捏合不再缩放，但捏合也算「动过」，不能当轻点。
                    if (moveDelta > touchSlop || abs(distance - tpTwoStartDist) > touchSlop * 1.2f) {
                        tpTwoMoved = true
                    }
                }
                val dxPixels = centroid.x - tpLastCentroidX
                val dyPixels = centroid.y - tpLastCentroidY
                tpLastCentroidX = centroid.x
                tpLastCentroidY = centroid.y
                // 只有真正开始拖动后才发滚轮：双指轻点期间的小幅抖动不能产生滚动。
                if (tpTwoMoved) {
                    // 向右滑 → 正向横向滚轮；向上滑（y 变小）→ 正向纵向滚轮。
                    tpWheelAccumX += dxPixels / wheelStep
                    tpWheelAccumY += (-dyPixels) / wheelStep
                    emitTrackpadWheel()
                }
            }

            TrackpadMode.Three -> {
                if (!tpThreeMoved) {
                    val centroid = centroid(event)
                    val moveDelta = hypot(
                        centroid.x - tpStartCentroid.x,
                        centroid.y - tpStartCentroid.y,
                    )
                    if (moveDelta > touchSlop) tpThreeMoved = true
                }
            }

            TrackpadMode.Idle, TrackpadMode.Ignore -> Unit
        }
    }

    private fun trackpadPointerUp(event: MotionEvent) {
        removeCallbacks(trackpadLongPressRunnable)
        when {
            event.pointerCount == 2 && tpMode == TrackpadMode.Two -> {
                if (!tpTwoMoved &&
                    System.currentTimeMillis() - tpTwoStartTime < TWO_FINGER_TAP_TIMEOUT_MS
                ) {
                    sendRightClickVirtual()
                    tpSuppressTap = true
                }
                tpMode = TrackpadMode.Ignore
            }

            event.pointerCount == 3 && tpMode == TrackpadMode.Three -> {
                if (!tpThreeMoved &&
                    System.currentTimeMillis() - tpThreeStartTime < THREE_FINGER_TAP_TIMEOUT_MS
                ) {
                    sendMiddleClickVirtual()
                    tpSuppressTap = true
                }
                tpMode = TrackpadMode.Ignore
            }

            else -> tpMode = TrackpadMode.Ignore
        }
    }

    private fun trackpadUp() {
        removeCallbacks(trackpadLongPressRunnable)
        if (tpMode == TrackpadMode.One) {
            if (!tpMoved && !tpLongPressFired && !tpSuppressTap &&
                System.currentTimeMillis() - tpDownTime < longPressTimeout
            ) {
                sendLeftClickVirtual()
            }
        }
        resetTrackpadGesture()
    }

    private fun trackpadCancel() {
        resetTrackpadGesture()
    }

    private fun resetTrackpadGesture() {
        removeCallbacks(trackpadLongPressRunnable)
        tpMode = TrackpadMode.Idle
        tpMoved = false
        tpLongPressFired = false
        tpSuppressTap = false
        tpTwoMoved = false
        tpThreeMoved = false
        tpWheelAccumX = 0f
        tpWheelAccumY = 0f
    }

    private fun emitTrackpadWheel() {
        val dx = tpWheelAccumX.toInt()
        val dy = tpWheelAccumY.toInt()
        if (dx != 0) tpWheelAccumX -= dx
        if (dy != 0) tpWheelAccumY -= dy
        if (dx != 0 || dy != 0) listener?.onRemoteWheel(dx.toFloat(), dy.toFloat())
    }

    // ── 虚拟光标 ────────────────────────────────────────────────────────────

    /** 相对位移（View 像素）→ 输入坐标系像素，累加到虚拟光标并发出绝对坐标。 */
    private fun moveVirtualBy(viewDx: Float, viewDy: Float) {
        val rect = contentRect() ?: return
        ensureVirtualCursor()
        if (!virtualValid) return
        // 手指位移先换成「画面比例」（除以实际绘制尺寸，含 contain base 与本地缩放），
        // 再乘输入坐标系尺寸。横纵分开算：显示器的宽高比与编码帧可能有偶数取整差异。
        val drawWidth = remoteWidth * rect[2] * scale
        val drawHeight = remoteHeight * rect[2] * scale
        if (drawWidth <= 0f || drawHeight <= 0f) return
        val targetW = targetWidth()
        val targetH = targetHeight()
        val maxX = (targetW - 1).coerceAtLeast(0).toFloat()
        val maxY = (targetH - 1).coerceAtLeast(0).toFloat()
        virtualX = (virtualX + viewDx / drawWidth * targetW * sensitivity).coerceIn(0f, maxX)
        virtualY = (virtualY + viewDy / drawHeight * targetH * sensitivity).coerceIn(0f, maxY)
        listener?.onRemoteMove(virtualX, virtualY)
    }

    /** 只把虚拟光标当前位置同步给远端；返回是否成功（输入尺寸未知时失败）。 */
    private fun sendVirtualMove(): Boolean {
        if (targetWidth() <= 0 || targetHeight() <= 0) return false
        ensureVirtualCursor()
        if (!virtualValid) return false
        listener?.onRemoteMove(virtualX, virtualY)
        return true
    }

    /**
     * 虚拟光标初值：最近一次绝对移动的位置；还没有则取**输入坐标系**中心。
     * `setRemoteSize` / `setInputSize` 会在尺寸变化时重新钳制。
     */
    private fun ensureVirtualCursor() {
        val targetW = targetWidth()
        val targetH = targetHeight()
        if (targetW <= 0 || targetH <= 0) {
            virtualValid = false
            return
        }
        if (virtualValid) return
        virtualX = ((targetW - 1) / 2f).coerceAtLeast(0f)
        virtualY = ((targetH - 1) / 2f).coerceAtLeast(0f)
        virtualValid = true
    }

    private fun clampVirtualCursor() {
        val targetW = targetWidth()
        val targetH = targetHeight()
        if (targetW <= 0 || targetH <= 0) {
            virtualValid = false
            return
        }
        if (!virtualValid) {
            ensureVirtualCursor()
            return
        }
        virtualX = virtualX.coerceIn(0f, (targetW - 1).toFloat())
        virtualY = virtualY.coerceIn(0f, (targetH - 1).toFloat())
    }

    private fun sendLeftClickVirtual() {
        if (!sendVirtualMove()) return
        performClick()
        pressButton(BUTTON_LEFT)
        releaseButton(BUTTON_LEFT)
    }

    private fun sendRightClickVirtual() {
        if (!sendVirtualMove()) return
        pressButton(BUTTON_RIGHT)
        releaseButton(BUTTON_RIGHT)
    }

    private fun sendMiddleClickVirtual() {
        if (!sendVirtualMove()) return
        pressButton(BUTTON_MIDDLE)
        releaseButton(BUTTON_MIDDLE)
    }

    // ── 按键状态回收 ────────────────────────────────────────────────────────

    private fun pressButton(button: Int) {
        if (pressedButtons.add(button)) listener?.onRemoteButton(button, true)
    }

    private fun releaseButton(button: Int) {
        if (pressedButtons.remove(button)) listener?.onRemoteButton(button, false)
    }

    private fun releaseAllButtons() {
        mouseTrackedButtons.clear()
        if (pressedButtons.isEmpty()) return
        val snapshot = pressedButtons.toList()
        pressedButtons.clear()
        for (button in snapshot) listener?.onRemoteButton(button, false)
    }

    // ── 坐标换算与本地变换 ──────────────────────────────────────────────────

    /**
     * 远端画面在视图里的 contain 矩形：`[offsetX, offsetY, baseScale]`。
     * Rust 的渲染器按同一规则把远端画面居中缩放。
     */
    private fun contentRect(): FloatArray? {
        if (remoteWidth <= 0 || remoteHeight <= 0 || width <= 0 || height <= 0) return null
        val base = min(width.toFloat() / remoteWidth, height.toFloat() / remoteHeight)
        val drawWidth = remoteWidth * base
        val drawHeight = remoteHeight * base
        return floatArrayOf(
            (width - drawWidth) / 2f,
            (height - drawHeight) / 2f,
            base,
        )
    }

    /**
     * 视图坐标（未叠加本地缩放前）→ **输入坐标系**（显示器物理像素）坐标；
     * 先按画面比例换算，再乘 [targetWidth]/[targetHeight]，总是钳制到画面内。
     */
    private fun toRemote(x: Float, y: Float): Pair<Float, Float>? {
        val rect = contentRect() ?: return null
        val surfaceX = (x - tx) / scale
        val surfaceY = (y - ty) / scale
        val (fx, fy) = surfaceFraction(surfaceX, surfaceY, rect) ?: return null
        return fractionToTarget(fx, fy)
    }

    /**
     * 仅当指针落在 contain 矩形内（黑边之外）才换算；否则返回 `null`。
     * 悬停/滚轮/鼠标点击用它，避免在黑边上产生「贴边」的假移动/假点击。
     */
    private fun toRemoteInside(x: Float, y: Float): Pair<Float, Float>? {
        val rect = contentRect() ?: return null
        val surfaceX = (x - tx) / scale
        val surfaceY = (y - ty) / scale
        val left = rect[0]
        val top = rect[1]
        val base = rect[2]
        val right = left + remoteWidth * base
        val bottom = top + remoteHeight * base
        if (surfaceX < left - EDGE_EPSILON || surfaceX > right + EDGE_EPSILON ||
            surfaceY < top - EDGE_EPSILON || surfaceY > bottom + EDGE_EPSILON
        ) {
            return null
        }
        val (fx, fy) = surfaceFraction(surfaceX, surfaceY, rect) ?: return null
        return fractionToTarget(fx, fy)
    }

    /**
     * 视图（未叠加本地缩放前）坐标 → contain 画面内的比例 `[0, 1]`。
     * 编码帧的宽高比与显示器一致，故同一比例在两种坐标系里指向同一个物理点。
     */
    private fun surfaceFraction(
        surfaceX: Float,
        surfaceY: Float,
        rect: FloatArray,
    ): Pair<Float, Float>? {
        val drawWidth = remoteWidth * rect[2]
        val drawHeight = remoteHeight * rect[2]
        if (drawWidth <= 0f || drawHeight <= 0f) return null
        val fx = ((surfaceX - rect[0]) / drawWidth).coerceIn(0f, 1f)
        val fy = ((surfaceY - rect[1]) / drawHeight).coerceIn(0f, 1f)
        return fx to fy
    }

    /** 画面比例 → 输入坐标系像素（钳制到 `[0, 尺寸-1]`，与注入端的局部坐标上限一致）。 */
    private fun fractionToTarget(fx: Float, fy: Float): Pair<Float, Float> {
        val targetW = targetWidth()
        val targetH = targetHeight()
        val maxX = (targetW - 1).coerceAtLeast(0).toFloat()
        val maxY = (targetH - 1).coerceAtLeast(0).toFloat()
        val remoteX = (fx * targetW).coerceIn(0f, maxX)
        val remoteY = (fy * targetH).coerceIn(0f, maxY)
        return remoteX to remoteY
    }

    /** 绝对移动（触摸手势用，钳制到画面内，保持重构前行为）。 */
    private fun sendMove(x: Float, y: Float) {
        val (remoteX, remoteY) = toRemote(x, y) ?: return
        virtualX = remoteX
        virtualY = remoteY
        virtualValid = true
        listener?.onRemoteMove(remoteX, remoteY)
    }

    /** 绝对移动（物理鼠标用，黑边内才发）；返回是否发出。 */
    private fun sendAbsoluteInside(x: Float, y: Float): Boolean {
        val (remoteX, remoteY) = toRemoteInside(x, y) ?: return false
        virtualX = remoteX
        virtualY = remoteY
        virtualValid = true
        listener?.onRemoteMove(remoteX, remoteY)
        return true
    }

    private fun sendLeftClick(x: Float, y: Float) {
        sendMove(x, y)
        pressButton(BUTTON_LEFT)
        releaseButton(BUTTON_LEFT)
    }

    private fun sendRightClick(x: Float, y: Float) {
        sendMove(x, y)
        pressButton(BUTTON_RIGHT)
        releaseButton(BUTTON_RIGHT)
    }

    private fun applyTransform() {
        val view = surfaceView ?: return
        view.scaleX = scale
        view.scaleY = scale
        view.translationX = tx
        view.translationY = ty
        invalidate()
    }

    /** 限制平移，保证画面不会被拖出视图（1× 时正好居中）。 */
    private fun clampPan() {
        val rect = contentRect() ?: return
        val offsetX = rect[0]
        val offsetY = rect[1]
        val base = rect[2]
        val drawWidth = remoteWidth * base
        val drawHeight = remoteHeight * base
        val viewWidth = width.toFloat()
        val viewHeight = height.toFloat()
        val scaledWidth = drawWidth * scale
        val scaledHeight = drawHeight * scale

        tx = if (scaledWidth <= viewWidth) {
            viewWidth / 2f - (offsetX + drawWidth / 2f) * scale
        } else {
            tx.coerceIn(viewWidth - (offsetX + drawWidth) * scale, -offsetX * scale)
        }
        ty = if (scaledHeight <= viewHeight) {
            viewHeight / 2f - (offsetY + drawHeight / 2f) * scale
        } else {
            ty.coerceIn(viewHeight - (offsetY + drawHeight) * scale, -offsetY * scale)
        }
    }

    private fun spacing(event: MotionEvent): Float {
        if (event.pointerCount < 2) return 1f
        val dx = event.getX(0) - event.getX(1)
        val dy = event.getY(0) - event.getY(1)
        return hypot(dx, dy).coerceAtLeast(1f)
    }

    private fun centroid(event: MotionEvent): PointF {
        if (event.pointerCount == 0) return PointF(0f, 0f)
        var sumX = 0f
        var sumY = 0f
        for (index in 0 until event.pointerCount) {
            sumX += event.getX(index)
            sumY += event.getY(index)
        }
        return PointF(sumX / event.pointerCount, sumY / event.pointerCount)
    }

    private fun isMouseEvent(event: MotionEvent): Boolean {
        val source = event.source
        if ((source and InputDevice.SOURCE_MOUSE) == InputDevice.SOURCE_MOUSE) return true
        return event.pointerCount > 0 && event.getToolType(0) == MotionEvent.TOOL_TYPE_MOUSE
    }

    private fun isPointerMotionSource(event: MotionEvent): Boolean {
        val source = event.source
        return (source and InputDevice.SOURCE_MOUSE) == InputDevice.SOURCE_MOUSE ||
            (source and InputDevice.SOURCE_TOUCHPAD) == InputDevice.SOURCE_TOUCHPAD
    }

    companion object {
        const val BUTTON_LEFT = 0
        const val BUTTON_RIGHT = 1
        const val BUTTON_MIDDLE = 2

        private const val MIN_SCALE = 1f
        private const val MAX_SCALE = 8f
        private const val MIN_SENSITIVITY = 0.5f
        private const val MAX_SENSITIVITY = 2.5f
        private const val TWO_FINGER_TAP_TIMEOUT_MS = 400L
        private const val THREE_FINGER_TAP_TIMEOUT_MS = 300L

        /** 申请指针捕获后的复查延迟（系统回调可能晚一两帧）。 */
        private const val POINTER_CAPTURE_CHECK_MS = 300L

        /** contain 矩形边界的容差（View 像素），避免整数取整把边缘一个像素判成黑边。 */
        private const val EDGE_EPSILON = 0.5f
    }
}
