//! Windows 无边框窗口的最大化边界修复（`WM_GETMINMAXINFO` + `WM_WINDOWPOSCHANGING`）。
//!
//! # 为什么需要它
//!
//! winit 0.30 对 `decorations(false)` 的顶层窗口仍保留 `WS_CAPTION / WS_BORDER / WS_SIZEBOX`
//! 样式（它只在 `WM_NCCALCSIZE` 里把客户区改回 `rcWork`，让无边框窗口看起来没有标题栏）。
//! 但系统默认的 `WM_GETMINMAXINFO` 会按那些**不可见边框**算 `ptMaxPosition / ptMaxSize`，
//! 于是最大化后**外框**比工作区大一圈：200% DPI 实测 `(-13,-13)-(3853,2077)` vs 工作区
//! `(0,0)-(3840,2064)`——上下左右各溢出 13px，盖到任务栏 / 屏幕边缘（主窗口与会话窗口都中招）。
//!
//! # 做法（缺一不可）
//!
//! 1. **`WM_GETMINMAXINFO`**：先让 winit 处理（它只改 `ptMinTrackSize / ptMaxTrackSize`），再把
//!    `ptMaxPosition / ptMaxSize` 设成当前监视器的**工作区**（`rcWork`）。
//! 2. **`WM_WINDOWPOSCHANGING`**：最大化时（`IsZoomed`）把这次位置/大小请求改写成工作区矩形。
//! 3. **`WM_NCCALCSIZE`**：winit 会把客户区设成 `rcWork`，系统随后按「客户区 + 不可见边框」
//!    （`WS_CAPTION / WS_BORDER / WS_SIZEBOX` 的 13px @200%）把外框撑大——所以要在 winit 处理
//!    **之后**把这三个样式位临时摘掉：外框 = 客户区 = `rcWork`（实测 `(0,0)-(3840,2064)`）。
//! 4. **还原补样式 / 拖拽还原**：
//!    - `WM_SIZE` 里若发现未最大化却少了那几个样式位，**延后**（`PostMessage` 自定消息
//!      `WM_APP_RESTORE_FRAME`）补回并 `SWP_FRAMECHANGED`（`Win+↓`、任务栏还原等系统途径不
//!      经过 winit 的 `set_window_flags`，不会自己重设）。延后是为了不在 `WM_SIZE` 里重入
//!      `SetWindowPos`（会嵌套一轮 WM_SIZE / WM_NCCALCSIZE）。
//!      配套：最大化 → 还原的过渡途中把 `WS_CAPTION` 补回时，DWM 的非客户区渲染会把一条
//!      Windows 原生标题栏画进透明顶栏后面并长期残留（直到隐藏重显窗口）。`backdrop` 给会话
//!      窗口设了 `DWMWA_NCRENDERING_POLICY = DWMNCRP_DISABLED`（关掉 DWM 的原生标题栏绘制），
//!      从根上抑制该现象；本模块负责把窗口样式位本身补全（缩放边框 / Aero Snap 仍可用）。
//!    - 最大化时摘过样式后系统的「拖出最大化自动还原」不再触发，因此 `WM_NCLBUTTONDOWN /
//!      HTCAPTION`（winit `drag_window` 的入口）在最大化时由本模块先 `SW_RESTORE` 并按光标在
//!      工作区里的相对比例摆好窗口，再让原窗口过程启动系统模态移动循环——拖动照常还原并移动。
//! 5. **无边框全屏**（`F11` / 顶栏全屏按钮 → winit `set_fullscreen(Borderless)`）：winit 把
//!    `WS_OVERLAPPEDWINDOW` 整组摘掉（含 `WS_SYSMENU / WS_MINIMIZEBOX / WS_MAXIMIZEBOX`，
//!    见 `FULLSCREEN_MARKER_BITS`）并把窗口摆到整块监视器。这种窗口**不能**被当成「最大化」：
//!    - 不能补回 `FRAME_STYLE_BITS`（补了就变回带 `WS_CAPTION` 的普通窗口，shell 不再把它当
//!      全屏窗口，任务栏会留在最上层 / 盖在底部）；
//!    - 不能钳到工作区：从**最大化**直接进全屏时窗口仍带 `WS_MAXIMIZE`（`IsZoomed == true`），
//!      若照旧把 `WINDOWPOS` 改写成 `rcWork`，全屏窗口只铺到工作区，底部任务栏原样露在外面。
//!
//! 之后 `GetWindowRect == rcWork` 且客户区 == 整窗 == `rcWork`：既没有 13px 溢出（不盖
//! 任务栏 / 屏幕边缘），也不会在最大化时留缝；全屏时窗口 = 整块监视器（盖住任务栏）。
//!
//! 用 `SetWindowSubclass`（comctl32，随系统常驻，不需要手动卸载 DLL）挂到本线程的顶层窗口上：
//! - 会话窗口在事件循环里动态创建 / 销毁：`GuiApp::update` 每帧枚举本线程的 winit 窗口类
//!   （`"Window Class"`），用本模块自己的已挂集合判重后挂上；新窗口下一帧自动生效，已挂过的零开销；
//! - 子类化失败只警告一次（`AtomicBool`），不每帧刷日志。
//!
//! # 为什么不用 `GetWindowSubclass` 判重
//!
//! 系统目录 `comctl32.dll`（v5.82，无 Common Controls v6 清单时加载的那份）**不导出**
//! `GetWindowSubclass`——静态导入它会让整个进程在加载器阶段就失败（0xC0000139 入口点找不到）。
//! 因此判重改用进程内的 `HOOKED` 表（窗口都在 UI 线程上创建与销毁，单锁足够）。
//!
//! 非 Windows 平台是空实现：保留同名函数让 `main.rs` 不必到处写 `cfg`。

