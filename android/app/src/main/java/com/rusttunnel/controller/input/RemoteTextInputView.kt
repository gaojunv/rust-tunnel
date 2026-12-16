package com.rusttunnel.controller.input

import android.content.Context
import android.graphics.Color
import android.text.InputType
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.CompletionInfo
import android.view.inputmethod.CorrectionInfo
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import com.rusttunnel.controller.HostController

/**
 * 软键盘捕获视图（1×1、透明、可聚焦，不做实际文本编辑）。
 *
 * **被控端输入法模式**：`inputType` 声明为明文密码变体
 * （`TYPE_TEXT_VARIATION_VISIBLE_PASSWORD`），平板输入法因此关闭拼音组合与候选、
 * 把按键当纯英文键盘逐字 `commitText`；每个字符再按 US 布局还原成协议键位码点按发给
 * 远端，由**被控端**的键盘布局与输入法完成拼音组合与候选上屏（候选框显示在远端画面里）。
 *
 * 兜底：
 * - 个别输入法无视密码变体仍做组合：`setComposingText` 把新增字母当原始按键增量发出去
 *   （远端输入法同步组合）；`commitText` 若给出不同文本，先退格撤回再走兜底。
 * - 非 ASCII 文本（输入法硬上屏的中文、emoji、粘贴）走 `sendText` 的 Unicode 注入。
 * - 退格 / 回车 / 方向键映射成一次「按下 + 抬起」。
 */
class RemoteTextInputView(context: Context) : View(context) {
    private val imm = context.getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager

    /** 输入法当前组合串（仅少数不遵守密码变体的输入法会走到）。 */
    private var composing = ""

    init {
        isFocusable = true
        isFocusableInTouchMode = true
        importantForAutofill = IMPORTANT_FOR_AUTOFILL_NO
        setBackgroundColor(Color.TRANSPARENT)
    }

    override fun onCheckIsTextEditor(): Boolean = true

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        // 明文密码变体：字符可见，但输入法不学习、不出候选、不做组合，逐字 commit。
        outAttrs.inputType = InputType.TYPE_CLASS_TEXT or
            InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
        outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_FULLSCREEN or
            EditorInfo.IME_FLAG_NO_EXTRACT_UI or
            EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING or
            EditorInfo.IME_ACTION_NONE
        return object : BaseInputConnection(this, false) {
            override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
                commit(text?.toString().orEmpty())
                return true
            }

            override fun setComposingText(text: CharSequence?, newCursorPosition: Int): Boolean {
                compose(text?.toString().orEmpty())
                return true
            }

            override fun finishComposingText(): Boolean {
                composing = ""
                return true
            }

            override fun commitCompletion(text: CompletionInfo?): Boolean {
                if (text != null) commit(text.text.toString())
                return true
            }

            override fun commitCorrection(correctionInfo: CorrectionInfo?): Boolean {
                if (correctionInfo != null) commit(correctionInfo.newText.toString())
                return true
            }

            override fun sendKeyEvent(event: KeyEvent): Boolean {
                // 输入法的退格/回车/方向键只保证 ACTION_DOWN，远端若收到半对事件会卡住键位，
                // 因此这里统一按「点按」发送完整的按下+抬起。
                if (event.action == KeyEvent.ACTION_DOWN) {
                    if (event.keyCode == KeyEvent.KEYCODE_DEL) {
                        if (composing.isNotEmpty()) composing = composing.dropLast(1)
                    } else {
                        composing = ""
                    }
                    HostController.sendAndroidKeyTap(event.keyCode)
                }
                return true
            }

            override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
                val before = beforeLength.coerceIn(0, 64)
                val after = afterLength.coerceIn(0, 64)
                if (before > 0 && composing.isNotEmpty()) {
                    composing = composing.dropLast(before.coerceAtMost(composing.length))
                }
                repeat(before) { HostController.sendAndroidKeyTap(KeyEvent.KEYCODE_DEL) }
                repeat(after) { HostController.sendAndroidKeyTap(KeyEvent.KEYCODE_FORWARD_DEL) }
                return true
            }

            override fun performEditorAction(actionCode: Int): Boolean {
                composing = ""
                HostController.sendAndroidKeyTap(KeyEvent.KEYCODE_ENTER)
                return true
            }
        }
    }

    /** 输入法上屏：把文本按原始按键发给远端；非 ASCII 段落才回退到 Unicode 注入。 */
    private fun commit(text: String) {
        if (text.isEmpty()) return
        if (composing.isNotEmpty()) {
            val pending = composing
            composing = ""
            when {
                // 英文整词上屏：字母已逐字发过，远端输入法自己保留着组合状态。
                text == pending -> return
                // 组合串后追加了内容（空格/标点/更多字母）：只补发多出来的部分。
                text.startsWith(pending) -> {
                    sendAsRawKeys(text.substring(pending.length))
                    return
                }
                // 输入法把组合串换成了别的文本（如拼音→中文）：退格撤回已发的组合字母。
                else -> repeat(pending.length) {
                    HostController.sendAndroidKeyTap(KeyEvent.KEYCODE_DEL)
                }
            }
        }
        sendAsRawKeys(text)
    }

    /** 组合中：把相对上一帧新增的字母逐字发给远端（可映射的才发）。 */
    private fun compose(next: String) {
        val prev = composing
        if (next == prev) return
        var common = 0
        val shorter = minOf(prev.length, next.length)
        while (common < shorter && prev[common] == next[common]) common++
        repeat(prev.length - common) { HostController.sendAndroidKeyTap(KeyEvent.KEYCODE_DEL) }
        for (ch in next.substring(common)) {
            val press = RawKeyMap.lookup(ch)
            if (press != null) HostController.sendRawKeyTap(press.code, press.shift)
        }
        composing = next
    }

    /** 逐字符发出：ASCII 走原始按键，非 ASCII 连续段落合并成一次 Unicode 文本注入。 */
    private fun sendAsRawKeys(text: String) {
        val unicode = StringBuilder()
        fun flushUnicode() {
            if (unicode.isNotEmpty()) {
                HostController.sendText(unicode.toString())
                unicode.clear()
            }
        }
        for (ch in text) {
            val press = RawKeyMap.lookup(ch)
            if (press == null) {
                unicode.append(ch)
            } else {
                flushUnicode()
                HostController.sendRawKeyTap(press.code, press.shift)
            }
        }
        flushUnicode()
    }

    /** 弹出软键盘（工具条「键盘」按钮）。 */
    fun showKeyboard() {
        requestFocus()
        post {
            imm.showSoftInput(this, InputMethodManager.SHOW_IMPLICIT)
        }
    }

    fun hideKeyboard() {
        imm.hideSoftInputFromWindow(windowToken, 0)
    }

    fun isKeyboardVisible(): Boolean = imm.isActive(this)
}
