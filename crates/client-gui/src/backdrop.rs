//! 远程会话窗口的系统级背景模糊：Windows DWM Acrylic / macOS NSVisualEffectView。
//!
//! # 为什么需要它
//!
//! 会话窗口 v5「浮光玻璃」顶栏（见 [`crate::ui::session_window`]）把顶栏底做成透明玻璃架：
//! 画面区之上留 54px，左右两枚半透明胶囊浮在上面。透明像素本身只是「没有像素」，要让它
//! 看起来像磨砂玻璃，必须由系统在窗口背后做真模糊：
//!
//! - **Windows 11（22H2+）**：`DWMWA_SYSTEMBACKDROP_TYPE = DWMSBT_TRANSIENTWINDOW`（Acrylic）；
//!   同时设 `DWMWA_USE_IMMERSIVE_DARK_MODE` 让底色调随深浅主题走、`DWMWA_WINDOW_CORNER_PREFERENCE`
//!   把无边框窗口的四角圆角要回来。Win10（该属性返回错误）回退到未公开的
//!   `SetWindowCompositionAttribute(ACCENT_ENABLE_ACRYLICBLURBEHIND)`（1803+ 可用）。
//! - **macOS**：给窗口内容视图垫一层 `NSVisualEffectView`（`BehindWindow` +
//!   `UnderWindowBackground`，Appearance 跟主题），放在内容视图最底层（`NSWindowBelow`），
//!   由上面的透明渲染层透出来。
//!
//! # 透明合成是否真的可用（[`real_alpha`]）
//!
//! 系统模糊只有在**交换链能输出逐像素 alpha** 时才看得见，这一条件平台不同：
//!
//! - **macOS**：Metal 交换链支持 `PostMultiplied`（egui-wgpu 自动选它并给 `CAMetalLayer`
//!   设 `opaque=false`）——顶栏透明区透出 `NSVisualEffectView`，`real_alpha = true`。
//! - **Windows**：wgpu 24 的 DX12 HWND 交换链只报 `Opaque`（DXGI 也要求带 alpha 的交换链必须
//!   走 `CreateSwapChainForComposition` + DirectComposition visual）。我们给 `vendor/wgpu-hal`
//!   打了补丁（组合类目标上报 `PreMultiplied` 并映射 `DXGI_ALPHA_MODE_PREMULTIPLIED`），并给
//!   `vendor/egui-wgpu` 打了补丁（每个窗口建 DirectComposition 视觉树、以 visual 为 surface
//!   目标）。`configure_for_renderer` 在 wgpu + DX12 时为 `true`：DWM 的 Acrylic 就从顶栏透明区
//!   透出来；跑 Glow 或显式选非 DX12 后端时为 `false`，顶栏退回主题自绘的「极光」玻璃底
//!   （[`crate::ui::theme::paint_glass_backdrop`]）。
//!
//! # 为什么按标题枚举窗口
//!
//! 会话窗口是 eframe 的 deferred viewport：窗口由 eframe 自己创建/销毁，视口回调只拿到
//! `egui::Context`（没有原生句柄），所以拿不到 `HWND` / `NSWindow`。但会话窗口的标题恒以
//! [`SESSION_TITLE_PREFIX`]（「远程控制」）开头，且与主窗口同属 UI 线程（Windows）/
//! 同一 `NSApplication`（macOS）——每帧按标题枚举当前进程的窗口、对命中的窗口幂等套用属性
//! 即可；命中集合与上次应用的主题都缓存在 [`cache::applied`]，稳态下不再调原生 API。
//!
//! 只在 Windows / macOS 实现；其它平台 [`sync`] 是空操作（Linux 没有统一的窗口背景模糊接口，
//! 顶栏透明区退化为窗口清屏色，胶囊本身仍是不透明深底可读）。