#[cfg(not(target_os = "windows"))]
pub(crate) fn ensure_maximize_bounds() {}

#[cfg(target_os = "windows")]
pub(crate) fn ensure_maximize_bounds() {
    imp::ensure();
}

#[cfg(target_os = "windows")]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, PoisonError};

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumThreadWindows, GetClassNameW, GetCursorPos, GetWindowLongW, GetWindowRect, IsZoomed,
        PostMessageW, SetWindowLongW, SetWindowPos, ShowWindow, GWL_STYLE, HTCAPTION, MINMAXINFO,
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER,
        SW_RESTORE, WINDOWPOS, WM_APP, WM_GETMINMAXINFO, WM_NCCALCSIZE, WM_NCDESTROY,
        WM_NCLBUTTONDOWN, WM_SIZE, WM_WINDOWPOSCHANGING, WS_BORDER, WS_CAPTION, WS_MAXIMIZE,
        WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_SIZEBOX, WS_SYSMENU,
    };

    /// 无边框窗口保留的「边框样式位」：系统按它们算不可见边框（最大化溢出 13px 的根源）。
    /// 最大化期间临时摘掉，还原时补回（拖动缩放 / Aero Snap 需要它们）。
    const FRAME_STYLE_BITS: u32 = WS_CAPTION | WS_BORDER | WS_SIZEBOX;

    /// 区分「无边框全屏」与「普通 / 最大化」：winit 进全屏时把 `WS_OVERLAPPEDWINDOW` 整组
    /// 摘掉（`WS_SYSMENU / WS_MINIMIZEBOX / WS_MAXIMIZEBOX` 都没了）；最大化期间本模块只摘
    /// `FRAME_STYLE_BITS`，这三位仍在。全屏窗口不能被补回边框样式、也不能被最大化钳制改写。
    const FULLSCREEN_MARKER_BITS: u32 = WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX;

    /// 自定的「延后补回边框样式」消息（`WM_APP + n`）。见模块文档第 4 条。
    const WM_APP_RESTORE_FRAME: u32 = WM_APP + 0x5254;

    /// 子类化 ID（本模块只做一件事；任意非零常量，只用于区分同一窗口上的其它子类）。
    const SUBCLASS_ID: usize = 0x5254_0001;
    /// winit 0.30 的顶层窗口类名（`platform_impl/windows/mod.rs` 注册的类）。
    const WINDOW_CLASS: &str = "Window Class";

    /// 已挂上子类过程的窗口（hwnd 数值）。为什么不用 `GetWindowSubclass`：见模块文档。
    static HOOKED: Mutex<Vec<usize>> = Mutex::new(Vec::new());

    /// 给当前线程尚未挂过的 winit 顶层窗口挂上最大化边界子类（幂等，每帧可调）。
    pub(super) fn ensure() {
        // SAFETY: `EnumThreadWindows` 只枚举本线程的顶层窗口；回调同步执行、不保存任何指针。
        unsafe {
            EnumThreadWindows(GetCurrentThreadId(), Some(enum_proc), 0);
        }
    }

    /// 枚举回调：只处理 winit 窗口类，未挂过才 `SetWindowSubclass`。
    unsafe extern "system" fn enum_proc(hwnd: HWND, _lparam: LPARAM) -> i32 {
        // SAFETY: hwnd 由系统枚举给出、在回调期间有效；缓冲区长度与传参一致。
        let mut class_buf = [0_u16; 64];
        let len = unsafe { GetClassNameW(hwnd, class_buf.as_mut_ptr(), 64) };
        if len <= 0 {
            return 1;
        }
        let Ok(len) = usize::try_from(len) else {
            return 1;
        };
        if len > class_buf.len() {
            return 1;
        }
        // 托盘隐藏窗口 / 对话框 / IME 等其它窗口不该被改最大化边界。
        if String::from_utf16_lossy(&class_buf[..len]) != WINDOW_CLASS {
            return 1;
        }
        // 已经挂过（正常路径每帧都会到这一步）：判重跳过，避免重复子类化。
        let key = hwnd as usize;
        {
            let hooked = HOOKED.lock().unwrap_or_else(PoisonError::into_inner);
            if hooked.contains(&key) {
                return 1;
            }
        }
        // SAFETY: hwnd 有效；`subclass_proc` 是 `'static` 函数指针。
        if unsafe { SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, 0) } == 0 {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!("窗口最大化边界子类化失败：最大化后外框可能仍溢出工作区");
            }
            return 1;
        }
        HOOKED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(key);
        1
    }

    /// 子类过程：先让原窗口过程（winit）处理，再按需改写最大化边界。
    unsafe extern "system" fn subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        id: usize,
        _ref_data: usize,
    ) -> LRESULT {
        if msg == WM_NCCALCSIZE && wparam != 0 && lparam != 0 {
            // 先让 winit 处理（最大化时它把客户区设成 rcWork）。
            // SAFETY: 转发给原窗口过程（winit）；lparam 是 *mut NCCALCSIZE_PARAMS。
            let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            // 再临时摘掉边框样式：系统随后按「客户区 + 不可见边框」算外框，摘掉后外框 = 客户区。
            // SAFETY: hwnd 是本线程窗口；只改样式位，不触发 FRAMECHANGED（避免递归 NCCALCSIZE）。
            unsafe { strip_frame_styles(hwnd) };
            return result;
        }
        if msg == WM_NCLBUTTONDOWN
            && wparam == HTCAPTION as usize
            && unsafe { IsZoomed(hwnd) } != 0
            && !is_borderless_fullscreen(hwnd)
        {
            // 最大化时从标题栏开始拖拽（winit 的 `drag_window` 会 Post 一条 `WM_NCLBUTTONDOWN /
            // HTCAPTION`）：最大化期间我们摘掉了 `FRAME_STYLE_BITS`，系统的「拖出最大化自动还原」
            // 不再触发，所以这里自己还原——先 `SW_RESTORE`，把窗口按光标在工作区里的相对比例摆
            // 好（标准拖出还原语义），再把消息交给原窗口过程启动系统模态移动循环，拖动照常进行。
            // SAFETY: hwnd 是本线程窗口；只做还原 / 定位，然后把消息原样转发。
            unsafe { restore_from_drag(hwnd) };
            // SAFETY: 转发给原窗口过程（winit → DefWindowProc 的 SC_MOVE 移动循环）。
            return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        }
        // SAFETY: 转发给原窗口过程（winit）；参数原样来自系统。
        let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        if msg == WM_GETMINMAXINFO && lparam != 0 {
            // SAFETY: 系统在 WM_GETMINMAXINFO 里传的 lparam 就是 `*mut MINMAXINFO`，可写。
            unsafe { apply_work_area_bounds(hwnd, lparam as *mut MINMAXINFO) };
        } else if msg == WM_WINDOWPOSCHANGING && lparam != 0 && wparam == 0 {
            // SAFETY: lparam 是 `*mut WINDOWPOS`（WM_WINDOWPOSCHANGING 的约定）。
            // 从最大化直接进全屏：这次摆到整块显示器的请求里摘掉残留的 WS_MAXIMIZE
            // （见 `clear_fullscreen_maximize`）。
            unsafe { clear_fullscreen_maximize(hwnd, lparam as *mut WINDOWPOS) };
            // 最大化期间的「位置/大小」请求改写成工作区：系统会按不可见边框把外框撑大 13px，
            // 这里直接把它钉回 `rcWork`（否则外框溢出任务栏/屏幕边缘）。`wparam == 0` 表示这次
            // 不是由 `SetWindowPos` 内部调用触发的（避免与其它内部窗口位置调整打架）。
            // SAFETY: lparam 是 `*mut WINDOWPOS`（WM_WINDOWPOSCHANGING 的约定）。
            unsafe { clamp_maximized_window_pos(hwnd, lparam as *mut WINDOWPOS) };
        } else if msg == WM_SIZE {
            // 还原后把边框样式补回去（最大化时在 `WM_NCCALCSIZE` 临时摘掉，避免外框被撑大）。
            // 外部途径还原（Win+↓ / 任务栏还原 / 拖标题栏）不经过 winit 的 set_window_flags，
            // 不会自动重设样式，所以这里兜底补回（幂等：已有这些位就不动）。
            // 延后到本次 WM_SIZE 处理完之后（PostMessage）：不在 WM_SIZE 里同步 SetWindowLong +
            // SetWindowPos(SWP_FRAMECHANGED) 重入刷新外框（会多一轮嵌套 WM_SIZE / NCCALCSIZE）。
            if needs_frame_restore(hwnd) {
                // SAFETY: hwnd 是本线程窗口；消息投给本窗口，由子类过程在下一轮消息循环处理。
                unsafe { PostMessageW(hwnd, WM_APP_RESTORE_FRAME, 0, 0) };
            }
        } else if msg == WM_APP_RESTORE_FRAME {
            // SAFETY: hwnd 是本线程窗口；`restore_frame_styles` 内部重新检查状态（幂等）。
            unsafe { restore_frame_styles(hwnd) };
        } else if msg == WM_NCDESTROY {
            // 窗口正在销毁：从已挂集合里移除，并卸掉子类化条目（之后不再用这个 hwnd）。
            HOOKED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|&key| key != hwnd as usize);
            // SAFETY: hwnd 仍有效（WM_NCDESTROY 期间），移除本模块的 (proc, id)。
            unsafe { RemoveWindowSubclass(hwnd, Some(subclass_proc), id) };
        }
        result
    }

    /// 读窗口样式（`GWL_STYLE`，u32 位掩码）。
    fn style_of(hwnd: HWND) -> u32 {
        // SAFETY: hwnd 是本线程窗口；只读样式位。
        unsafe { GetWindowLongW(hwnd, GWL_STYLE).cast_unsigned() }
    }

    /// 当前是否处于 winit 的无边框全屏（见 `FULLSCREEN_MARKER_BITS`）。
    fn is_borderless_fullscreen(hwnd: HWND) -> bool {
        style_of(hwnd) & FULLSCREEN_MARKER_BITS == 0
    }

    /// 从最大化直接进全屏（F11 / 全屏按钮）：在窗口即将被摆到**整块显示器**的这次
    /// `WM_WINDOWPOSCHANGING` 里摘掉残留的 `WS_MAXIMIZE`。
    ///
    /// winit 的 `set_fullscreen` 只摘 `WS_OVERLAPPEDWINDOW` 那组样式（见
    /// `FULLSCREEN_MARKER_BITS`），`WS_MAXIMIZE` 仍挂着；窗口带着它进全屏时，winit 的
    /// `WM_NCCALCSIZE` 见 `is_maximized` 为真把客户区设成 `rcWork`（实测 2088 高）而不是整块
    /// 显示器（2160），底部 72px（任务栏高度）画不上去、露出桌面。摘掉后全屏走普通尺寸计算。
    ///
    /// 时机很重要：只能在「目标矩形 = 整块显示器」的这次 SetWindowPos 里摘——winit 进全屏会
    /// 先做一次 `SWP_FRAMECHANGED | NOMOVE | NOSIZE` 的样式刷新，紧接着才 `GetWindowPlacement`
    /// 保存「普通位置」。若在样式刷新时就摘了，保存下来的普通位置会变成最大化矩形，退出全屏
    /// 后 SW_RESTORE 只能回到那个假「普通」大小。这里按目标矩形过滤，保存的位置仍是原尺寸。
    unsafe fn clear_fullscreen_maximize(hwnd: HWND, pos: *mut WINDOWPOS) {
        if !is_borderless_fullscreen(hwnd) {
            return;
        }
        let style = style_of(hwnd);
        if style & WS_MAXIMIZE == 0 {
            return;
        }
        // SAFETY: pos 来自 WM_WINDOWPOSCHANGING 的 lparam（调用方保证非空）。
        let wp = unsafe { &*pos };
        if wp.flags & (SWP_NOMOVE | SWP_NOSIZE) != 0 {
            return;
        }
        let Some((monitor, _)) = (unsafe { monitor_and_work(hwnd) }) else {
            return;
        };
        let covers_monitor = wp.x <= monitor.left
            && wp.y <= monitor.top
            && wp.x.saturating_add(wp.cx) >= monitor.right
            && wp.y.saturating_add(wp.cy) >= monitor.bottom;
        if !covers_monitor {
            return;
        }
        // SAFETY: hwnd 是本线程窗口；只改样式位（只摘 WS_MAXIMIZE）。
        unsafe { SetWindowLongW(hwnd, GWL_STYLE, (style & !WS_MAXIMIZE).cast_signed()) };
    }

    /// 是否需要在（未最大化、非全屏的）窗口上补回 `FRAME_STYLE_BITS`。
    fn needs_frame_restore(hwnd: HWND) -> bool {
        // SAFETY: 只读窗口状态（IsZoomed / 样式位）。
        (unsafe { IsZoomed(hwnd) == 0 })
            && !is_borderless_fullscreen(hwnd)
            && (style_of(hwnd) & FRAME_STYLE_BITS) != FRAME_STYLE_BITS
    }

    /// 最大化期间临时摘掉 `FRAME_STYLE_BITS`（系统算外框时按它们加不可见边框）。
    ///
    /// 只改样式位、不 `SetWindowPos(SWP_FRAMECHANGED)`：在 `WM_NCCALCSIZE` 里再触发一次重算
    /// 会递归回 `WM_NCCALCSIZE`。
    unsafe fn strip_frame_styles(hwnd: HWND) {
        if unsafe { IsZoomed(hwnd) } == 0 {
            return;
        }
        let style = style_of(hwnd);
        let stripped = style & !FRAME_STYLE_BITS;
        if stripped != style {
            // SAFETY: hwnd 是本线程窗口且处于最大化；只改样式位。
            unsafe { SetWindowLongW(hwnd, GWL_STYLE, stripped.cast_signed()) };
        }
    }

    /// 未最大化且非全屏时把 `FRAME_STYLE_BITS` 补回（并让系统重算一次外框）。幂等：已有就不动。
    ///
    /// 为什么需要：最大化时在 `WM_NCCALCSIZE` 摘掉的样式，只有 winit 走 `set_window_flags`
    /// 才会自己重设；`Win+↓` / 任务栏还原 / 拖标题栏这些系统途径都不经过它。
    /// 无边框全屏（见 [`is_borderless_fullscreen`]）**不补**：补回 `WS_CAPTION` 会让全屏窗口
    /// 退回带框普通窗口（任务栏留在外面）。
    unsafe fn restore_frame_styles(hwnd: HWND) {
        if !needs_frame_restore(hwnd) {
            return;
        }
        let restored = style_of(hwnd) | FRAME_STYLE_BITS;
        // SAFETY: hwnd 是本线程窗口；改样式位后 `SetWindowPos(SWP_FRAMECHANGED)` 让系统重算外框
        // （此时不在 WM_SIZE 里，是顶层调用，不会重入）。
        unsafe {
            SetWindowLongW(hwnd, GWL_STYLE, restored.cast_signed());
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED
                    | SWP_NOMOVE
                    | SWP_NOSIZE
                    | SWP_NOZORDER
                    | SWP_NOACTIVATE
                    | SWP_NOOWNERZORDER,
            );
        }
    }

    /// 当前窗口所在监视器的 `(rcMonitor, rcWork)`（屏幕坐标）。
    unsafe fn monitor_and_work(hwnd: HWND) -> Option<(RECT, RECT)> {
        // SAFETY: hwnd 是本线程窗口；MonitorFromWindow 只查询，不保留指针。
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if monitor.is_null() {
            return None;
        }
        let mut mi = MONITORINFO {
            cbSize: u32::try_from(std::mem::size_of::<MONITORINFO>()).unwrap_or(40),
            rcMonitor: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            rcWork: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            dwFlags: 0,
        };
        // SAFETY: mi 已填 cbSize 且在本调用期间存活。
        if unsafe { GetMonitorInfoW(monitor, &raw mut mi) } == 0 {
            return None;
        }
        Some((mi.rcMonitor, mi.rcWork))
    }

    /// 第一步：`WM_GETMINMAXINFO` 里把 `ptMaxPosition / ptMaxSize` 设成当前监视器的工作区
    /// （不碰 winit 设的 min/max track）。
    ///
    /// `ptMaxPosition` 是相对监视器左上角的偏移（顶部/左侧任务栏时非 0）；`ptMaxSize` 是工作区
    /// 尺寸。只靠这一步还不够：系统会把外框再外扩一圈不可见边框（见 [`clamp_maximized_window_pos`]）。
    /// 无边框全屏（可能仍带 `WS_MAXIMIZE`：从最大化直接 F11）不碰：钳到工作区会露出任务栏。
    unsafe fn apply_work_area_bounds(hwnd: HWND, info: *mut MINMAXINFO) {
        if is_borderless_fullscreen(hwnd) {
            return;
        }
        let Some((monitor, work)) = (unsafe { monitor_and_work(hwnd) }) else {
            return;
        };
        // SAFETY: info 来自系统且非空（调用方保证 lparam != 0）。
        unsafe {
            (*info).ptMaxPosition.x = work.left - monitor.left;
            (*info).ptMaxPosition.y = work.top - monitor.top;
            (*info).ptMaxSize.x = (work.right - work.left).max(1);
            (*info).ptMaxSize.y = (work.bottom - work.top).max(1);
        }
    }

    /// 最大化状态下开始拖拽标题栏时：还原窗口并把它摆到光标下方（拖出最大化的标准语义）。
    ///
    /// 还原后的落点用「光标在工作区里的相对比例」映射：光标在标题栏哪里，还原后的标题栏
    /// 也大致在光标那里（横向按比例，纵向同理），不会让窗口跳到老位置、脱离光标。
    unsafe fn restore_from_drag(hwnd: HWND) {
        let Some((_, work)) = (unsafe { monitor_and_work(hwnd) }) else {
            return;
        };
        let mut cursor = POINT { x: 0, y: 0 };
        // SAFETY: cursor 在本调用期间存活。
        if unsafe { GetCursorPos(&raw mut cursor) } == 0 {
            return;
        }
        // 还原（随后 `WM_SIZE` 会投递 `WM_APP_RESTORE_FRAME`，把最大化期间摘掉的边框样式补回，
        // 见 [`restore_frame_styles`]）。
        // SAFETY: hwnd 是本线程窗口。
        unsafe { ShowWindow(hwnd, SW_RESTORE) };
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: rect 在本调用期间存活。
        if unsafe { GetWindowRect(hwnd, &raw mut rect) } == 0 {
            return;
        }
        let width = (rect.right - rect.left).max(1);
        let height = (rect.bottom - rect.top).max(1);
        let work_w = (work.right - work.left).max(1);
        let work_h = (work.bottom - work.top).max(1);
        // 整数比例（i64 防溢出）：光标在工作区里的相对位置 × 还原后的窗口尺寸。
        let offset_x = i64::from(cursor.x - work.left) * i64::from(width) / i64::from(work_w);
        let offset_y = i64::from(cursor.y - work.top) * i64::from(height) / i64::from(work_h);
        let new_x = cursor.x - i32::try_from(offset_x).unwrap_or(0);
        let new_y = cursor.y - i32::try_from(offset_y).unwrap_or(0);
        // SAFETY: hwnd 有效；只改位置（尺寸 / Z 序不变），不激活（移动循环接管）。
        unsafe {
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                new_x,
                new_y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    /// 第二步：最大化期间把窗口外框钉成工作区矩形（`GetWindowRect == rcWork`）。
    ///
    /// 为什么需要：带 `WS_THICKFRAME / WS_CAPTION` 的无边框窗口（winit 保留了这两个样式）最大化时，
    /// 系统按「客户区 + 不可见边框」算外框，200% DPI 下会得到 `(-13,-13)-(3853,2077)`——比工作区
    /// 大 26px，盖住任务栏 / 屏幕边缘。这里把这次 `WINDOWPOS` 改写成工作区原点与尺寸即可。
    /// 非最大化（`IsZoomed == 0`）一律不碰：正常拖动 / 缩放 / 还原保持系统语义。
    /// 无边框全屏也不碰（从最大化进全屏时 `IsZoomed` 仍为真）：见模块文档第 5 条。
    unsafe fn clamp_maximized_window_pos(hwnd: HWND, pos: *mut WINDOWPOS) {
        // SAFETY: 只读窗口状态。
        if unsafe { IsZoomed(hwnd) } == 0 || is_borderless_fullscreen(hwnd) {
            return;
        }
        // 先摘边框样式再改写 WINDOWPOS：系统随后按「客户区（winit 在 WM_NCCALCSIZE 里设成
        // rcWork）+ 当前样式的不可见边框」算外框，若样式还带着 `WS_THICKFRAME`（150% DPI 实测
        // 每边 11px），外框仍会被撑到 (-11,-11)-(3851,2099)；只改 WINDOWPOS 拦不住这一步。
        // 样式位会在还原时由 WM_APP_RESTORE_FRAME 补回（见 `needs_frame_restore`）。
        // SAFETY: hwnd 是本线程窗口且处于最大化；只改样式位。
        unsafe { strip_frame_styles(hwnd) };
        let Some((_, work)) = (unsafe { monitor_and_work(hwnd) }) else {
            return;
        };
        // SAFETY: pos 来自系统且非空（调用方保证 lparam != 0）。
        unsafe {
            let wp = &mut *pos;
            wp.x = work.left;
            wp.y = work.top;
            wp.cx = (work.right - work.left).max(1);
            wp.cy = (work.bottom - work.top).max(1);
            // 若原请求带 NOMOVE/NOSIZE（例如仅 Z 序变化），必须清掉才会应用新矩形。
            wp.flags &= !(SWP_NOMOVE | SWP_NOSIZE);
        }
    }
}
