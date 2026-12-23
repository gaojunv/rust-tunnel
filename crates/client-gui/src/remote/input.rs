//! 跨平台输入：egui 键码/修饰键编码、键码 → enigo/VK 映射、enigo 注入与输入门控状态机。

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

// enigo 的 `move_mouse` / `button` / `scroll` / `key` 由这两个 trait 提供，必须引入。
use enigo::{Keyboard as _, Mouse as _};
use rust_tunnel_remote::{InputEvent, InputSink, KeyEvent, MouseButton, RemoteError, RemoteResult};

use super::capture::{lock_platform_screen, query_origins};
use super::{keycode, modifier};

/// 把 egui 修饰键状态编码为位掩码。
///
/// **META 只来自 `mac_cmd`，绝不来自 `command`**：egui 的 `command` 在 macOS 上是 ⌘、在
/// Windows/Linux 上是 Ctrl（`command == ctrl`）。若按 `command` 置 META，Windows 上每敲一次
/// Ctrl 都会同时给远端按下 Win 键，污染所有 Ctrl 快捷键（且本机键盘根本发不出 Win 键，
/// 用户无从察觉）。
#[must_use]
pub fn egui_modifiers(m: egui::Modifiers) -> u8 {
    let mut bits = 0_u8;
    if m.alt {
        bits |= modifier::ALT;
    }
    if m.ctrl {
        bits |= modifier::CTRL;
    }
    if m.shift {
        bits |= modifier::SHIFT;
    }
    if m.mac_cmd {
        bits |= modifier::META;
    }
    bits
}

/// egui 逻辑键 → 跨平台键码；无法映射的键（egui 的伪键 `Copy`/`Cut`/`Paste`、F25 以上等）
/// 返回 `None`（静默忽略）。
///
/// # 为什么用 `Event::Key.key`（logical-or-physical fallback）而不是 `physical_key`
///
/// 远端要的是「按**远端桌面**的布局与输入法输入」。VK / CGKeyCode / keysym 都是**逻辑键**：
/// 被控端拿它去查**自己**的布局决定字符。用物理位置反而会把控制器的布局强加给远端（同一
/// 个物理键在两种布局下是不同的字符）——跨布局场景下「按键位」比「按位置」更符合语义。
///
/// 上档标点（`:`/`+`/`!` 等）映射到**同一物理键**：Shift 由修饰键事件单独转发，远端按下
/// Shift + 该键自然得到上档字符。
#[must_use]
pub fn egui_key_to_code(key: egui::Key) -> Option<u32> {
    use egui::Key;
    Some(match key {
        Key::Enter => keycode::ENTER,
        Key::Tab => keycode::TAB,
        Key::Backspace => keycode::BACKSPACE,
        Key::Escape => keycode::ESCAPE,
        Key::Delete => keycode::DELETE,
        Key::ArrowLeft => keycode::ARROW_LEFT,
        Key::ArrowRight => keycode::ARROW_RIGHT,
        Key::ArrowUp => keycode::ARROW_UP,
        Key::ArrowDown => keycode::ARROW_DOWN,
        Key::Home => keycode::HOME,
        Key::End => keycode::END,
        Key::PageUp => keycode::PAGE_UP,
        Key::PageDown => keycode::PAGE_DOWN,
        Key::Space => keycode::SPACE,
        Key::Insert => keycode::INSERT,
        Key::F1 => keycode::F1,
        Key::F2 => keycode::F1 + 1,
        Key::F3 => keycode::F1 + 2,
        Key::F4 => keycode::F1 + 3,
        Key::F5 => keycode::F1 + 4,
        Key::F6 => keycode::F1 + 5,
        Key::F7 => keycode::F1 + 6,
        Key::F8 => keycode::F1 + 7,
        Key::F9 => keycode::F1 + 8,
        Key::F10 => keycode::F1 + 9,
        Key::F11 => keycode::F1 + 10,
        Key::F12 => keycode::F1 + 11,
        // F13..=F24 用独立区间（0x140 起）：否则会与修饰键 40..=43 撞号。
        Key::F13 => keycode::F13,
        Key::F14 => keycode::F13 + 1,
        Key::F15 => keycode::F13 + 2,
        Key::F16 => keycode::F13 + 3,
        Key::F17 => keycode::F13 + 4,
        Key::F18 => keycode::F13 + 5,
        Key::F19 => keycode::F13 + 6,
        Key::F20 => keycode::F13 + 7,
        Key::F21 => keycode::F13 + 8,
        Key::F22 => keycode::F13 + 9,
        Key::F23 => keycode::F13 + 10,
        Key::F24 => keycode::F13 + 11,
        Key::A => keycode::LETTER_A,
        Key::B => keycode::LETTER_A + 1,
        Key::C => keycode::LETTER_A + 2,
        Key::D => keycode::LETTER_A + 3,
        Key::E => keycode::LETTER_A + 4,
        Key::F => keycode::LETTER_A + 5,
        Key::G => keycode::LETTER_A + 6,
        Key::H => keycode::LETTER_A + 7,
        Key::I => keycode::LETTER_A + 8,
        Key::J => keycode::LETTER_A + 9,
        Key::K => keycode::LETTER_A + 10,
        Key::L => keycode::LETTER_A + 11,
        Key::M => keycode::LETTER_A + 12,
        Key::N => keycode::LETTER_A + 13,
        Key::O => keycode::LETTER_A + 14,
        Key::P => keycode::LETTER_A + 15,
        Key::Q => keycode::LETTER_A + 16,
        Key::R => keycode::LETTER_A + 17,
        Key::S => keycode::LETTER_A + 18,
        Key::T => keycode::LETTER_A + 19,
        Key::U => keycode::LETTER_A + 20,
        Key::V => keycode::LETTER_A + 21,
        Key::W => keycode::LETTER_A + 22,
        Key::X => keycode::LETTER_A + 23,
        Key::Y => keycode::LETTER_A + 24,
        Key::Z => keycode::LETTER_A + 25,
        Key::Num0 => keycode::DIGIT_0,
        Key::Num1 | Key::Exclamationmark => keycode::DIGIT_0 + 1,
        Key::Num2 => keycode::DIGIT_0 + 2,
        Key::Num3 => keycode::DIGIT_0 + 3,
        Key::Num4 => keycode::DIGIT_0 + 4,
        Key::Num5 => keycode::DIGIT_0 + 5,
        Key::Num6 => keycode::DIGIT_0 + 6,
        Key::Num7 => keycode::DIGIT_0 + 7,
        Key::Num8 => keycode::DIGIT_0 + 8,
        Key::Num9 => keycode::DIGIT_0 + 9,
        Key::Minus => keycode::MINUS,
        Key::Equals | Key::Plus => keycode::EQUALS,
        Key::OpenBracket | Key::OpenCurlyBracket => keycode::OPEN_BRACKET,
        Key::CloseBracket | Key::CloseCurlyBracket => keycode::CLOSE_BRACKET,
        Key::Backslash | Key::Pipe => keycode::BACKSLASH,
        Key::Semicolon | Key::Colon => keycode::SEMICOLON,
        Key::Quote => keycode::QUOTE,
        Key::Backtick => keycode::BACKTICK,
        Key::Comma => keycode::COMMA,
        Key::Period => keycode::PERIOD,
        Key::Slash | Key::Questionmark => keycode::SLASH,
        _ => return None,
    })
}

