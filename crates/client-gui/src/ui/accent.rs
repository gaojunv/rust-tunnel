//! 强调色来源：默认是固定品牌蓝青，可选跟随系统强调色。
//!
//! 系统强调色（Windows）读注册表：Win11 的强调色存放在
//! `HKCU\Software\Microsoft\Windows\DWM\AccentColor`，格式是 **ABGR** 的 DWORD（低字节是
//! R）。这里只取 RGB，alpha 统一忽略——窗口材质是实色，强调色不能带透明度。
//!
//! 另外提供 `RUST_TUNNEL_ACCENT=RRGGBB` 覆盖：截图评审时要能稳定复现某一种强调色，
//! 而改注册表既打扰用户、也不该由应用去做。它在两种来源下都优先（见
//! [`crate::ui::theme::accent_for`]）。
//!
//! **默认不读系统**（[`AccentSource::Brand`]）：系统色必须靠 `clamp_luminance` 硬钳到可读
//! 区间，被钳过的颜色往往「既不是用户选的，也不好看」；而固定品牌色是设计期算好的色阶，
//! `accent_dim` 染出来的选中态/图标砖/进度条不会随用户主题漂移（01 §2.1）。

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

use crate::prefs::AccentSource;

/// `ACCENT_SOURCE` 的编码：品牌蓝青。
const SOURCE_BRAND: u8 = 0;
/// `ACCENT_SOURCE` 的编码：跟随系统。
const SOURCE_SYSTEM: u8 = 1;

/// 当前强调色来源。`palette()` 每帧都要读，故用原子量（读是零成本的）。
static ACCENT_SOURCE: AtomicU8 = AtomicU8::new(SOURCE_BRAND);

/// 写入当前强调色来源：启动时（`run_app`）与设置页切换后（`apply_theme`）调用。
pub fn set_source(source: AccentSource) {
    let raw = match source {
        AccentSource::Brand => SOURCE_BRAND,
        AccentSource::System => SOURCE_SYSTEM,
    };
    ACCENT_SOURCE.store(raw, Ordering::Relaxed);
}

/// 当前强调色来源（默认品牌蓝青）。
#[must_use]
pub fn source() -> AccentSource {
    if ACCENT_SOURCE.load(Ordering::Relaxed) == SOURCE_SYSTEM {
        AccentSource::System
    } else {
        AccentSource::Brand
    }
}

/// 环境变量覆盖（`RUST_TUNNEL_ACCENT=RRGGBB`）。**不读系统**，只供截图评审复现。
pub fn env_accent_rgb() -> Option<[u8; 3]> {
    static ENV: OnceLock<Option<[u8; 3]>> = OnceLock::new();
    *ENV.get_or_init(|| {
        std::env::var("RUST_TUNNEL_ACCENT")
            .ok()
            .and_then(|v| parse_hex(&v))
    })
}

/// 系统强调色（RGB）。整个进程只探一次：注册表值在运行期变化极少，
/// 而 `palette()` 每帧都会被调用。仅在「跟随系统」来源下被读取。
pub fn system_accent_rgb() -> Option<[u8; 3]> {
    static CACHE: OnceLock<Option<[u8; 3]>> = OnceLock::new();
    *CACHE.get_or_init(|| env_accent_rgb().or_else(read_os_accent))
}

/// 解析 `RRGGBB`（允许带 `#`）。
fn parse_hex(text: &str) -> Option<[u8; 3]> {
    let text = text.trim().trim_start_matches('#');
    if text.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&text[0..2], 16).ok()?;
    let g = u8::from_str_radix(&text[2..4], 16).ok()?;
    let b = u8::from_str_radix(&text[4..6], 16).ok()?;
    Some([r, g, b])
}

#[cfg(target_os = "windows")]
fn read_os_accent() -> Option<[u8; 3]> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let subkey = wide("Software\\Microsoft\\Windows\\DWM");
    let value = wide("AccentColor");
    let mut data: u32 = 0;
    let mut size = u32::try_from(std::mem::size_of::<u32>()).ok()?;
    let mut kind: u32 = 0;
    // SAFETY: 所有指针都指向本函数栈上的有效存储；`size` 以字节为单位且与 `data` 匹配。
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::addr_of_mut!(kind),
            std::ptr::addr_of_mut!(data).cast(),
            std::ptr::addr_of_mut!(size),
        )
    };
    if status != 0 {
        return None;
    }
    // ABGR：低字节 R、其次 G、其次 B、高字节 A。
    Some([
        (data & 0xFF) as u8,
        ((data >> 8) & 0xFF) as u8,
        ((data >> 16) & 0xFF) as u8,
    ])
}

#[cfg(not(target_os = "windows"))]
fn read_os_accent() -> Option<[u8; 3]> {
    // macOS 的 controlAccentColor 需要 Objective-C 运行时；Linux 各桌面环境协议不一。
    // 两处都回退到 Fluent 蓝（见 `theme::accent_for`）。
    None
}

#[cfg(test)]
mod tests {
    use super::{parse_hex, source};
    use crate::prefs::AccentSource;

    /// 未显式切换时，强调色来源必须是品牌蓝青（旧配置升级后的默认观感）。
    #[test]
    fn source_defaults_to_brand() {
        assert_eq!(source(), AccentSource::Brand);
    }

    #[test]
    fn parses_rrggbb_with_or_without_hash() {
        assert_eq!(parse_hex("0067C0"), Some([0x00, 0x67, 0xC0]));
        assert_eq!(parse_hex("#60cdff"), Some([0x60, 0xCD, 0xFF]));
    }

    #[test]
    fn rejects_wrong_length_or_non_hex() {
        assert_eq!(parse_hex(""), None);
        assert_eq!(parse_hex("12345"), None);
        assert_eq!(parse_hex("GGGGGG"), None);
    }
}
