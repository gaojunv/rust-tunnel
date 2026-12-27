//! macOS 窗口激活策略随可见窗口切换。
//!
//! 本应用以 `LSUIElement=true`（Accessory 激活策略）常驻菜单栏，平时没有 Dock 图标。
//! 但 AppKit 原生全屏（`toggleFullScreen:`，即窗口左上角绿色按钮，也是
//! `ViewportCommand::Fullscreen` 走 winit `set_fullscreen` 的底层）在 Accessory 应用里会
//! **静默失败**：winit 记成已全屏，窗口帧却完全不动，绿色按钮也只退化成「zoom（＋）」
//! 而不进入全屏。
//!
//! 因此只要有 RustTunnel 的可见窗口（主窗口 / 远程会话窗口）就临时切到 `Regular`，窗口
//! 全部隐藏回托盘（只剩菜单栏图标）后再切回 `Accessory`：绿色按钮恢复系统标准全屏，
//! F11 / 顶栏全屏按钮与 Esc / HUD 退出由 AppKit 原生全屏完成（覆盖整屏、隐藏菜单栏与
//! 程序坞、独立 Space），主窗口也获得正常菜单栏。托盘卡片（`TRAY_CARD_TITLE`）不属于
//! 这里的「窗口」，不触发切换，避免点托盘时 Dock 图标闪现。

/// 每帧在主线程调用：按当前可见窗口同步激活策略。非 macOS 为空操作。
pub(crate) fn sync() {
    #[cfg(target_os = "macos")]
    macos::sync();
}

#[cfg(target_os = "macos")]
mod macos {
    use std::sync::atomic::{AtomicBool, Ordering};

    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};

    /// 主窗口 `NSWindow` 标题（eframe `run_native` 的 title）。
    const MAIN_WINDOW_TITLE: &str = "Rust Tunnel";

    /// 上次同步后的策略：true = Regular，false = Accessory。
    static REGULAR: AtomicBool = AtomicBool::new(false);

    pub(super) fn sync() {
        let Some(mtm) = MainThreadMarker::new() else {
            return; // AppKit 窗口操作只能在主线程
        };
        let app = NSApplication::sharedApplication(mtm);
        let windows = app.windows();
        let has_window = windows.iter().any(|w| {
            if !w.isVisible() && !w.isMiniaturized() {
                return false;
            }
            let title = w.title().to_string();
            title == MAIN_WINDOW_TITLE || title.starts_with(crate::backdrop::SESSION_TITLE_PREFIX)
        });
        if has_window == REGULAR.load(Ordering::Relaxed) {
            return;
        }
        REGULAR.store(has_window, Ordering::Relaxed);
        if has_window {
            app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
            app.activate();
        } else {
            app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        }
    }
}