/// F1..=F20 对应的 enigo 键（索引 = `code - keycode::F1` 或 `12 + code - keycode::F13`）。
///
/// F21..=F24 的 enigo 变体带 `#[cfg(any(windows, unix not macos))]`，不能放进这张全平台表，
/// 由 [`f_key_extended`] 按平台补。
const F_KEYS: [enigo::Key; 20] = [
    enigo::Key::F1,
    enigo::Key::F2,
    enigo::Key::F3,
    enigo::Key::F4,
    enigo::Key::F5,
    enigo::Key::F6,
    enigo::Key::F7,
    enigo::Key::F8,
    enigo::Key::F9,
    enigo::Key::F10,
    enigo::Key::F11,
    enigo::Key::F12,
    enigo::Key::F13,
    enigo::Key::F14,
    enigo::Key::F15,
    enigo::Key::F16,
    enigo::Key::F17,
    enigo::Key::F18,
    enigo::Key::F19,
    enigo::Key::F20,
];

/// F1..=F24 的 enigo 键；索引 0..=23 依次对应 F1..=F24。
fn f_key(index: u32) -> Option<enigo::Key> {
    F_KEYS
        .get(usize::try_from(index).ok()?)
        .copied()
        .or_else(|| f_key_extended(index))
}

/// F21..=F24（索引 20..=23）：Windows/Linux 有对应 enigo 变体。
#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
fn f_key_extended(index: u32) -> Option<enigo::Key> {
    Some(match index {
        20 => enigo::Key::F21,
        21 => enigo::Key::F22,
        22 => enigo::Key::F23,
        23 => enigo::Key::F24,
        _ => return None,
    })
}

/// F21..=F24：macOS 的 enigo 没有这些变体（键盘上也没有这些键），不注入。
#[cfg(not(any(target_os = "windows", all(unix, not(target_os = "macos")))))]
fn f_key_extended(_index: u32) -> Option<enigo::Key> {
    None
}

/// Insert 的 enigo 键：Windows/Linux 有专门变体，macOS 用 `Other(kVK_Help)`。
#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
pub(super) fn insert_key() -> enigo::Key {
    enigo::Key::Insert
}

/// macOS 的 enigo 没有 `Insert` 变体：`kVK_Help`（0x72）就是 Mac 键盘上 Insert 的等价键。
#[cfg(not(any(target_os = "windows", all(unix, not(target_os = "macos")))))]
pub(super) fn insert_key() -> enigo::Key {
    enigo::Key::Other(0x72)
}

/// 跨平台键码 → enigo 键；未知码返回 `None`（静默忽略）。
///
/// 可打印键（字母/数字/标点）返回 `enigo::Key::Other(raw)`，`raw` 是**目标平台的原生键值**
/// （见 [`printable_raw`]）。刻意**不用** `enigo::Key::A` 之类的字母变体：它们带
/// `#[cfg(target_os = "windows")]`，在 macOS 上编译不过。
#[must_use]
pub fn code_to_enigo(code: u32) -> Option<enigo::Key> {
    use enigo::Key;
    match code {
        keycode::ENTER => Some(Key::Return),
        keycode::TAB => Some(Key::Tab),
        keycode::BACKSPACE => Some(Key::Backspace),
        keycode::ESCAPE => Some(Key::Escape),
        keycode::DELETE => Some(Key::Delete),
        keycode::ARROW_LEFT => Some(Key::LeftArrow),
        keycode::ARROW_RIGHT => Some(Key::RightArrow),
        keycode::ARROW_UP => Some(Key::UpArrow),
        keycode::ARROW_DOWN => Some(Key::DownArrow),
        keycode::HOME => Some(Key::Home),
        keycode::END => Some(Key::End),
        keycode::PAGE_UP => Some(Key::PageUp),
        keycode::PAGE_DOWN => Some(Key::PageDown),
        keycode::SPACE => Some(Key::Space),
        keycode::INSERT => Some(insert_key()),
        keycode::CAPS_LOCK => Some(Key::CapsLock),
        keycode::CTRL => Some(Key::Control),
        keycode::SHIFT => Some(Key::Shift),
        keycode::ALT => Some(Key::Alt),
        keycode::META => Some(Key::Meta),
        _ => {
            // F1..=F12（20..=31）与 F13..=F24（0x140..=0x14B）是两段独立的连续区间。
            if (keycode::F1..=keycode::F1 + 11).contains(&code) {
                return f_key(code - keycode::F1);
            }
            if (keycode::F13..=keycode::F24).contains(&code) {
                return f_key(12 + (code - keycode::F13));
            }
            printable_raw(code).map(Key::Other)
        }
    }
}

