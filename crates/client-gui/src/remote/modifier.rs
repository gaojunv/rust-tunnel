//! 修饰键位掩码（与 `KeyEvent.modifiers` 对应）。

/// Alt / Option。
pub const ALT: u8 = 1 << 0;
/// Ctrl。
pub const CTRL: u8 = 1 << 1;
/// Shift。
pub const SHIFT: u8 = 1 << 2;
/// Meta / Cmd / Win。
pub const META: u8 = 1 << 3;