/// 会话窗口标题前缀：`session_window_title()` 恒以「远程控制」开头（主窗口叫「Rust Tunnel」）。
pub(crate) const SESSION_TITLE_PREFIX: &str = "远程控制";

/// 透明交换链是否真的能把 alpha 交给系统合成（= 顶栏透明区能透出系统模糊）。
///
/// - **macOS**：Metal 交换链支持 `PostMultiplied`（wgpu-hal metal 会给 `CAMetalLayer.setOpaque(false)`），
///   透明区透出 `NSVisualEffectView`——`true`。
/// - **Windows**：当前依赖链钉在 wgpu 24，DX12 的 HWND 交换链只报 `Opaque`
///   （`wgpu-hal` 24 把全部 `CompositeAlphaMode` 映射成 `DXGI_ALPHA_MODE_IGNORE`；DXGI 也要求
///   带 alpha 的交换链必须走 `CreateSwapChainForComposition` + DirectComposition visual，直到
///   wgpu 26+ 的 `DxgiFromVisual` 才开箱支持）。所以默认 `false`：顶栏由主题画一层
///   「极光」底（[`crate::ui::theme::paint_glass_backdrop`]），视觉与方案 A 一致；等依赖升级、
///   换用支持透明的合成路径后置 `true`，系统模糊（[`sync`] 里已写好的 DWM Acrylic）即可生效。
static REAL_ALPHA: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 启动时按「平台 + 本次渲染器」决定顶栏走真透明还是自绘极光底（须在创建视口之前调用）：
///
/// - macOS：wgpu/Metal 自带透明交换链 → 恒 `true`；
/// - Windows：`true` 需同时满足 `wgpu=true`（Glow 无 DComp 交换链）且后端仍是 DX12
///   （显式设了 `WGPU_BACKEND` 且不含 dx12 时为 `false`）；
/// - 其它平台：`false`。
pub fn configure_for_renderer(wgpu: bool) {
    let on = if cfg!(target_os = "macos") {
        true
    } else if cfg!(target_os = "windows") {
        wgpu && dx12_requested()
    } else {
        false
    };
    REAL_ALPHA.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// 显式 `WGPU_BACKEND` 是否仍包含 DX12（未设置时默认就是 DX12）。
#[cfg(target_os = "windows")]
fn dx12_requested() -> bool {
    std::env::var("WGPU_BACKEND")
        .ok()
        .is_none_or(|value| value.to_ascii_lowercase().contains("dx12"))
}

/// 非 Windows 无「显式后端」概念。
#[cfg(not(target_os = "windows"))]
fn dx12_requested() -> bool {
    true
}

/// 当前平台 / 渲染路径下，透明顶栏是否由系统合成（`true`）还是要自绘极光底（`false`）。
#[must_use]
pub fn real_alpha() -> bool {
    REAL_ALPHA.load(std::sync::atomic::Ordering::Relaxed)
}

/// 按标题前缀原生显隐本进程的顶层窗口（托盘卡片用；非 Windows 为空操作）。
///
/// 可在任意线程调用（托盘事件线程就是这么用的）：枚举按**进程**过滤而不是按线程——
/// 卡片窗口属于 UI 线程，`EnumThreadWindows(GetCurrentThreadId())` 在托盘线程里只会
/// 枚举出托盘线程自己的窗口（一个都没有），于是 `ShowWindow` 静默落空。
///
/// `place` 为 `Some([x, y])`（物理像素）时先 `SetWindowPos` 把窗口挪到落点再显示，
/// 避免在旧位置闪一帧；`show = true` 时还会尽量把窗口置前拿到焦点（失焦自动收起依赖它）。
#[cfg(target_os = "windows")]
pub(crate) fn show_titled_window(title_prefix: &str, show: bool, place: Option<[i32; 2]>) -> bool {
    windows_impl::show_titled(title_prefix, show, place);
    true
}

/// 非 Windows：没有 Win32 可用。
#[cfg(not(target_os = "windows"))]
pub(crate) fn show_titled_window(
    _title_prefix: &str,
    _show: bool,
    _place: Option<[i32; 2]>,
) -> bool {
    false
}

/// 给当前进程里所有远程会话窗口套上系统模糊背景；`dark` = 当前主题是否深色（底色调随主题）。
///
/// 幂等：已套用且主题没变的窗口跳过；句柄已消失的窗口从缓存里剔除。每帧调用开销可忽略
/// （Windows 枚举本线程窗口；macOS 遍历 `NSApp.windows`，通常 2–4 个）。
pub fn sync(dark: bool) {
    #[cfg(target_os = "windows")]
    windows_impl::sync(dark);
    #[cfg(target_os = "macos")]
    macos_impl::sync(dark);
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let _ = dark;
}

/// 已套用窗口的缓存（键 = `HWND` / `NSWindow` 地址，值 = 上次套用的 `dark`）。
#[cfg(any(target_os = "windows", target_os = "macos"))]
mod cache {
    use std::collections::HashMap;
    use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

    /// 取缓存锁（中毒时取回内部值：一次原生调用失败不该拖垮整个 UI）。
    pub(super) fn applied() -> MutexGuard<'static, HashMap<usize, bool>> {
        static APPLIED: OnceLock<Mutex<HashMap<usize, bool>>> = OnceLock::new();
        APPLIED
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::ffi::{c_void, OsString};
    use std::os::windows::ffi::OsStringExt;
    use std::ptr;

    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMSBT_TRANSIENTWINDOW, DWMWA_NCRENDERING_POLICY,
        DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
        DWMWCP_ROUND,
    };
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumThreadWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    };

    use super::{cache, SESSION_TITLE_PREFIX};

    /// `DwmSetWindowAttribute` 的 `pvAttribute` 只认 4 字节整数缓冲区。
    const ATTR_SIZE: u32 = 4;

    /// `DWMNCRP_DISABLED`（`DWMNCRENDERINGPOLICY`）：关掉 DWM 对非客户区的渲染。
    ///
    /// 不引用 `windows_sys::...::Dwm::DWMNCRP_DISABLED`：windows-sys 0.61 把它标成 `1`，
    /// 与 `DWMNCRP_ENABLED` 对调了；SDK 实际枚举是 `USEWINDOWSTYLE=0, ENABLED=1, DISABLED=2`。
    /// 实测只有 `2` 能抑制「最大化 → 还原后透明顶栏后面出现原生标题栏」（v0.39）。
    const DWMNCRP_DISABLED: i32 = 2;

    /// `SetWindowCompositionAttribute`（user32 未公开导出，Win10 1803+ Acrylic 回退用）。
    ///
    /// windows-sys 没有它的声明，这里按官方实现的 ABI 手工声明；`link(name = "user32")`
    /// 与其余 Win32 调用共用同一份导入表，不影响链接。
    #[repr(C)]
    struct AccentPolicy {
        state: i32,
        flags: i32,
        gradient_color: u32,
        animation_id: i32,
    }

    #[repr(C)]
    struct WindowCompositionAttribData {
        attrib: i32,
        pv_data: *mut c_void,
        cb_data: usize,
    }

    /// `WCA_ACCENT_POLICY`。
    const WCA_ACCENT_POLICY: i32 = 19;
    /// `ACCENT_ENABLE_ACRYLICBLURBEHIND`。
    const ACCENT_ENABLE_ACRYLICBLURBEHIND: i32 = 4;
    /// `ACCENT_FLAG_DRAW_ALL_BORDERS`。
    const ACCENT_FLAG_DRAW_ALL_BORDERS: i32 = 2;

    #[link(name = "user32")]
    unsafe extern "system" {
        /// 见 <https://learn.microsoft.com/windows/win32/api/dwmapi/nf-dwmapi-dwmgetwindowattribute>
        /// 同一份窗口合成属性表（未公开）。
        fn SetWindowCompositionAttribute(
            hwnd: HWND,
            data: *mut WindowCompositionAttribData,
        ) -> i32;
    }

    /// 本线程创建的、标题以「远程控制」开头的顶层窗口句柄（= 远程会话窗口）。
    struct Collector {
        hwnds: Vec<usize>,
    }

    /// `EnumThreadWindows` 回调：只收标题前缀匹配的窗口，返回 TRUE 继续枚举。
    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> i32 {
        // SAFETY: `lparam` 是 `sync()` 里 `&mut Collector` 的地址；回调在本次
        // `EnumThreadWindows` 的同步调用内、同一线程执行，指针有效且独占。
        let Some(collector) = (unsafe { (lparam as *mut Collector).as_mut() }) else {
            return 1;
        };
        // SAFETY: `hwnd` 由系统在枚举中给出，本次调用期间有效。
        let len = unsafe { GetWindowTextLengthW(hwnd) };
        if len > 0 {
            let capacity = usize::try_from(len).unwrap_or(0).saturating_add(1);
            let mut buf = vec![0_u16; capacity];
            // SAFETY: `buf` 可写、长度与 `capacity` 一致；`i32::try_from` 上限远大于窗口标题。
            let copied = unsafe {
                GetWindowTextW(
                    hwnd,
                    buf.as_mut_ptr(),
                    i32::try_from(buf.len()).unwrap_or(0),
                )
            };
            if copied > 0 {
                buf.truncate(usize::try_from(copied).unwrap_or(0));
                let title = OsString::from_wide(&buf).to_string_lossy().into_owned();
                if title.starts_with(SESSION_TITLE_PREFIX) {
                    collector.hwnds.push(hwnd.expose_provenance());
                }
            }
        }
        1
    }

    pub(super) fn sync(dark: bool) {
        let mut collector = Collector { hwnds: Vec::new() };
        let lparam = isize::try_from(ptr::from_mut(&mut collector).expose_provenance()).unwrap_or(0);
        // SAFETY: 回调 `collect` 只在本次同步调用内、当前线程运行；`collector` 活到调用返回。
        unsafe {
            EnumThreadWindows(GetCurrentThreadId(), Some(collect), lparam);
        }
        let mut applied = cache::applied();
        // 已销毁的会话窗口从缓存剔除（HWND 可能被后续新窗口复用，不能留旧记录）。
        applied.retain(|hwnd, _| collector.hwnds.contains(hwnd));
        for hwnd in &collector.hwnds {
            if applied.get(hwnd) == Some(&dark) {
                continue;
            }
            apply(*hwnd, dark);
            applied.insert(*hwnd, dark);
        }
    }

    /// 按标题前缀找到本进程的顶层窗口并原生显隐（托盘卡片用：隐藏的主窗口没有帧循环，
    /// egui 的 `Visible(true)` 命令发不出去，只能像 `TrayBridge::show` 那样走 Win32）。
    ///
    /// 调用方可能是托盘事件线程（卡片由托盘右键唤起），而窗口属于 UI 线程，所以必须用
    /// `EnumWindows` + 进程号过滤，不能用 `EnumThreadWindows(GetCurrentThreadId())`。
    pub(super) fn show_titled(title_prefix: &str, show: bool, place: Option<[i32; 2]>) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            EnumWindows, SetWindowPos, ShowWindow, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
            SW_HIDE, SW_SHOW,
        };
        #[derive(Clone)]
        struct Find {
            prefix: String,
            found: Vec<usize>,
        }
        unsafe extern "system" fn pick(hwnd: HWND, lparam: LPARAM) -> i32 {
            // SAFETY: 同 `collect`：回调在本次枚举内运行，指针有效且独占。
            let Some(find) = (unsafe { (lparam as *mut Find).as_mut() }) else {
                return 1;
            };
            // 只收本进程的窗口（EnumWindows 是整桌面的顶层窗口）。
            let mut pid: u32 = 0;
            // SAFETY: hwnd 由系统在枚举中给出；pid 是本地可写变量。
            unsafe {
                GetWindowThreadProcessId(hwnd, ptr::from_mut(&mut pid));
            }
            if pid != std::process::id() {
                return 1;
            }
            // SAFETY: hwnd 由系统在枚举中给出。
            let len = unsafe { GetWindowTextLengthW(hwnd) };
            if len > 0 {
                let capacity = usize::try_from(len).unwrap_or(0).saturating_add(1);
                let mut buf = vec![0_u16; capacity];
                // SAFETY: buf 可写、长度与 capacity 一致。
                let copied = unsafe {
                    GetWindowTextW(hwnd, buf.as_mut_ptr(), i32::try_from(buf.len()).unwrap_or(0))
                };
                if copied > 0 {
                    buf.truncate(usize::try_from(copied).unwrap_or(0));
                    let title = OsString::from_wide(&buf).to_string_lossy().into_owned();
                    if title.starts_with(&find.prefix) {
                        find.found.push(hwnd.expose_provenance());
                    }
                }
            }
            1
        }
        let mut find = Find {
            prefix: title_prefix.to_owned(),
            found: Vec::new(),
        };
        let lparam = isize::try_from(ptr::from_mut(&mut find).expose_provenance()).unwrap_or(0);
        // SAFETY: 回调只在本次同步调用内运行，find 活到返回。
        unsafe {
            EnumWindows(Some(pick), lparam);
        }
        for hwnd_key in find.found {
            let hwnd = ptr::with_exposed_provenance_mut::<c_void>(hwnd_key);
            // SAFETY: hwnd 来自本次枚举、属于本进程存活的顶层窗口；只做显隐、摆位与置前。
            unsafe {
                if show {
                    if let Some([x, y]) = place {
                        SetWindowPos(
                            hwnd,
                            ptr::null_mut(),
                            x,
                            y,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOZORDER | SWP_SHOWWINDOW,
                        );
                    }
                    ShowWindow(hwnd, SW_SHOW);
                    focus_window(hwnd);
                } else {
                    ShowWindow(hwnd, SW_HIDE);
                }
            }
        }
    }

    /// 尽量把窗口带到前台（跨线程调用时直接 `SetForegroundWindow` 常被前台锁拒绝：
    /// 临时附加到当前前台线程的输入队列再试一次，与 `tray_worker::native::show` 同一招）。
    unsafe fn focus_window(hwnd: HWND) {
        use windows_sys::Win32::System::Threading::AttachThreadInput;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, SetForegroundWindow,
        };
        // SAFETY: hwnd 是本进程存活的顶层窗口；其余都是查询类调用。
        unsafe {
            if SetForegroundWindow(hwnd) != 0 {
                return;
            }
            let foreground = GetForegroundWindow();
            if !foreground.is_null() {
                let foreground_thread = GetWindowThreadProcessId(foreground, ptr::null_mut());
                let self_thread = GetCurrentThreadId();
                if foreground_thread != 0 && foreground_thread != self_thread {
                    AttachThreadInput(self_thread, foreground_thread, 1);
                    SetForegroundWindow(hwnd);
                    BringWindowToTop(hwnd);
                    AttachThreadInput(self_thread, foreground_thread, 0);
                }
            }
        }
    }

    /// 把属性写进窗口；`DWM_SYSTEMBACKDROP_TYPE` 失败（Win10 / 早期 Win11）时回退到
    /// `SetWindowCompositionAttribute` 的 Acrylic。
    fn apply(hwnd_key: usize, dark: bool) {
        let hwnd = ptr::with_exposed_provenance_mut::<c_void>(hwnd_key);
        let corner: i32 = DWMWCP_ROUND;
        let dark_mode: i32 = i32::from(dark);
        let backdrop: i32 = DWMSBT_TRANSIENTWINDOW;
        // SAFETY: `hwnd` 是本次枚举得到的、当前线程存活的顶层窗口句柄；三个属性都是 4 字节
        // 整数、在本调用期间存活；无边框 + 透明（winit `with_transparent`）窗口接受这些属性。
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                u32::try_from(DWMWA_WINDOW_CORNER_PREFERENCE).unwrap_or(33),
                ptr::from_ref(&corner).cast(),
                ATTR_SIZE,
            );
            // 关掉 DWM 对非客户区的渲染：我们这个无边框窗口在最大化 → 还原时会把 `WS_CAPTION`
            // 样式位补回（缩放的不可见边框 / Aero Snap 需要），DWM 借机把一条 Windows 原生标题栏
            // 画进透明顶栏后面并长期残留（直到窗口隐藏重显）。关掉后透出 Acrylic 的顶部不再
            // 出现原生标题栏；Acrylic 底、`DWMWCP_ROUND` 圆角与逐像素透明都不受影响（实测）。
            let _ = DwmSetWindowAttribute(
                hwnd,
                u32::try_from(DWMWA_NCRENDERING_POLICY).unwrap_or(2),
                ptr::from_ref(&DWMNCRP_DISABLED).cast(),
                ATTR_SIZE,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                u32::try_from(DWMWA_USE_IMMERSIVE_DARK_MODE).unwrap_or(20),
                ptr::from_ref(&dark_mode).cast(),
                ATTR_SIZE,
            );
            let hr = DwmSetWindowAttribute(
                hwnd,
                u32::try_from(DWMWA_SYSTEMBACKDROP_TYPE).unwrap_or(38),
                ptr::from_ref(&backdrop).cast(),
                ATTR_SIZE,
            );
            if hr < 0 {
                composition_acrylic(hwnd, dark);
            }
        }
    }

    /// Win10 1803+ 的 Acrylic 回退（`ACCENT_ENABLE_ACRYLICBLURBEHIND`）。
    fn composition_acrylic(hwnd: HWND, dark: bool) {
        // 0xAABBGGRR：深色藏蓝底（18,22,32）/ 浅色乳白底（242,246,250），α 0.70。
        let gradient_color: u32 = if dark { 0xB3_20_16_12 } else { 0xB3_FA_F6_F2 };
        let mut policy = AccentPolicy {
            state: ACCENT_ENABLE_ACRYLICBLURBEHIND,
            flags: ACCENT_FLAG_DRAW_ALL_BORDERS,
            gradient_color,
            animation_id: 0,
        };
        let mut data = WindowCompositionAttribData {
            attrib: WCA_ACCENT_POLICY,
            pv_data: ptr::from_mut(&mut policy).cast(),
            cb_data: std::mem::size_of::<AccentPolicy>(),
        };
        // SAFETY: `hwnd` 存活；`data` 指向的 `policy` 在本调用期间有效，`cb_data` 与结构体
        // 大小一致；这是该 API 的标准调用形态（失败无副作用，返回值仅用于诊断）。
        unsafe {
            let _ = SetWindowCompositionAttribute(hwnd, ptr::from_mut(&mut data));
        }
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
        NSAutoresizingMaskOptions, NSApplication, NSVisualEffectBlendingMode, NSVisualEffectMaterial,
        NSVisualEffectState, NSVisualEffectView, NSWindow, NSWindowOrderingMode,
    };
    use objc2::runtime::NSObjectProtocol;
    use objc2::ClassType;
    use objc2_foundation::MainThreadMarker;

    use super::{cache, SESSION_TITLE_PREFIX};

    pub(super) fn sync(dark: bool) {
        let Some(mtm) = MainThreadMarker::new() else {
            return; // AppKit 视图操作只在主线程；非主线程调用直接跳过
        };
        let app = NSApplication::sharedApplication(mtm);
        let windows = app.windows();
        let mut applied = cache::applied();
        let mut alive: Vec<usize> = Vec::with_capacity(windows.count());
        for window in windows.iter() {
            if !window.title().to_string().starts_with(SESSION_TITLE_PREFIX) {
                continue;
            }
            let key = std::ptr::from_ref(&*window).expose_provenance();
            alive.push(key);
            if applied.get(&key) == Some(&dark) {
                continue;
            }
            install(&window, dark, mtm);
            applied.insert(key, dark);
        }
        applied.retain(|key, _| alive.contains(key));
    }

    /// 在内容视图**下方**垫一扇 `NSVisualEffectView`（`BehindWindow` = 模糊窗口背后的桌面）。
    ///
    /// 挂载位置很关键：wgpu 在 macOS 上把 `CAMetalLayer` 挂到内容视图的图层树上，而 Core
    /// Animation 里**子视图的图层永远盖在父视图自身图层之上**——早先把它加为内容视图的子视图，
    /// 等于整窗盖了一层磨砂板，远程窗口看起来一片空白。因此这里挂到内容视图的 `superview`
    ///（`NSThemeFrame`）上，并以 `NSWindowOrderingMode::Below` 排在内容视图之下：模糊层是
    /// 同级兄弟图层、位于透明交换链后方，egui 画的不透明区域照常盖住它，只有顶栏透明区透出模糊。
    ///
    /// 先摘掉旧的（主题切换会重建：深色 `HUDWindow` / 浅色 `UnderWindowBackground` 的
    /// 材质与 Appearance 都要换），再挂新的。
    fn install(window: &NSWindow, dark: bool, mtm: MainThreadMarker) {
        let Some(content) = window.contentView() else {
            return;
        };
        // SAFETY: `mtm` 保证当前在主线程；`content` 是窗口当前有效的内容视图。
        let Some(superview) = (unsafe { content.superview() }) else {
            return;
        };
        // 清理旧层：既查 superview（正常路径），也清一遍 content 的子视图（防御同进程内
        // 旧实现挂进去的残留）。
        for view in superview.subviews().iter() {
            if view.isKindOfClass(NSVisualEffectView::class()) {
                view.removeFromSuperview();
            }
        }
        for view in content.subviews().iter() {
            if view.isKindOfClass(NSVisualEffectView::class()) {
                view.removeFromSuperview();
            }
        }
        let Some(appearance) = NSAppearance::appearanceNamed(if dark {
            // SAFETY: AppKit 常量，进程生命周期有效。
            unsafe { NSAppearanceNameDarkAqua }
        } else {
            // SAFETY: 同上。
            unsafe { NSAppearanceNameAqua }
        }) else {
            return;
        };
        let fx = NSVisualEffectView::new(mtm);
        // 与内容视图同框（都在 superview 坐标系），随窗口尺寸联动。
        fx.setFrame(content.frame());
        fx.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
        fx.setMaterial(NSVisualEffectMaterial::UnderWindowBackground);
        fx.setState(NSVisualEffectState::Active);
        fx.setAppearance(Some(&appearance));
        fx.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        // Below + 相对 content：插在内容视图正下方，绝不遮挡 Metal 渲染层。
        superview.addSubview_positioned_relativeTo(&fx, NSWindowOrderingMode::Below, Some(&content));
    }
}

#[cfg(test)]
mod tests {
    use super::{configure_for_renderer, dx12_requested, real_alpha};

    #[test]
    fn configure_for_renderer_maps_platform_and_backend() {
        configure_for_renderer(true);
        if cfg!(target_os = "macos") {
            assert!(real_alpha());
        } else if cfg!(target_os = "windows") {
            assert_eq!(real_alpha(), dx12_requested());
        } else {
            assert!(!real_alpha());
        }
        configure_for_renderer(false);
        assert_eq!(real_alpha(), cfg!(target_os = "macos"));
    }
}