/// 跨平台键码 → **Windows 虚拟键码（VK）**；未知码返回 `None`（静默忽略）。
///
/// 实例（`--instance`）用 `win-platform` 的 `SendInput` 注入，走的是 VK（`InjectStep::KeyVk`），
/// 而不是 `enigo` 的键枚举。这张表与 [`code_to_enigo`] 是同一套跨平台键码的两个后端，
/// 故放在一起、并各有单测（VK 值是手抄的常量，与 `windows-sys` 的常量同名同值）。
///
/// 可打印键也映射成 VK（而不是 `KEYEVENTF_UNICODE`）：VK 是**逻辑键**，由被控端的键盘布局
/// 与输入法决定最终字符。文本键（[`keycode::TEXT`]）不在表里：那是旧控制器的遗留路径。
#[cfg_attr(
    not(target_os = "windows"),
    allow(
        dead_code,
        reason = "只有 Windows 实例路径（remote::win_desktop）调用它"
    )
)]
#[must_use]
pub fn code_to_vk(code: u32) -> Option<u16> {
    /// `VK_*` 常量（手抄自 `windows-sys` 的 `Win32::UI::Input::KeyboardAndMouse`）。
    const VK_BACK: u16 = 0x08;
    const VK_TAB: u16 = 0x09;
    const VK_RETURN: u16 = 0x0D;
    const VK_SHIFT: u16 = 0x10;
    const VK_CONTROL: u16 = 0x11;
    const VK_MENU: u16 = 0x12; // Alt
    const VK_ESCAPE: u16 = 0x1B;
    const VK_SPACE: u16 = 0x20;
    const VK_PRIOR: u16 = 0x21; // PageUp
    const VK_NEXT: u16 = 0x22; // PageDown
    const VK_END: u16 = 0x23;
    const VK_HOME: u16 = 0x24;
    const VK_LEFT: u16 = 0x25;
    const VK_UP: u16 = 0x26;
    const VK_RIGHT: u16 = 0x27;
    const VK_DOWN: u16 = 0x28;
    const VK_INSERT: u16 = 0x2D;
    const VK_DELETE: u16 = 0x2E;
    const VK_CAPITAL: u16 = 0x14; // Caps Lock
    const VK_LWIN: u16 = 0x5B;
    const VK_F1: u16 = 0x70;
    const VK_F13: u16 = 0x7C;

    let vk = match code {
        keycode::ENTER => VK_RETURN,
        keycode::TAB => VK_TAB,
        keycode::BACKSPACE => VK_BACK,
        keycode::ESCAPE => VK_ESCAPE,
        keycode::DELETE => VK_DELETE,
        keycode::ARROW_LEFT => VK_LEFT,
        keycode::ARROW_RIGHT => VK_RIGHT,
        keycode::ARROW_UP => VK_UP,
        keycode::ARROW_DOWN => VK_DOWN,
        keycode::HOME => VK_HOME,
        keycode::END => VK_END,
        keycode::PAGE_UP => VK_PRIOR,
        keycode::PAGE_DOWN => VK_NEXT,
        keycode::SPACE => VK_SPACE,
        keycode::INSERT => VK_INSERT,
        keycode::CAPS_LOCK => VK_CAPITAL,
        keycode::CTRL => VK_CONTROL,
        keycode::SHIFT => VK_SHIFT,
        keycode::ALT => VK_MENU,
        keycode::META => VK_LWIN,
        _ => {
            // F1..=F12 是连续区间（`VK_F1..=VK_F12`），F13..=F24 是另一段（`VK_F13..=VK_F24`）。
            if (keycode::F1..=keycode::F1 + 11).contains(&code) {
                return Some(VK_F1 + u16::try_from(code - keycode::F1).ok()?);
            }
            if (keycode::F13..=keycode::F24).contains(&code) {
                return Some(VK_F13 + u16::try_from(code - keycode::F13).ok()?);
            }
            return printable_vk(code);
        }
    };
    Some(vk)
}

/// 可打印键码 → Windows VK（字母 `0x41+idx`、数字 `0x30+idx`，标点用 OEM 键的 VK）。
fn printable_vk(code: u32) -> Option<u16> {
    // 字母 A..=Z → VK_A(0x41)..=VK_Z(0x5A)。
    if (keycode::LETTER_A..=keycode::LETTER_Z).contains(&code) {
        return Some(0x41 + u16::try_from(code - keycode::LETTER_A).ok()?);
    }
    // 数字 0..=9 → VK_0(0x30)..=VK_9(0x39)。
    if (keycode::DIGIT_0..=keycode::DIGIT_9).contains(&code) {
        return Some(0x30 + u16::try_from(code - keycode::DIGIT_0).ok()?);
    }
    Some(match code {
        keycode::MINUS => 0xBD,         // VK_OEM_MINUS
        keycode::EQUALS => 0xBB,        // VK_OEM_PLUS
        keycode::OPEN_BRACKET => 0xDB,  // VK_OEM_4
        keycode::CLOSE_BRACKET => 0xDD, // VK_OEM_6
        keycode::BACKSLASH => 0xDC,     // VK_OEM_5
        keycode::SEMICOLON => 0xBA,     // VK_OEM_1
        keycode::QUOTE => 0xDE,         // VK_OEM_7
        keycode::BACKTICK => 0xC0,      // VK_OEM_3
        keycode::COMMA => 0xBC,         // VK_OEM_COMMA
        keycode::PERIOD => 0xBE,        // VK_OEM_PERIOD
        keycode::SLASH => 0xBF,         // VK_OEM_2
        _ => return None,
    })
}

