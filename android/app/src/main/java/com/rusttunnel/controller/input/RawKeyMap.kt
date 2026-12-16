package com.rusttunnel.controller.input

/**
 * 字符 → 协议键位码的映射（**被控端输入法**模式用）。
 *
 * 软键盘提交的 ASCII 字符不再走 Unicode 文本注入（那会绕过被控端输入法），而是按
 * US 布局还原成「物理键 + 是否需要 Shift」，由被控端自己决定最终字符并驱动它的输入法
 * （拼音组合、候选框都在远端画面里）。协议键位码与 `crates/android-jni/src/keycode.rs`
 * 的 `keycode` 模块逐值一致。
 */
internal data class RawKeyPress(val code: Int, val shift: Boolean)

internal object RawKeyMap {
    private const val ENTER = 1
    private const val TAB = 2
    private const val SPACE = 14
    private const val LETTER_A = 0x100
    private const val DIGIT_0 = 0x120
    private const val MINUS = 0x12A
    private const val EQUALS = 0x12B
    private const val OPEN_BRACKET = 0x12C
    private const val CLOSE_BRACKET = 0x12D
    private const val BACKSLASH = 0x12E
    private const val SEMICOLON = 0x12F
    private const val QUOTE = 0x130
    private const val BACKTICK = 0x131
    private const val COMMA = 0x132
    private const val PERIOD = 0x133
    private const val SLASH = 0x134

    /** 字符对应的按键；不可映射（非 ASCII）返回 `null`，由调用方走 Unicode 兜底。 */
    fun lookup(ch: Char): RawKeyPress? = when (ch) {
        in 'a'..'z' -> RawKeyPress(LETTER_A + (ch - 'a'), false)
        in 'A'..'Z' -> RawKeyPress(LETTER_A + (ch - 'A'), true)
        in '0'..'9' -> RawKeyPress(DIGIT_0 + (ch - '0'), false)
        ' ' -> RawKeyPress(SPACE, false)
        '\n', '\r' -> RawKeyPress(ENTER, false)
        '\t' -> RawKeyPress(TAB, false)
        '-' -> RawKeyPress(MINUS, false)
        '_' -> RawKeyPress(MINUS, true)
        '=' -> RawKeyPress(EQUALS, false)
        '+' -> RawKeyPress(EQUALS, true)
        '[' -> RawKeyPress(OPEN_BRACKET, false)
        '{' -> RawKeyPress(OPEN_BRACKET, true)
        ']' -> RawKeyPress(CLOSE_BRACKET, false)
        '}' -> RawKeyPress(CLOSE_BRACKET, true)
        '\\' -> RawKeyPress(BACKSLASH, false)
        '|' -> RawKeyPress(BACKSLASH, true)
        ';' -> RawKeyPress(SEMICOLON, false)
        ':' -> RawKeyPress(SEMICOLON, true)
        '\'' -> RawKeyPress(QUOTE, false)
        '"' -> RawKeyPress(QUOTE, true)
        '`' -> RawKeyPress(BACKTICK, false)
        '~' -> RawKeyPress(BACKTICK, true)
        ',' -> RawKeyPress(COMMA, false)
        '<' -> RawKeyPress(COMMA, true)
        '.' -> RawKeyPress(PERIOD, false)
        '>' -> RawKeyPress(PERIOD, true)
        '/' -> RawKeyPress(SLASH, false)
        '?' -> RawKeyPress(SLASH, true)
        '!' -> RawKeyPress(DIGIT_0 + 1, true)
        '@' -> RawKeyPress(DIGIT_0 + 2, true)
        '#' -> RawKeyPress(DIGIT_0 + 3, true)
        '$' -> RawKeyPress(DIGIT_0 + 4, true)
        '%' -> RawKeyPress(DIGIT_0 + 5, true)
        '^' -> RawKeyPress(DIGIT_0 + 6, true)
        '&' -> RawKeyPress(DIGIT_0 + 7, true)
        '*' -> RawKeyPress(DIGIT_0 + 8, true)
        '(' -> RawKeyPress(DIGIT_0 + 9, true)
        ')' -> RawKeyPress(DIGIT_0 + 0, true)
        else -> null
    }
}
