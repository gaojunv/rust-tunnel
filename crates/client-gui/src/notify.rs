//! 系统通知封装（notify-rust，失败静默）。

/// 发送一条桌面通知；失败时仅 `debug!`，不影响主流程。
pub fn send(summary: &str, body: &str) {
    let r = notify_rust::Notification::new()
        .summary(summary)
        .body(body)
        .show();
    if let Err(e) = r {
        tracing::debug!("notify failed: {e}");
    }
}

/// 需要用户立刻注意的事件（接入请求待确认、自动重连放弃）：系统通知 + 短促提示音。
///
/// 提示音只是增强提醒，失败或平台不支持时静默忽略，绝不阻塞或影响主流程。
pub fn alert(summary: &str, body: &str) {
    send(summary, body);
    beep();
}

/// 尝试播放一声系统提示音。
#[cfg(target_os = "windows")]
fn beep() {
    // `MessageBeep` 在 windows-sys 里挂在 `Win32::System::Diagnostics::Debug`（对应 feature 已在
    // Cargo.toml 的 Windows 依赖里打开）；提示音类型常量仍在 `WindowsAndMessaging`。
    use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
    use windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONEXCLAMATION;
    // SAFETY: `MessageBeep` 无指针参数、只触发系统提示音；返回 0 表示无声音设备，忽略即可。
    let _ = unsafe { MessageBeep(MB_ICONEXCLAMATION) };
}

/// 其他平台不强制播放提示音（通知系统自身的提示音设置由用户掌控）。
#[cfg(not(target_os = "windows"))]
fn beep() {}