/// 可打印键码 → **目标平台的原生键值**，供 `enigo::Key::Other` 使用。
///
/// `enigo::Key::Other(v)` 的语义按平台不同：Windows 是虚拟键码、macOS 是 `CGKeyCode`、
/// Linux 是 keysym。故这里按平台分派；不支持的平台返回 `None`（静默忽略）。
///
/// Windows 下直接复用 [`code_to_vk`]（实例路径与 enigo 路径共用同一张表）。
#[cfg(target_os = "windows")]
fn printable_raw(code: u32) -> Option<u32> {
    printable_vk(code).map(u32::from)
}

/// macOS：`CGKeyCode`（Carbon HIToolbox `Events.h` 的 `kVK_*`，手抄常量）。
#[cfg(target_os = "macos")]
fn printable_raw(code: u32) -> Option<u32> {
    // 字母 A..=Z。
    const LETTERS: [u32; 26] = [
        0,  // A
        11, // B
        8,  // C
        2,  // D
        14, // E
        3,  // F
        5,  // G
        4,  // H
        34, // I
        38, // J
        40, // K
        37, // L
        46, // M
        45, // N
        31, // O
        35, // P
        12, // Q
        15, // R
        1,  // S
        17, // T
        32, // U
        9,  // V
        13, // W
        7,  // X
        16, // Y
        6,  // Z
    ];
    // 数字 0..=9（主键盘行）。
    const DIGITS: [u32; 10] = [29, 18, 19, 20, 21, 23, 22, 26, 28, 25];

    if (keycode::LETTER_A..=keycode::LETTER_Z).contains(&code) {
        let offset = usize::try_from(code - keycode::LETTER_A).ok()?;
        return LETTERS.get(offset).copied();
    }
    if (keycode::DIGIT_0..=keycode::DIGIT_9).contains(&code) {
        let offset = usize::try_from(code - keycode::DIGIT_0).ok()?;
        return DIGITS.get(offset).copied();
    }
    Some(match code {
        keycode::MINUS => 27,
        keycode::EQUALS => 24,
        keycode::OPEN_BRACKET => 33,
        keycode::CLOSE_BRACKET => 30,
        keycode::BACKSLASH => 42,
        keycode::SEMICOLON => 41,
        keycode::QUOTE => 39,
        keycode::BACKTICK => 50,
        keycode::COMMA => 43,
        keycode::PERIOD => 47,
        keycode::SLASH => 44,
        _ => return None,
    })
}

/// Linux：keysym（ASCII 可打印字符的码点即其 keysym）。
#[cfg(all(unix, not(target_os = "macos")))]
fn printable_raw(code: u32) -> Option<u32> {
    if (keycode::LETTER_A..=keycode::LETTER_Z).contains(&code) {
        return Some(u32::from(b'a') + (code - keycode::LETTER_A));
    }
    if (keycode::DIGIT_0..=keycode::DIGIT_9).contains(&code) {
        return Some(u32::from(b'0') + (code - keycode::DIGIT_0));
    }
    Some(match code {
        keycode::MINUS => u32::from(b'-'),
        keycode::EQUALS => u32::from(b'='),
        keycode::OPEN_BRACKET => u32::from(b'['),
        keycode::CLOSE_BRACKET => u32::from(b']'),
        keycode::BACKSLASH => u32::from(b'\\'),
        keycode::SEMICOLON => u32::from(b';'),
        keycode::QUOTE => u32::from(b'\''),
        keycode::BACKTICK => u32::from(b'`'),
        keycode::COMMA => u32::from(b','),
        keycode::PERIOD => u32::from(b'.'),
        keycode::SLASH => u32::from(b'/'),
        _ => return None,
    })
}

/// 其它平台：没有可用的原生键值映射，静默忽略。
#[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
fn printable_raw(_code: u32) -> Option<u32> {
    None
}

// ── 输入门控 ─────────────────────────────────────────────────────────
//
// 控制器侧的鼠标/键盘事件来自**整窗**（`ui.input(..)` 不区分是哪个控件收到的），若不门控
// 就会把用户在工具条、剪贴板输入框、文件列表上的操作一并注入远端；而远端输入是**有状态**的
// （按下与抬起必须配对），所以又不能「只看指针在不在画面上」一刀切——那样移出画面后的抬起
// 会丢，远端会卡键。下面这个状态机把「是否转达」的判定独立出来，与 egui 运行时解耦，便于单测。

/// 修饰键位掩码 → 跨平台键码（顺序固定，便于边沿检测）。
const MODIFIER_CODES: [(u8, u32); 4] = [
    (modifier::ALT, keycode::ALT),
    (modifier::CTRL, keycode::CTRL),
    (modifier::SHIFT, keycode::SHIFT),
    (modifier::META, keycode::META),
];

/// 中键「点按」与「拖拽平移」的分界（逻辑点）：按下到抬起的位移不超过它，就当成一次中键点按。
///
/// 画面溢出滚动区时中键是**本地平移手势**（见 [`crate::remote::RemoteView::pan_anchor`]）。原地松手仍要
/// 把这次中键点击送给远端，否则「平移可用」就顺带废掉了远端的中键（浏览器自动滚动、CAD 等）。
pub(super) const PAN_CLICK_SLOP: f32 = 4.0;

