//! macOS 全屏适配：把 eframe/egui 的 `ViewportCommand::Fullscreen` 翻译成 winit 的
//! 「简单全屏」（`WindowExtMacOS::set_simple_fullscreen`）。
//!
//! # 为什么不能走 AppKit 原生全屏
//!
//! 本应用 Info.plist 设置 `LSUIElement=true`（托盘常驻、不显示 Dock 图标，激活策略是
//! Accessory）。这类应用调 `NSWindow.toggleFullScreen:` 会**静默失败**：winit 内部已把
//! `fullscreen` 状态记成 `Some(Borderless)`，但窗口帧完全不动——egui 侧认为已在全屏
//!（隐藏顶栏、切到全屏 HUD），窗口却仍是原来的小窗，退出全屏也自然没有效果。
//! 实测同一窗口在常规应用里原生全屏正常，切到 Accessory 后失效。
//!
//! winit 的简单全屏不新建 Space：把窗口帧设为整块屏幕的 `screen.frame()`（连菜单栏 /
//! 程序坞区域一起盖住）、摘掉标题栏与红绿灯，并用 `set_borderless_game(true)` 让
//! AppKit 隐藏菜单栏与程序坞；退出时按保存的原始帧 / 样式 / presentation options 还原。
//! 对托盘应用同样生效，且不出现 Space 切换动画（远程会话窗口全屏更接近 Windows 全屏体验）。
//!
//! 状态同步：winit 的 `Window::fullscreen()` 只反映原生全屏；简单全屏在
//! `WindowExtMacOS::simple_fullscreen()` 里。这里在每帧 `update_viewport_info` 之后把
//! `ViewportInfo::fullscreen` 补成真实值，应用侧（`v.fullscreen` 同步、Esc/HUD 退出逻辑）
//! 与原生全屏语义完全一致。

use winit::window::Window;

/// 更新视口信息（macOS 上把简单全屏状态补进 `fullscreen`）。
pub fn update_viewport_info(
    info: &mut egui::ViewportInfo,
    egui_ctx: &egui::Context,
    window: &Window,
    is_init: bool,
) {
    egui_winit::update_viewport_info(info, egui_ctx, window, is_init);
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::WindowExtMacOS;
        if window.simple_fullscreen() {
            info.fullscreen = Some(true);
        }
    }
}

/// 处理视口命令前的预处理：在 macOS 上消费 `Fullscreen` 命令（改走简单全屏），
/// 其余命令原样留给 `egui_winit::process_viewport_commands`。
///
/// 不把简单全屏交给 `egui_winit::process_viewport_commands`：它在 macOS 上对
/// `Fullscreen` 调 `window.set_fullscreen(...)`（AppKit 原生全屏，Accessory 应用无效）。
pub fn filter_commands(
    commands: &mut Vec<egui::ViewportCommand>,
    info: &mut egui::ViewportInfo,
    window: &Window,
) {
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::WindowExtMacOS;
        let mut index = 0;
        while index < commands.len() {
            if let egui::ViewportCommand::Fullscreen(on) = commands[index] {
                // 先标记 borderless_game：进入简单全屏时 AppKit 直接隐藏菜单栏与程序坞
                //（否则它们会短暂盖在窗口上方，直到自动隐藏）。退出时 winit 恢复之前保存的
                // presentation options。
                window.set_borderless_game(true);
                window.set_simple_fullscreen(on);
                info.fullscreen = Some(window.simple_fullscreen());
                commands.remove(index);
            } else {
                index += 1;
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (commands, info, window);
}
