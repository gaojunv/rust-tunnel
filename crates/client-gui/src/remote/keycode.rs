//! 跨平台键码约定（控制器编码、被控端解码）。
//!
//! 控制器侧（egui 捕获）与被控端（enigo 注入）必须共用同一套 `code` 语义，因为
//! `rust_tunnel_remote::KeyEvent.code` 只约定「由上层约定」。此处定义：
//! - 可打印键（字母/数字/标点）也发**键码事件**（按下+抬起配对），由被控端映射成
//!   Windows VK / macOS CGKeyCode / Linux keysym 注入——最终字符由**被控端**的键盘布局
//!   与输入法决定，而不是控制器算好的 Unicode 码点；
//! - `TEXT` 是**遗留**语义（`KeyEvent.text` 承载字符），控制器不再发送，被控端保留解码
//!   以兼容旧控制器；
//! - 其余为特殊键/修饰键的稳定编号。
//!
//! 分区（**改动前先看撞号**）：0..=16 特殊键段（0 = 遗留 `TEXT`、16 = `CAPS_LOCK`）、
//! 20..=31 F1..=F12、40..=43 修饰键、0x100 起字母/数字/标点、0x140 起 F13..=F24。

/// 可打印文本（键值在 `KeyEvent.text` 里）。**遗留**：控制器已不再发送。
pub const TEXT: u32 = 0;
/// 回车。
pub const ENTER: u32 = 1;
/// Tab。
pub const TAB: u32 = 2;
/// 退格。
pub const BACKSPACE: u32 = 3;
/// Esc。
pub const ESCAPE: u32 = 4;
/// Delete。
pub const DELETE: u32 = 5;
/// 左方向键。
pub const ARROW_LEFT: u32 = 6;
/// 右方向键。
pub const ARROW_RIGHT: u32 = 7;
/// 上方向键。
pub const ARROW_UP: u32 = 8;
/// 下方向键。
pub const ARROW_DOWN: u32 = 9;
/// Home。
pub const HOME: u32 = 10;
/// End。
pub const END: u32 = 11;
/// PageUp。
pub const PAGE_UP: u32 = 12;
/// PageDown。
pub const PAGE_DOWN: u32 = 13;
/// 空格。
pub const SPACE: u32 = 14;
/// Insert。
pub const INSERT: u32 = 15;
/// Caps Lock（大小写锁定）。点按即切换被控端的大小写锁定状态。
pub const CAPS_LOCK: u32 = 16;
/// F1（F1..=F12 为连续区间 20..=31）。
pub const F1: u32 = 20;
/// Ctrl。
pub const CTRL: u32 = 40;
/// Shift。
pub const SHIFT: u32 = 41;
/// Alt / Option。
pub const ALT: u32 = 42;
/// Meta / Cmd / Win。
pub const META: u32 = 43;

/// 字母 A（`LETTER_A + (b'A'..=b'Z')` 的偏移，0x100..=0x119）。
pub const LETTER_A: u32 = 0x100;
/// 字母 Z。
pub const LETTER_Z: u32 = 0x119;
/// 数字 0（`DIGIT_0 + b'0'..=b'9'` 的偏移，0x120..=0x129）。
pub const DIGIT_0: u32 = 0x120;
/// 数字 9。
pub const DIGIT_9: u32 = 0x129;
/// `-`。
pub const MINUS: u32 = 0x12A;
/// `=`。
pub const EQUALS: u32 = 0x12B;
/// `[`。
pub const OPEN_BRACKET: u32 = 0x12C;
/// `]`。
pub const CLOSE_BRACKET: u32 = 0x12D;
/// `\`。
pub const BACKSLASH: u32 = 0x12E;
/// `;`。
pub const SEMICOLON: u32 = 0x12F;
/// `'`。
pub const QUOTE: u32 = 0x130;
/// `` ` ``。
pub const BACKTICK: u32 = 0x131;
/// `,`。
pub const COMMA: u32 = 0x132;
/// `.`。
pub const PERIOD: u32 = 0x133;
/// `/`。
pub const SLASH: u32 = 0x134;
/// F13（F13..=F24 为连续区间 0x140..=0x14B，与 F1..=F12 分开以免和修饰键撞号）。
pub const F13: u32 = 0x140;
/// F24。
pub const F24: u32 = 0x14B;