/// 鼠标键顺序（下标与 `mouse_forwarded` 对应）。
const MOUSE_BUTTONS: [MouseButton; 3] =
    [MouseButton::Left, MouseButton::Right, MouseButton::Middle];

/// 组一个键盘 [`InputEvent`]（减少重复字面量）。
pub(super) fn key_event(
    code: u32,
    pressed: bool,
    text: Option<String>,
    modifiers: u8,
) -> InputEvent {
    InputEvent::Key(KeyEvent {
        code,
        pressed,
        text,
        modifiers,
    })
}

/// `MouseButton` → 数组下标（与 [`MOUSE_BUTTONS`] 对应）。
fn mouse_index(button: MouseButton) -> usize {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
    }
}

/// egui 的指针键 → 引擎鼠标键；只认 [`MOUSE_BUTTONS`] 里的三个，侧键（`Extra1`/`Extra2`）不转达。
pub(super) fn mouse_button_of(button: egui::PointerButton) -> Option<MouseButton> {
    match button {
        egui::PointerButton::Primary => Some(MouseButton::Left),
        egui::PointerButton::Secondary => Some(MouseButton::Right),
        egui::PointerButton::Middle => Some(MouseButton::Middle),
        egui::PointerButton::Extra1 | egui::PointerButton::Extra2 => None,
    }
}

/// 输入门控状态机（**只做「是否转达」的判定，不依赖 egui 运行时**，便于单测）。
///
/// # 为什么不能只用 `hovered()` 一把梭
///
/// 远端（被控端）的输入是**有状态**的：按下与抬起必须配对，否则会卡住一个按住不放的键或
/// 鼠标键。而 egui 的鼠标/键盘事件是**整窗**的（`ui.input(..)` 不分控件），所以两个方向
/// 要分开处理：
///
/// - **按下必须门控**：只有指针位于画面内（`pointer_in_image`）时才转达。否则点「中断会话」
///   按钮、在剪贴板/上传路径的输入框里打字、滚动文件列表，都会在最后悬停的远端坐标上凭空
///   注入一次操作；
/// - **抬起必须无条件转达**：只要这次按下**曾经**转达过，其抬起就必须发出去——哪怕指针已
///   移出画面、甚至移出窗口。否则远端会残留一个按下的键或鼠标键。
///
/// 为此这里跟踪「已转达按下、等待抬起」的集合（`*_forwarded`）；**鼠标键不做自己的边沿检测**，
/// 而是要求调用方直接喂「按下边沿」（见 [`Self::mouse_button`]）。键盘与修饰键同一门控：只有
/// 「本窗口有焦点」且「没有 egui 控件在吃键盘输入」时才转发按下，避免把用户在本地输入框里敲的
/// 字、Ctrl+C 之类同时注入远端。
#[derive(Debug, Default)]
pub struct InputGate {
    /// 已转达按下、尚未转达抬起的鼠标键（下标见 [`MOUSE_BUTTONS`]）。
    mouse_forwarded: [bool; 3],
    /// 已转达按下、尚未转达抬起的键（跨平台键码；`TEXT` 遗留路径没有配对抬起，不进此集合）。
    keys_forwarded: BTreeSet<u32>,
    /// 上一帧观察到的修饰键位掩码（边沿检测基线）。
    modifiers_seen: u8,
    /// 已转达按下的修饰键位掩码。
    modifiers_forwarded: u8,
}

