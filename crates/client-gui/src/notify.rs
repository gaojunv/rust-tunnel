//! 系统通知封装（notify-rust，失败静默）。
//!
//! # Windows 上为什么显式指定 `app_id` 并登记 AUMID
//!
//! `notify-rust` 在 Windows 上不传 `app_id` 时，会回落到
//! `Toast::POWERSHELL_APP_ID`（`…\WindowsPowerShell\v1.0\powershell.exe` 的
//! AppUserModelID）。它**不会**启动 PowerShell 进程，但 Windows 按这个 AUMID 给通知署名：
//! 弹窗和操作中心里显示「Windows PowerShell」+ PowerShell 图标，看起来像本程序调了
//! PowerShell。
//!
//! 这里改用自有 AUMID，并在首次发通知前把它登记到
//! `HKCU\Software\Classes\AppUserModelId\<APP_ID>`（未打包 Win32 应用发 toast 的官方做法，
//! 只需 `DisplayName` 与 `IconUri`）：通知来源显示为 `rust-tunnel` 和本程序图标。

/// 通知来源 AUMID（自己登记，避免落进 `notify-rust` 的 PowerShell 兜底）。
#[cfg(target_os = "windows")]
const APP_ID: &str = "RustTunnel.ClientGui";

/// 通知弹窗 / 操作中心里显示的来源名。
#[cfg(target_os = "windows")]
const APP_DISPLAY_NAME: &str = "rust-tunnel";

/// 通知图标：内嵌 128×128 PNG，首次发通知时落到 `%LOCALAPPDATA%\rust-tunnel\`。
///
/// AUMID 的 `IconUri` 只认文件路径（不能引用 exe 里的图标资源），所以需要落一份到磁盘。
#[cfg(target_os = "windows")]
const NOTIFY_ICON_PNG: &[u8] = include_bytes!("../icons/128x128.png");

/// 发送一条桌面通知；失败时仅 `debug!`，不影响主流程。
pub fn send(summary: &str, body: &str) {
    let mut notification = notify_rust::Notification::new();
    notification.summary(summary).body(body);
    #[cfg(target_os = "windows")]
    {
        ensure_windows_app_id();
        notification.app_id(APP_ID);
    }
    if let Err(e) = notification.show() {
        tracing::debug!("notify failed: {e}");
    }
}

/// 首次发送前登记自有 AUMID（进程内只做一次；失败只记 `debug!`，不挡通知）。
#[cfg(target_os = "windows")]
fn ensure_windows_app_id() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if let Err(err) = register_windows_app_id() {
            tracing::debug!("注册通知来源 AUMID 失败（通知可能仍显示旧来源）：{err}");
        }
    });
}

/// 写 `HKCU\Software\Classes\AppUserModelId\<APP_ID>`：`DisplayName` + `IconUri`。
#[cfg(target_os = "windows")]
fn register_windows_app_id() -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_WRITE,
        REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    /// 关 key 的守卫：任何提前返回都不会漏掉 `RegCloseKey`。
    struct KeyGuard(HKEY);

    impl Drop for KeyGuard {
        fn drop(&mut self) {
            // SAFETY: 句柄由 `RegCreateKeyExW` 成功返回，且只在这里关闭一次。
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    /// `&str` → NUL 结尾 UTF-16（Win32 W 版 API 的入参格式）。
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 往已打开的 key 写一个 `REG_SZ` 值（缓冲区含结尾 NUL，按字节计长度）。
    fn set_string(key: HKEY, name: &str, value: &str) -> Result<(), String> {
        let name_wide = wide(name);
        let value_wide = wide(value);
        let bytes = u32::try_from(value_wide.len() * size_of::<u16>())
            .map_err(|_| format!("注册表值 {name} 过长"))?;
        // SAFETY: key 是有效且已打开的句柄；两个缓冲都在本调用期间存活。
        let status = unsafe {
            RegSetValueExW(
                key,
                name_wide.as_ptr(),
                0,
                REG_SZ,
                value_wide.as_ptr().cast::<u8>(),
                bytes,
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(format!("RegSetValueExW({name}) 失败：Win32 错误 {status}"))
        }
    }

    let temp_dir = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("TEMP"))
        .map(std::path::PathBuf::from);
    let icon_path = temp_dir.and_then(|base| {
        let dir = base.join("rust-tunnel");
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join("notify-icon.png");
        std::fs::write(&path, NOTIFY_ICON_PNG).ok()?;
        Some(path.to_string_lossy().into_owned())
    });

    let subkey = wide(&format!(r"SOFTWARE\Classes\AppUserModelId\{APP_ID}"));
    let mut raw_key: HKEY = std::ptr::null_mut();
    // SAFETY: subkey 是 NUL 结尾宽字符串；`raw_key` 是栈上可写指针；其余可选入参按文档传 null。
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &raw mut raw_key,
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        return Err(format!("RegCreateKeyExW 失败：Win32 错误 {status}"));
    }
    let key = KeyGuard(raw_key);

    set_string(key.0, "DisplayName", APP_DISPLAY_NAME)?;
    // 背景色 0 = 透明/默认；没有自定义图标（写盘失败）时也仍能用显示名署名。
    set_string(key.0, "IconBackgroundColor", "0")?;
    if let Some(path) = icon_path {
        set_string(key.0, "IconUri", &path)?;
    }
    Ok(())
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