impl InputGate {
    /// 鼠标按键门控。`pressed` 为**本帧是否发生「按下」边沿**（不是「当前是否按住」——
    /// egui 的 `i.events` 里每次都带一条独立的 `PointerButton{pressed:false}` 抬起事件，边沿由
    /// 调用方直接从事件流取，不要用 [`egui::PointerState::button_down`] 这类**电平**替代）；
    /// `pointer_in_image` 为按下那一刻指针是否位于画面内。返回要转达的按下/抬起事件，不转达时为
    /// `None`。语义见类型文档。
    ///
    /// **为什么必须是边沿而不是电平**：`button_down()` 是电平，而 egui 自己的文档就写着「a press
    /// can be shorter than one frame」——按下与抬起都落在两次 egui pass 之间的那次短按，在下一帧
    /// 读到的电平已经是 `false`，电平式边沿检测会把**整个点击**吞掉（而鼠标移动是读指针位置的
    /// 电平，照常工作，于是表现成「画面在动、悬停正常，就是点不动」）。更糟的是 `PointerState.down[]`
    /// 跨帧保持、只由按键事件改写：漏掉一次抬起事件会让电平**永久**停在按下，此后每一次按下都被当成
    /// 「无变化」丢掉。改成边沿后这两条都不复存在：事件流里有什么边沿就转达什么边沿。
    #[must_use]
    pub fn mouse_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
        pointer_in_image: bool,
    ) -> Option<InputEvent> {
        let idx = mouse_index(button);
        if pressed {
            // 按下：只有指针在画面上才转达。
            if !pointer_in_image {
                return None;
            }
            self.mouse_forwarded[idx] = true;
            Some(InputEvent::MouseButton {
                button,
                pressed: true,
            })
        } else if self.mouse_forwarded[idx] {
            // 抬起：这次按下曾转达过 → 无条件转达（哪怕指针已移出画面）。
            self.mouse_forwarded[idx] = false;
            Some(InputEvent::MouseButton {
                button,
                pressed: false,
            })
        } else {
            // 这次按下从未转达（当时指针在画面外）→ 不能凭空给远端发抬起。
            None
        }
    }

    /// 滚轮门控：只有指针位于画面内时才转达（避免在文件列表 / 输入框上滚动时误滚远端）。
    ///
    /// 参数单位是**行（齿）**，不是 egui 的「点」——两者差 `line_scroll_speed` 倍，
    /// 由 [`WheelAccumulator`] 负责换算，不要在这里重新解释。
    #[must_use]
    pub fn wheel(pointer_in_image: bool, dx: i32, dy: i32) -> Option<InputEvent> {
        if !pointer_in_image || (dx == 0 && dy == 0) {
            return None;
        }
        Some(InputEvent::Wheel { dx, dy })
    }

    /// 键门控。`code` 为跨平台键码（特殊键、修饰键与**可打印键**都走这里），`pressed` 由
    /// egui 事件直接给出（自带边沿）；`keyboard_enabled` = 本窗口有焦点且无控件在吃键盘输入。
    ///
    /// 与 [`Self::modifiers`] 的补偿路径对称：`keyboard_enabled == false` 时不再转发任何按下，
    /// 而是返回 [`Self::release_keys`] 的结果（回收所有「已转达按下」的键并清空状态）。这条路径
    /// 必不可少——窗口失焦时 egui **不会**合成 key-up（egui 0.31 的 `keys_down` 只由真实的
    /// `Event::Key` 清除，物理抬起交给了获得焦点的另一个应用），若不在此回收，被控端会一直保持
    /// 该键按下，直到用户再按一次并释放。
    ///
    /// **自动重复**：egui 把按住不放的键按 `repeat` 反复送来 `Event::Key{pressed:true}`，这里
    /// 就照原样再发一次「按下」。注入的 keydown 是否在远端触发自动重复取决于被控端前台程序的
    /// 输入处理（多数窗口程序按 keydown 事件重复，少数看的是按键状态），故不能在控制器侧把它
    /// 折成一条「按下」——那样两端都会失去自动重复。
    #[must_use]
    pub fn key(
        &mut self,
        code: u32,
        pressed: bool,
        keyboard_enabled: bool,
        modifiers: u8,
    ) -> Vec<InputEvent> {
        if !keyboard_enabled {
            return self.release_keys();
        }
        if pressed {
            self.keys_forwarded.insert(code);
            return vec![key_event(code, true, None, modifiers)];
        }
        if self.keys_forwarded.remove(&code) {
            // 抬起：曾转达过就无条件转达（与鼠标键同一条不变量）。
            return vec![key_event(code, false, None, modifiers)];
        }
        Vec::new()
    }

    /// 合成一次「修饰键 + 键」的**点按**（Ctrl/Cmd + C/X/V 用）。
    ///
    /// egui-winit 把 `Ctrl/Cmd+C/X/V`（Windows 还有 `Ctrl+Insert` / `Shift+Insert` /
    /// `Shift+Delete`）吞成 [`egui::Event::Copy`] / [`egui::Event::Cut`] / [`egui::Event::Paste`]，
    /// 不再是普通 `Event::Key`，故这里反过来合成点按发给远端——远端应用看到的是真实快捷键。
    ///
    /// 两条路径：修饰键**本帧已转达按下**（`modifiers_forwarded` 含 `mod_mask`）时只发键本身
    /// 的按下+抬起；否则临时补一对修饰键按下/抬起，把点按包在里面。后者是必需的：egui 的修饰键
    /// 边沿由 [`Self::modifiers`] 按「帧」推进，而 Copy/Cut/Paste 可能落在修饰键刚按下的那一帧
    /// （`modifiers()` 在同一帧里先跑，一般会补上，但失焦恢复、`keyboard_enabled` 翻转等边界下
    /// 未必），少了这一对，远端只会收到一个裸 `C`。
    ///
    /// 这些 `InputEvent` 的按下/抬起在本次调用内**配对发完**，故不进 `keys_forwarded` /
    /// `modifiers_forwarded`（不留下需要回收的状态）。
    #[must_use]
    pub fn shortcut_click(
        &mut self,
        code: u32,
        mod_mask: u8,
        mod_code: u32,
        modifiers: u8,
    ) -> Vec<InputEvent> {
        if self.modifiers_forwarded & mod_mask != 0 {
            return vec![
                key_event(code, true, None, modifiers),
                key_event(code, false, None, modifiers),
            ];
        }
        vec![
            key_event(mod_code, true, None, modifiers),
            key_event(code, true, None, modifiers),
            key_event(code, false, None, modifiers),
            key_event(mod_code, false, None, modifiers),
        ]
    }

    /// 修饰键门控。`bits` 为当前位掩码（[`egui_modifiers`] 的结果），`keyboard_enabled` 同键盘。
    /// 返回本帧需要转达的修饰键按下/抬起事件。
    #[must_use]
    pub fn modifiers(&mut self, bits: u8, keyboard_enabled: bool) -> Vec<InputEvent> {
        if !keyboard_enabled {
            // 门控关闭：把已转达按下的修饰键补发抬起，并把观察基线同步到当前物理状态——
            // 否则重新放行时会凭空产生一次「按下」边沿（远端会多按一个修饰键）。
            let out = self.release_modifiers();
            self.modifiers_seen = bits;
            return out;
        }
        let changed = bits ^ self.modifiers_seen;
        self.modifiers_seen = bits;
        let mut out = Vec::new();
        for (mask, code) in MODIFIER_CODES {
            if changed & mask != 0 {
                let pressed = bits & mask != 0;
                if pressed {
                    self.modifiers_forwarded |= mask;
                } else {
                    self.modifiers_forwarded &= !mask;
                }
                out.push(key_event(code, pressed, None, bits));
            }
        }
        out
    }

    /// 释放所有「已转达按下」的鼠标键 / 修饰键 / 键（补发抬起），并清空状态。
    ///
    /// 退出捕获（会话结束、切 Tab、切到非「完全控制」模式）时调用；返回的事件应投递给引擎——
    /// 会话已结束时 `send_input` 会静默丢弃，无副作用。
    #[must_use]
    pub fn release_all(&mut self) -> Vec<InputEvent> {
        let mut out = Vec::new();
        for (idx, button) in MOUSE_BUTTONS.iter().enumerate() {
            if self.mouse_forwarded[idx] {
                self.mouse_forwarded[idx] = false;
                out.push(InputEvent::MouseButton {
                    button: *button,
                    pressed: false,
                });
            }
        }
        out.extend(self.release_modifiers());
        out.extend(self.release_keys());
        // 观察基线一并清零：重新进入捕获时不因残留基线凭空产生边沿。
        self.modifiers_seen = 0;
        out
    }

    /// 回收所有「已转达按下」的键（补发抬起）并清空集合，返回事件列表。
    ///
    /// 与 [`Self::release_all`] 的区别：只动键盘、不动鼠标——键盘门控关闭（失焦 / 有控件在吃
    /// 键盘输入）但鼠标仍可能在使用时只回收键盘。**幂等**：状态清空后再调用返回空，故可每帧安全
    /// 调用而不重发抬起。修饰键不在此处处理，由 [`Self::modifiers`] 的补偿路径负责释放并同步基线。
    #[must_use]
    pub fn release_keys(&mut self) -> Vec<InputEvent> {
        std::mem::take(&mut self.keys_forwarded)
            .into_iter()
            .map(|code| key_event(code, false, None, 0))
            .collect()
    }

    /// 清空所有状态、**不**补发事件（会话已确定不可达、或纯 UI 复位时用）。
    pub fn reset(&mut self) {
        self.mouse_forwarded = [false; 3];
        self.keys_forwarded.clear();
        self.modifiers_seen = 0;
        self.modifiers_forwarded = 0;
    }

    /// 把已转达按下的修饰键补发抬起并清零，返回事件列表。
    fn release_modifiers(&mut self) -> Vec<InputEvent> {
        let mut out = Vec::new();
        for (mask, code) in MODIFIER_CODES {
            if self.modifiers_forwarded & mask != 0 {
                out.push(key_event(code, false, None, 0));
            }
        }
        self.modifiers_forwarded = 0;
        out
    }
}

/// egui `line_scroll_speed` 失效时（0 / 非有限值）的兜底换算：一行 = 40 点。
///
/// 40 是 egui 在原生 winit 下的默认值（`egui::Options::line_scroll_speed`）。
const FALLBACK_POINTS_PER_LINE: f32 = 40.0;

/// 滚轮换算：把 egui 的**点**位移折算成注入端要求的**行（齿）**，小数部分累积到下次。
///
/// 为什么需要它（2026-11-19 修「滚一下滑出去很远」）：egui 的 `raw_scroll_delta` 单位是
/// **点**，而 [`InputEvent::Wheel`] 的单位是**行**（注入端每行发 `WHEEL_DELTA` = 120 的
/// `mouseData`）。Windows 上鼠标滚轮一格是 `LineDelta(0, 1)`，egui 再乘
/// `line_scroll_speed`（原生默认 40）得到 **40 点**；此前把 40 直接当 40 行转发，远端一次
/// 就滚 40 格。这里以 egui 自己的 `line_scroll_speed` 为除数，于是**一格本地滚轮 = 一格远端
/// 滚轮**，与用户在本地控件里看到的滚动距离一致。
///
/// 触控板之类的 `PixelDelta` 来源给出的是零碎点数（每帧几个点），不足一行的部分留在
/// 累积器里，攒够一行才发——直接取整会让慢速小幅度滚动完全不动。反向滚动时丢弃旧余量，
/// 否则「往上滚一点再往下滚」的第一次会先补发之前的不足一行。
#[derive(Default)]
pub(super) struct WheelAccumulator {
    /// 横向 / 纵向尚未满一行的余量（单位：行）。
    x: f32,
    y: f32,
}

impl WheelAccumulator {
    /// 投入本帧的点位移（横向 / 纵向），返回已攒够的整行数（可能为 0）。`points_per_line`
    /// 取 `egui::Options::line_scroll_speed`。
    pub(super) fn push(
        &mut self,
        horizontal_points: f32,
        vertical_points: f32,
        points_per_line: f32,
    ) -> (i32, i32) {
        let per_line = if points_per_line.is_finite() && points_per_line >= 1.0 {
            points_per_line
        } else {
            FALLBACK_POINTS_PER_LINE
        };
        (
            take_whole_lines(&mut self.x, horizontal_points / per_line),
            take_whole_lines(&mut self.y, vertical_points / per_line),
        )
    }

    /// 清空余量（指针离开画面 / 会话结束）。
    pub(super) fn reset(&mut self) {
        self.x = 0.0;
        self.y = 0.0;
    }
}

/// 把 `lines`（可带小数）并入余量并取出整数行。
///
/// `trunc` 向零取整：正负两侧都只在「攒够一整行」时才发事件（+0.9 不发、−0.9 也不发），
/// 不会因为符号而出现半行抖动。
#[expect(
    clippy::cast_possible_truncation,
    reason = "滚轮行数是有界小整数；f32→i32 的转换在本平台是饱和的，不会 wrap"
)]
fn take_whole_lines(remainder: &mut f32, lines: f32) -> i32 {
    if !lines.is_finite() || lines == 0.0 {
        return 0;
    }
    if remainder.signum() != lines.signum() {
        // 反向：旧方向的余量作废（否则第一次反向会是「补偿上一次」的假滚动）。
        *remainder = 0.0;
    }
    *remainder += lines;
    let whole = remainder.trunc();
    *remainder -= whole;
    whole as i32
}

// ── 输入注入（enigo，三平台通用）────────────────────────────────────

/// 把 enigo 注入错误转成引擎错误（作为 `map_err` 的函数指针按值接收）。
#[expect(
    clippy::needless_pass_by_value,
    reason = "直接作为 map_err 的函数指针使用，按值接收更贴合签名"
)]
fn input_err(err: enigo::InputError) -> RemoteError {
    RemoteError::Platform(format!("输入注入失败: {err}"))
}

/// 基于 `enigo` 的输入注入目标。
///
/// `enigo::Enigo` 的所有方法都要 `&mut self`，故内部用 [`Mutex`] 包裹。构造时若权限不足
/// （如 macOS 未授予「辅助功能」），注入方法返回 [`RemoteError::Platform`]。
pub struct EnigoInput {
    /// 注入器；初始化失败时为 `None`（使用时给出明确错误）。
    inner: Mutex<Option<enigo::Enigo>>,
    /// 显示器编号 → 虚拟桌面原点缓存（`(id, x, y)`）。
    origins: Mutex<Vec<(u32, i32, i32)>>,
}

impl EnigoInput {
    /// 构造注入器（不弹系统授权框；权限由 UI 显式引导）。
    #[must_use]
    pub fn new() -> Self {
        let settings = enigo::Settings {
            open_prompt_to_get_permissions: false,
            ..enigo::Settings::default()
        };
        Self {
            inner: Mutex::new(enigo::Enigo::new(&settings).ok()),
            origins: Mutex::new(Vec::new()),
        }
    }

    /// 在注入器上执行一段操作；未初始化时返回明确错误。
    fn with_enigo<R>(
        &self,
        f: impl FnOnce(&mut enigo::Enigo) -> RemoteResult<R>,
    ) -> RemoteResult<R> {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let enigo = guard.as_mut().ok_or_else(|| {
            RemoteError::Platform("输入注入不可用（请授予辅助功能权限）".to_owned())
        })?;
        f(enigo)
    }

    /// 取指定显示器在虚拟桌面中的原点（缓存未命中时刷新一次）。
    fn origin_for(&self, display: u32) -> (i32, i32) {
        let mut origins = self.origins.lock().unwrap_or_else(PoisonError::into_inner);
        if !origins.iter().any(|(id, _, _)| *id == display) {
            *origins = query_origins();
        }
        origins
            .iter()
            .find(|(id, _, _)| *id == display)
            .map_or((0, 0), |(_, x, y)| (*x, *y))
    }
}

impl Default for EnigoInput {
    fn default() -> Self {
        Self::new()
    }
}

impl InputSink for EnigoInput {
    fn mouse_move(&self, x: i32, y: i32, display: u32) -> RemoteResult<()> {
        let (origin_x, origin_y) = self.origin_for(display);
        let (global_x, global_y) = (origin_x.saturating_add(x), origin_y.saturating_add(y));
        self.with_enigo(|enigo| {
            enigo
                .move_mouse(global_x, global_y, enigo::Coordinate::Abs)
                .map_err(input_err)
        })
    }

    fn mouse_button(&self, button: MouseButton, pressed: bool) -> RemoteResult<()> {
        let button = match button {
            MouseButton::Left => enigo::Button::Left,
            MouseButton::Right => enigo::Button::Right,
            MouseButton::Middle => enigo::Button::Middle,
        };
        let direction = if pressed {
            enigo::Direction::Press
        } else {
            enigo::Direction::Release
        };
        self.with_enigo(|enigo| enigo.button(button, direction).map_err(input_err))
    }

    fn wheel(&self, dx: i32, dy: i32) -> RemoteResult<()> {
        self.with_enigo(|enigo| {
            if dy != 0 {
                enigo.scroll(dy, enigo::Axis::Vertical).map_err(input_err)?;
            }
            if dx != 0 {
                enigo
                    .scroll(dx, enigo::Axis::Horizontal)
                    .map_err(input_err)?;
            }
            Ok(())
        })
    }

    fn key(&self, event: KeyEvent) -> RemoteResult<()> {
        // 键码事件（特殊键、修饰键、可打印键）：按按下/抬起方向注入（有配对事件）。
        // 可打印键经 `code_to_enigo` 变成目标平台的原生键值（VK/CGKeyCode/keysym），
        // 由**被控端**的键盘布局与输入法决定最终字符。
        if event.code != keycode::TEXT {
            if let Some(key) = super::code_to_enigo(event.code) {
                let direction = if event.pressed {
                    enigo::Direction::Press
                } else {
                    enigo::Direction::Release
                };
                return self.with_enigo(|enigo| enigo.key(key, direction).map_err(input_err));
            }
        }
        // 遗留路径：旧控制器把可打印字符放在 `text` 里（`TEXT` 语义）。它没有配对抬起，
        // 故按「点按」展开（按下+抬起）。新控制器不再发送，保留只为兼容。
        if let Some(text) = event.text.as_deref() {
            for ch in text.chars() {
                self.with_enigo(|enigo| {
                    enigo
                        .key(enigo::Key::Unicode(ch), enigo::Direction::Click)
                        .map_err(input_err)
                })?;
            }
        }
        Ok(())
    }

    fn lock_screen(&self) -> RemoteResult<()> {
        // 与输入注入无关，故刻意**不**走 `with_enigo`（注入器初始化失败时锁屏仍应可用）。
        lock_platform_screen()
    }
}
