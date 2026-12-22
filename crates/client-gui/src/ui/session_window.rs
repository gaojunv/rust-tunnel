//! 独立的远程会话窗口（egui deferred viewport）。
//!
//! # 为什么是独立窗口
//!
//! 把画面塞进 480×520 主窗口的「远程」Tab，等于给画面判了死刑：可用区域被 Tab 栏、横幅、工具条
//! 层层压缩，无法放大、无法全屏，切到别的 Tab 还会丢上下文。deferred viewport 是 egui 给原生多窗口
//! 的正规通道——子窗口有自己的 OS 窗口、自己的事件循环，画面能用整块屏幕。
//!
//! # 与父窗口的分工（决定本模块的形态）
//!
//! - **会话生命周期**（开窗 / 关窗 / 断线 / 重连）在父窗口 `GuiApp::update` → [`RemoteView::reconcile`]
//!   里收敛，因为它必须**每帧**都被观测，而子窗口的回调只在窗口存在时才跑。
//! - 本模块每帧从 [`RemoteView`] 读结果（`window_open` / `inner_size` / 档位），据此决定是否调用
//!   `show_viewport_deferred`（不调用 = 关掉子窗口）并渲染内容。
//! - 回调可能在**别的线程**、或父窗口休眠时执行，故所有共享状态走 `Arc<Mutex<RemoteView>>`。
//!   **注册 `show_viewport_deferred` 前必须先放开这把锁**——`embed_viewports()` 为真时回调会当场
//!   同步执行（`ViewportClass::Embedded`），持锁注册会自死锁。
//!
//! [`RemoteView::reconcile`]: crate::remote::RemoteView::reconcile

use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use egui::{Color32, CornerRadius, FontId, Rect, RichText, Stroke, StrokeKind, Ui};
use rust_tunnel_common::protocol::{RemoteMode, RemotePeerInfo};
use rust_tunnel_remote::session::HostStats;
use rust_tunnel_remote::stats::{KeyframeReason, TransportStats};
use rust_tunnel_remote::{
    ActiveSessionInfo, CodecId, QualityPreset, RemoteManager, RemoteUiState, SessionHandle,
    SessionRole, SessionState, SessionSummary, TransportPath,
};

use super::{
    icons::{self, Icon},
    theme, widgets,
};
use crate::remote::nv12_renderer::Nv12Callback;
use crate::remote::sessions::SessionViews;
use crate::remote::zero_copy_renderer::ZeroCopyCallback;
use crate::remote::{
    display_size, download_dir, ControlPanelKind, FramePaint, RemoteView, ToolbarTier, ViewScale,
    WindowSize, MIN_INNER,
};
use crate::ui::remote::state_label;

/// 指定会话的独立窗口 viewport ID（父窗口定位子窗口、子窗口发给自身、帧通道唤醒都用它）。
///
/// 用 `("remote-session", session_id)` 哈希：多开时每条会话一个稳定 ID，同一进程里唯一，
/// 父窗口每帧按当前会话列表重新注册即可；不需要再维护一张全局 ID 表。
#[must_use]
pub fn viewport_id_for(session_id: &str) -> egui::ViewportId {
    egui::ViewportId::from_hash_of(("remote-session", session_id))
}

/// 工具条静止多久后自动隐藏。
const TOOLBAR_IDLE: Duration = Duration::from_secs(3);

/// 指针进入窗口上缘这条带内即视为「想看工具条」（工具条隐藏时的手动召回）。
const TOOLBAR_HOT: f32 = 6.0;

/// 控制中心顶栏高度（逻辑点，01 §4.4.2）。
const TOOLBAR_HEIGHT: f32 = 48.0;

/// 顶栏 / 折叠胶囊距窗口上缘的偏移（无标签条时）。
const TOOLBAR_TOP_OFFSET: f32 = 8.0;

/// 会话标签条高度（多会话时才出现）。
const TAB_STRIP_HEIGHT: f32 = 36.0;

/// 顶栏与下拉面板之间的间距。
const PANEL_GAP: f32 = 8.0;

/// 「测延迟」点击后按钮文字保持「已发送」的时长。
const PING_FEEDBACK: Duration = Duration::from_millis(1200);

/// 顶栏内控件的间距（02 §6.1 的状态簇 5px 收紧到 4px：满配 T1 才留得住 900 宽的余量）。
const BAR_ITEM_SPACING: f32 = 4.0;

/// 首帧尚未实测到工具条矩形时的兜底热区高度（逻辑点）：上偏移 8 + 顶栏高 48。
///
/// 顶栏现在是**浮层**、不参与布局，因此这个值只用于「指针是否停在顶栏上」的几何判据；
/// 实测矩形一到（见 [`RemoteView::toolbar_rect`]）就不再使用它。它也不再承担任何占位职责——
/// 浮层不影响中央面板的可用区域，画面不会因顶栏隐现而位移。
const TOOLBAR_FALLBACK_HEIGHT: f32 = TOOLBAR_TOP_OFFSET + TOOLBAR_HEIGHT;

/// 取会话窗口的锁（中毒时取回内部值：一个视图锁中毒不该拖垮整个 UI）。
fn lock(view: &Arc<Mutex<RemoteView>>) -> MutexGuard<'_, RemoteView> {
    view.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 窗口图标（与主窗口同源）；只解码一次。
fn window_icon() -> Option<Arc<egui::IconData>> {
    static ICON: OnceLock<Option<Arc<egui::IconData>>> = OnceLock::new();
    ICON.get_or_init(crate::load_window_icon).clone()
}

/// 渲染 / 维护全部远程会话窗口。每帧由 `GuiApp::update` 调用一次。
///
/// 遍历引擎当前的控制器会话（`state.sessions` 顺序）：取对应槽位的视图，`window_open` 为真则按
/// 该会话专属的 viewport ID 注册 / 续约窗口；为假（用户隐藏 / 最小化）时不注册——父窗口不再
/// 注册的 viewport 会被 egui 摘掉、eframe 随之销毁原生窗口。
pub fn show(ctx: &egui::Context, sessions: &Arc<SessionViews>, manager: &Arc<RemoteManager>) {
    let state = manager.snapshot();
    let total = state.sessions.len();
    for (index, summary) in state
        .sessions
        .iter()
        .filter(|summary| summary.role == SessionRole::Controller)
        .enumerate()
    {
        let Some((view, handle)) = sessions.slot(&summary.session_id) else {
            continue; // 槽位尚未建立（下一帧 sync 会补）：本帧先不注册窗口
        };
        let title = if total > 1 {
            // 多开时标题带序号：任务栏 / Alt+Tab 里一眼区分是哪一台。
            format!(
                "{} ({}/{total})",
                session_window_title(summary.mode, &summary.peer_name, summary.state),
                index + 1
            )
        } else {
            session_window_title(summary.mode, &summary.peer_name, summary.state)
        };

        // 锁内取值算好 builder 参数，**锁外**再注册（见模块文档：持锁注册会自死锁）。工具条自动
        // 隐藏开关也在这里读——它由工具条上的按钮改动（写在回调里），必须在锁内取到最新镜像。
        let (inner, autohide) = {
            let mut v = lock(&view);
            if !v.window_open {
                continue; // 用户隐藏 / 关窗（会话仍在引擎里）：本帧不注册即销毁窗口
            }
            // 初始尺寸只在远端首帧到达前反复重算，之后锁死——否则会每帧和用户拖拽抢窗口。
            if !v.size_initialized {
                let monitor = ctx.input(|i| i.viewport().monitor_size);
                v.inner_size = v.desired_inner(monitor, ctx.pixels_per_point());
                if v.frame_dims().0 > 0 {
                    v.size_initialized = true;
                }
            }
            (v.inner_size, v.toolbar_autohide)
        };

        let mut builder = egui::ViewportBuilder::default()
            .with_title(title)
            .with_decorations(true)
            .with_resizable(true)
            .with_inner_size(inner)
            .with_min_inner_size(MIN_INNER);
        if let Some(icon) = window_icon() {
            builder = builder.with_icon(icon);
        }

        let view_cb = Arc::clone(&view);
        let handle_cb = handle.clone();
        let sessions_cb = Arc::clone(sessions);
        ctx.show_viewport_deferred(
            viewport_id_for(&summary.session_id),
            builder,
            move |ctx, class| {
                session_viewport_ui(ctx, class, &view_cb, &handle_cb, &sessions_cb, autohide);
            },
        );
    }
}

/// 关闭 / 隐藏会话窗口（标题栏 X 与工具条「隐藏窗口」共用）：**不结束会话**，只把窗口收起来。
///
/// 三步缺一不可：
/// 1. 当场补发输入抬起（[`RemoteView::release_input`]）——回调随后不再运行，否则此刻按住的键
///    会在远端一直按着（会话仍在，没人替它收尾）；
/// 2. 置 `window_open = false`（同时关掉帧通道的唤醒闸门）并立刻 `Visible(false)` 隐藏原生
///    窗口——不能只靠「父窗口停止注册 viewport」：egui 只能在父窗口的 pass 里摘掉视口、
///    eframe 才会销毁窗口，而主窗口空闲时 600 ms 才重绘一帧、隐藏到托盘时干脆没有帧，
///    关窗就会驻留成「点了 X 没反应」的僵尸窗口；
/// 3. 叫醒根窗口跑一帧，让它停止注册本 viewport、egui 摘掉它、eframe 完成窗口销毁与
///    swapchain 回收。
fn hide_window(ctx: &egui::Context, v: &mut RemoteView, session: &SessionHandle) {
    v.release_input(session);
    v.set_window_open(false);
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    ctx.request_repaint_of(egui::ViewportId::ROOT);
}

/// 子窗口每个 pass 的入口（`session` 是本窗口对应的那条会话，所有命令只发它）。
fn session_viewport_ui(
    ctx: &egui::Context,
    class: egui::ViewportClass,
    view: &Arc<Mutex<RemoteView>>,
    session: &SessionHandle,
    sessions: &Arc<SessionViews>,
    autohide: bool,
) {
    let state = session.snapshot();
    let Some(active) = state.active.as_ref().filter(|active| {
        active.role == SessionRole::Controller && active.session_id == session.id()
    }) else {
        return; // 本会话已结束（父窗口会停止注册）；这里只是兜底
    };
    let mut v = lock(view);

    // 窗口从失焦变为获得焦点（用户点进本窗口 / Alt+Tab 切过来）时把引擎焦点切到本会话：
    // 主窗口活动会话条的高亮与「当前」随之更新，用户不必再回主窗口点一次。
    // 只认「失焦 → 聚焦」跳变（`window_focused`）：若每帧按 `vp.focused` 强行对齐，刚用快捷键
    // 切走的那一帧旧窗口可能还没收到 OS 失焦事件，会把引擎焦点又抢回自己。
    let window_focused = ctx.input(|i| i.viewport().focused == Some(true));
    if window_focused
        && !v.window_focused
        && state
            .sessions
            .iter()
            .any(|summary| summary.session_id == session.id() && !summary.focused)
    {
        session.focus();
    }
    v.window_focused = window_focused;

    // 点标题栏 X = 只隐藏窗口、**不结束会话**（与工具条上的「隐藏窗口」按钮、以及主窗口点 X
    // 隐藏到托盘同一套心智）。置 `window_open = false` 后父窗口停止注册 viewport，会话本身
    // 保留在引擎里，可经会话标签条 / 「远程」页的「显示窗口」召回；要结束会话请用控制中心的
    // 红色按钮或「远程」页的「中断会话」。这里必须**当场**补发一次输入抬起——回调随后不再运行，
    // 否则用户此刻按住的键会在远端一直按着（会话仍在，没人替它收尾）。
    let vp = ctx.input(|i| i.viewport().clone());
    if vp.close_requested() {
        hide_window(ctx, &mut v, session);
        return;
    }
    if !v.window_open {
        // 窗口已隐藏/关闭（工具栏「隐藏窗口」刚置位，或关窗后、父窗口摘掉本 viewport 之前的
        // 残余 pass）：不再渲染，也不把输入转给远端。会话本身仍在引擎里。
        return;
    }

    // 全屏状态以 viewport 为准（用户可能用系统快捷键切的）。
    v.fullscreen = vp.fullscreen.unwrap_or(false);
    handle_shortcuts(ctx, &mut v, session, sessions, &state);
    update_toolbar_visibility(ctx, &mut v, autohide);

    // 首帧前把默认显示器同步给引擎：输入坐标按**所选显示器**的尺寸映射（见
    // `RemoteView::input_target_size`），而 `reset_session` 会把 `selected_display` 清成 `None`。
    // 选中前它回退到纹理尺寸——「流畅」档整体缩放过半，鼠标落点会明显偏移。显示器选择器在
    // 「显示屏」面板里，只在面板打开时才画，所以默认选中必须在这里每帧兜底。
    if v.selected_display().is_none() {
        let displays = v.displays();
        if let Some(display) = displays.first() {
            v.set_selected_display(display.id, session);
        }
    }

    // 本帧捕获判据：先清零，`capture_input` 真正运行时再置 true（见 `RemoteView::capture_this_frame`）。
    v.capture_this_frame = false;
    // 「仅文件传输」且侧栏被用户收起时，画面区仍要接收拖入的文件（侧栏打开时由 `show_files`
    // 处理；同一帧不能两处都消费 `raw.dropped_files`，否则会重复上传）。
    if active.mode == RemoteMode::FileTransfer && !v.side_panel_open {
        let uploaded = upload_dropped_files(ctx, session, &state.remote_dir);
        if uploaded > 0 {
            tracing::info!(count = uploaded, dir = %state.remote_dir, "已把拖入的文件加入上传队列");
        }
    }
    let embedded = matches!(class, egui::ViewportClass::Embedded);
    // 会话视口的样式覆盖：必须在**本视口的第一次绘制之前**装上，且守卫活到回调结束（析构时恢复
    // 主窗口样式）。放在 `render` 前而不是回调开头，是因为前面的逻辑只读视图状态、不画任何东西。
    let _style = theme::scoped_session_style(ctx);
    render(&mut v, ctx, session, sessions, active, &state, embedded);
    // 锁屏二次确认弹层：模态期间不注入输入、Esc 只关弹层（`handle_shortcuts` 在它打开时不碰 Esc）。
    lock_confirm_modal(ctx, &mut v, session);
    // 首次会话操作提示：不抢焦点、不挡操作；提示本身是可交互浮层，点它的按钮不会注入远端
    // （`capture_input` 用 `layer_id_at` 判定指针是否在画面面板层上）。多会话时多一句标签条说明。
    session_hint(ctx, &mut v, state.sessions.len() > 1);

    // 本帧没捕获到（模式非完全控制 / 画面还没到 / 独占组合键刚被拦下 / 面板展开），或窗口
    // 失焦/最小化 → 补发一次输入抬起，避免远端残留按下的键。`release_all` 幂等，多调用无副作用。
    let view_unfocused = vp.minimized.unwrap_or(false) || vp.focused == Some(false);
    if !v.capture_this_frame || view_unfocused {
        v.release_input(session);
    }

    // 延迟胶囊恒可见、每秒都在刷新读数，所以**总是**安排定时重绘：否则静止画面下心跳更新
    // 不会唤醒视图，胶囊上的延迟会停在上一次重绘的时刻。工具条可见时同理需要它按时淡出。
    // 窗口已在本帧隐藏/关闭（工具条「隐藏窗口」）时不再续约：父窗口下一帧就会摘掉本
    // viewport，别为一个即将销毁的视口再排一次重绘。
    if v.window_open {
        ctx.request_repaint_after(Duration::from_millis(400));
    }
}

/// 本帧 `Esc` 该做什么（纯函数，便于表格驱动单测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EscAction {
    /// 控制中心面板打开：只关面板，本帧不退出全屏。
    ClosePanel,
    /// 全屏且无面板：退出全屏。
    ExitFullscreen,
    /// 无浮层、非全屏：不消费，透传远端。
    Passthrough,
}

/// `Esc` 的优先级：**面板 > 全屏 > 透传**。
///
/// 面板打开时若同时退出全屏，用户按一次 Esc 会连做两件事；而且面板里有滑杆/下拉，
/// 退出全屏会把它一起带走。
fn decide_esc(panel_open: bool, fullscreen: bool) -> EscAction {
    if panel_open {
        EscAction::ClosePanel
    } else if fullscreen {
        EscAction::ExitFullscreen
    } else {
        EscAction::Passthrough
    }
}

/// 本端快捷键：`F11` 切全屏；`Esc` 关面板 / 退出全屏（见 [`decide_esc`]）；会话切换见
/// [`handle_switch_shortcuts`]。
///
/// 锁屏确认弹层打开时**不处理** Esc：那是「关掉弹层」的语义，由 `egui::Modal::should_close`
/// 自己消费（它 `consume_key` 掉这一帧的 Esc）。
fn handle_shortcuts(
    ctx: &egui::Context,
    v: &mut RemoteView,
    session: &SessionHandle,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
) {
    // 锁屏确认是模态层（独占输入）：先收起面板，免得关掉弹层后它又「复活」在画面上。
    if v.confirm_lock && v.panel.is_some() {
        v.panel = None;
    }
    // 面板打开时 Esc 只关面板：`consume_key` 把这次按键从事件流摘掉，本帧不再判全屏退出。
    if matches!(
        decide_esc(v.panel.is_some(), v.fullscreen),
        EscAction::ClosePanel
    ) && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
    {
        v.panel = None;
        return;
    }
    // 会话切换快捷键只在「非独占键盘、无模态弹层、无面板」时生效：独占键盘的语义是除退出组合键
    // 外全部键盘都给远端；锁屏确认正在收集按键；面板里有滑杆/下拉，截 Ctrl+Tab 会和面板打架。
    if !v.exclusive_keyboard && !v.confirm_lock && v.panel.is_none() {
        handle_switch_shortcuts(ctx, session, sessions, &state.sessions);
    }
    if ctx.input(|i| i.key_pressed(egui::Key::F11)) {
        v.fullscreen = !v.fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(v.fullscreen));
    } else if !v.confirm_lock
        && matches!(
            decide_esc(v.panel.is_some(), v.fullscreen),
            EscAction::ExitFullscreen
        )
        && ctx.input(|i| i.key_pressed(egui::Key::Escape))
    {
        // 刻意**不**在这里把 `v.fullscreen` 改成 false：本帧还要靠它让 `capture_input` 吞掉这次
        // Esc（否则它会透传给远端）。下一帧 `vp.fullscreen` 变 false 时自然同步。
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
    }
}

/// 消费本帧的会话切换快捷键，返回目标会话在列表里的下标（没有按 / 单会话时为 `None`）。
///
/// - `Ctrl+Tab` / `Ctrl+PageDown`：下一个；`Ctrl+Shift+Tab` / `Ctrl+PageUp`：上一个（循环）；
/// - `Ctrl+1`…`Ctrl+9`：直达第 N 个会话（顺序即 `state.sessions`）。
///
/// 用 `input_mut().consume_key` 把按键从本帧事件流摘掉：会话窗口里 `capture_input` 从同一份
/// `events` 转发键盘，不消费的话这次按键会被同时注入远端。`matches_logically` 对纯 Ctrl 的
/// 匹配也认 Ctrl+Shift 组合，故必须先查带 Shift 的「上一个」。主窗口与会话窗口共用这一处键位
/// 口径（主窗口侧见 `main.rs` 的 `handle_main_switch_shortcuts`）。
pub(crate) fn consume_switch_shortcut(
    ctx: &egui::Context,
    current: Option<usize>,
    len: usize,
) -> Option<usize> {
    if len < 2 {
        return None; // 只有一场会话（或没有）：没有可切的目标，也不该吞掉远端需要的按键
    }
    let (next, prev, digit) = ctx.input_mut(|i| {
        let ctrl = egui::Modifiers::CTRL;
        let ctrl_shift = egui::Modifiers::CTRL | egui::Modifiers::SHIFT;
        let prev = i.consume_key(ctrl_shift, egui::Key::Tab)
            || i.consume_key(ctrl_shift, egui::Key::PageUp)
            || i.consume_key(ctrl, egui::Key::PageUp);
        let next = i.consume_key(ctrl, egui::Key::Tab) || i.consume_key(ctrl, egui::Key::PageDown);
        let mut digit = None;
        if !next && !prev {
            for (idx, key) in [
                egui::Key::Num1,
                egui::Key::Num2,
                egui::Key::Num3,
                egui::Key::Num4,
                egui::Key::Num5,
                egui::Key::Num6,
                egui::Key::Num7,
                egui::Key::Num8,
                egui::Key::Num9,
            ]
            .into_iter()
            .enumerate()
            {
                if i.consume_key(ctrl, key) {
                    digit = Some(idx);
                    break;
                }
            }
        }
        (next, prev, digit)
    });
    if let Some(idx) = digit {
        return (idx < len).then_some(idx);
    }
    if next {
        return Some(current.map_or(0, |c| (c + 1) % len));
    }
    if prev {
        return Some(current.map_or(len - 1, |c| (c + len - 1) % len));
    }
    None
}

/// 会话窗口里的会话切换快捷键：动作与会话标签条、主窗口活动会话条完全一致
/// （`sessions.activate`：设焦点 + 打开并前置该会话窗口）。
fn handle_switch_shortcuts(
    ctx: &egui::Context,
    session: &SessionHandle,
    sessions: &Arc<SessionViews>,
    list: &[SessionSummary],
) {
    let current = list.iter().position(|s| s.session_id == session.id());
    let Some(idx) = consume_switch_shortcut(ctx, current, list.len()) else {
        return;
    };
    let target = &list[idx];
    if target.session_id != session.id() {
        sessions.activate(ctx, session.manager(), &target.session_id, target.role);
    }
}

/// 是否有「模态级浮层」打开（锁屏确认 / 控制中心下拉面板）。
///
/// 两者对工具条可见性的影响完全相同（恒可见 + 重置空闲计时），故共用一个判据；单测
/// `panel_open_keeps_toolbar_visible` 钉住「面板也算」。
fn modal_layer_open(v: &RemoteView) -> bool {
    v.confirm_lock || v.panel.is_some()
}

/// 工具条自动隐藏：指针移动、位于工具条**实测矩形**内、或指针按下时显示并重置计时；静止超时后隐藏。
/// 控制中心面板 / 锁屏确认打开期间**恒可见**——否则用户改完一抬头，顶栏已经消失了。
///
/// 热区判据分两态：**可见时**用工具条浮层上一帧的实测矩形（[`RemoteView::toolbar_rect`]，
/// 展开时是贴顶面板、收起/隐藏时是那枚胶囊）；**隐藏时**认上缘窄带 [`TOOLBAR_HOT`]、以及
/// 那枚可见的胶囊本身（隐藏态的实测矩形就是胶囊）。
///
/// # 为什么用上一帧的矩形
///
/// egui 是立即模式：本帧渲染工具条时还不知道本帧的矩形（工具条自己就是被渲染对象）。用上一帧
/// 实测的矩形是标准做法，一帧延迟对「指针是否停在按钮上」无感。首帧尚未测得时用
/// [`toolbar_fallback_rect`] 兜底。
fn update_toolbar_visibility(ctx: &egui::Context, v: &mut RemoteView, autohide: bool) {
    if v.toolbar_collapsed {
        // 收起态 = 顶部只留胶囊：**不参与**自动隐藏——胶囊小到不挡画面，淡出反而让
        // 「只看延迟」落空。展开态可见性留给 [`RemoteView::expand_toolbar`] 重新起算。
        v.toolbar_visible = false;
        return;
    }
    let now = Instant::now();
    let (moved, down, pointer) = ctx.input(|i| {
        (
            i.pointer.delta() != egui::Vec2::ZERO,
            i.pointer.any_down(),
            i.pointer.hover_pos(),
        )
    });
    let decision = decide_toolbar_visibility(ToolbarInputs {
        autohide,
        was_visible: v.toolbar_visible,
        pointer,
        toolbar_rect: v.toolbar_rect.unwrap_or_else(toolbar_fallback_rect),
        moved,
        down,
        idle: now.saturating_duration_since(v.last_pointer_move),
        // 任何浮层（锁屏确认 / 控制中心下拉面板）打开期间顶栏都保持可见——它是浮层的召回入口，
        // 也是「当前档位」的读数；用户关掉后还应完整停留一个 `TOOLBAR_IDLE` 窗口。
        modal_open: modal_layer_open(v),
    });
    if decision.reset_activity {
        v.last_pointer_move = now;
    }
    v.toolbar_visible = decision.visible;
}

/// 工具条可见性决策的输入（摊平成纯数据，便于表格驱动单测）。
#[derive(Clone, Copy)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "输入就是若干个独立的布尔条件（开关 / 上一帧状态 / 指针动作），拆枚举只会更难读"
)]
struct ToolbarInputs {
    /// 是否开启自动隐藏。
    autohide: bool,
    /// 上一帧工具条是否可见。
    was_visible: bool,
    /// 指针当前位置（不在窗口内时为 `None`）。
    pointer: Option<egui::Pos2>,
    /// 工具条**上一帧**的实测矩形（见 [`update_toolbar_visibility`] 对一帧延迟的说明）。
    /// 展开时是贴顶面板，收起/隐藏时是那枚小胶囊。
    toolbar_rect: egui::Rect,
    /// 本帧指针是否移动。
    moved: bool,
    /// 本帧是否有指针按下。
    down: bool,
    /// 距上次指针活动的空闲时长。
    idle: Duration,
    /// 模态级浮层（锁屏确认 / 下拉面板）是否打开（打开时顶栏恒可见，见 [`decide_toolbar_visibility`]）。
    modal_open: bool,
}

/// 决策结果。
struct ToolbarDecision {
    /// 本帧工具条是否可见。
    visible: bool,
    /// 是否应把「最近活动时刻」重置为现在。
    reset_activity: bool,
}

/// 工具条自动隐藏的**纯决策**：给定上一帧状态与指针，算出本帧是否可见、是否应重置活动计时。
///
/// 把输入摊平成 [`ToolbarInputs`] 后，三态（常驻 / 指针在工具条上 / 空闲超时）都能用表格断言
/// 钉死（见本模块单测）——这正是缺陷「工具条莫名消失」的机械锁。
fn decide_toolbar_visibility(i: ToolbarInputs) -> ToolbarDecision {
    if i.modal_open {
        // 浮层打开：顶栏必须留在原地（它是浮层的召回入口，也是「当前档位」的读数）。
        // 同时重置活动计时——用户关掉浮层后，顶栏还该完整停留一个 `TOOLBAR_IDLE` 窗口。
        return ToolbarDecision {
            visible: true,
            reset_activity: true,
        };
    }
    if !i.autohide {
        // 关闭自动隐藏：恒可见，且无需重置计时。
        return ToolbarDecision {
            visible: true,
            reset_activity: false,
        };
    }
    let hot = i.pointer.is_some_and(|p| {
        if i.was_visible {
            // 可见时：整条**实测**矩形都算热区（含折行后的第二、三行）。
            i.toolbar_rect.contains(p)
        } else {
            // 隐藏时：上缘窄带，或指针停在那枚胶囊上（隐藏态的实测矩形就是胶囊，见 `render`）。
            p.y <= TOOLBAR_HOT || i.toolbar_rect.contains(p)
        }
    });
    if i.moved || hot || i.down {
        ToolbarDecision {
            visible: true,
            reset_activity: true,
        }
    } else if i.idle >= TOOLBAR_IDLE {
        ToolbarDecision {
            visible: false,
            reset_activity: false,
        }
    } else {
        // 无活动但尚未超时：保持当前状态。
        ToolbarDecision {
            visible: i.was_visible,
            reset_activity: false,
        }
    }
}

/// 首帧尚未实测到工具条矩形时的兜底热区：上偏移 [`TOOLBAR_TOP_OFFSET`] 起、[`TOOLBAR_HEIGHT`]
/// 高的一条满宽带（与顶栏实际位置一致，否则首帧点顶栏会漏判）。
fn toolbar_fallback_rect() -> egui::Rect {
    egui::Rect::from_min_max(
        egui::pos2(0.0, TOOLBAR_TOP_OFFSET),
        egui::pos2(1.0e6, TOOLBAR_FALLBACK_HEIGHT),
    )
}

/// 顶栏 / 胶囊的上偏移：有标签条时让开 36 高（8 + 36 = 44）。
fn toolbar_top_offset(has_tabs: bool) -> f32 {
    if has_tabs {
        TOOLBAR_TOP_OFFSET + TAB_STRIP_HEIGHT
    } else {
        TOOLBAR_TOP_OFFSET
    }
}

/// 渲染窗口主体。`embedded` 分支（集成不支持多窗口时的兜底）退化为一个 egui 窗口承载同样内容。
///
/// # 浮层，而不是面板（缺陷「隐现挪动/缩放画面」的根除）
///
/// 标签条、控制中心、下拉面板、重连提示、统计角标一律是 `egui::Area` 浮层，**不参与布局**：
/// 画面矩形只由窗口尺寸与缩放档位决定。于是浮层隐现既不改变 `Fit` 档的画面尺寸，也不上移固定档
/// 的画面原点——**别再改回面板**。
///
/// # 顶部只画一个浮层
///
/// 展开 → 一条 48 高的玻璃胶囊（控制中心）；收起 / 自动隐藏 → 一枚 28 高的延迟胶囊。两者互斥、
/// 上缘位置一致（8 / 44），不要同时画出来。
///
/// # 层次（01 §4.4.0）
///
/// 标签条（36）→ 控制中心胶囊（48，y = 8 / 44）→ 下拉面板（y = 胶囊底 + 8）→ 重连提示条 →
/// 画面 → 统计角标 → 右侧文件/剪贴板面板。
#[expect(
    clippy::too_many_lines,
    reason = "窗口主体按「中央画面 / 标签条 / 顶栏 / 面板 / 重连条 / 侧栏 / 统计角标」顺序铺陈，拆分只会把同一组参数反复传递"
)]
fn render(
    v: &mut RemoteView,
    ctx: &egui::Context,
    session: &SessionHandle,
    sessions: &Arc<SessionViews>,
    active: &ActiveSessionInfo,
    state: &RemoteUiState,
    embedded: bool,
) {
    if embedded {
        egui::Window::new("远程控制")
            .id(egui::Id::new("session_window_embedded"))
            .default_size([900.0, 620.0])
            .show(ctx, |ui| {
                // 嵌入模式没有独立视口：顶栏直接按窗口内容宽度判档，面板紧跟其后（不用 Area 锚定）。
                let tier = ToolbarTier::of(ui.available_width());
                if v.toolbar_collapsed {
                    collapsed_pill(ui, v, state);
                } else if v.toolbar_visible {
                    let bar = theme::toolbar_frame(ui.style()).show(ui, |ui| {
                        control_center(ui, v, session, sessions, state, active, tier);
                    });
                    v.toolbar_rect = Some(bar.response.rect);
                }
                if let Some(kind) = v.panel {
                    theme::panel_frame(ui.style()).show(ui, |ui| {
                        ui.set_width(panel_width(kind));
                        panel_body(ui, v, session, sessions, state, active, kind);
                    });
                }
                if v.reconnect_note.is_some() {
                    theme::card_frame(ui.style()).show(ui, |ui| {
                        reconnect_strip(ui, v, session);
                    });
                }
                if v.side_panel_open {
                    side_contents(ui, v, session, state, active);
                }
                scene(ui, v, session, active);
            });
        return;
    }

    // 画面先铺满整块中央区域（浮层不影响它的可用矩形）。
    egui::CentralPanel::default()
        .frame(theme::scene_frame(&ctx.style()))
        .show(ctx, |ui| scene(ui, v, session, active));

    // ① 会话标签条：多会话时贴顶全宽（36 高）。单会话整条隐藏，保持画面干净。
    let has_tabs = state.sessions.len() > 1;
    if has_tabs {
        tab_strip(ctx, v, session, sessions, state);
    } else {
        v.tab_strip_rect = None;
    }

    // ② 控制中心 / 折叠胶囊：互斥，上缘位置一致。
    let top = toolbar_top_offset(has_tabs);
    let tier = ToolbarTier::of(ctx.screen_rect().width());
    let rect = if !v.toolbar_collapsed && v.toolbar_visible {
        let bar = egui::Area::new(egui::Id::new("session_control_center"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, top))
            .show(ctx, |ui| {
                theme::toolbar_frame(ui.style()).show(ui, |ui| {
                    control_center(ui, v, session, sessions, state, active, tier);
                });
            });
        bar.response.rect
    } else {
        // 点胶囊即展开（`expand_toolbar`），计时也随之重置。
        let pill = egui::Area::new(egui::Id::new("session_toolbar_pill"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, top))
            .show(ctx, |ui| collapsed_pill(ui, v, state));
        pill.response.rect
    };
    // 热区 = 当前那个浮层的实测矩形（顶栏或胶囊）。
    v.toolbar_rect = Some(rect);

    // ③ 下拉面板：胶囊正下方 8px、与胶囊同轴居中。
    control_panel(
        ctx,
        v,
        session,
        sessions,
        state,
        active,
        top + TOOLBAR_HEIGHT + PANEL_GAP,
    );

    // ④ 重连提示浮在顶栏下方（同为浮层：它出现/消失也不该挪动画面）。
    if v.reconnect_note.is_some() {
        egui::Area::new(egui::Id::new("session_reconnect"))
            .order(egui::Order::Foreground)
            .anchor(
                egui::Align2::CENTER_TOP,
                egui::vec2(0.0, top + TOOLBAR_HEIGHT + PANEL_GAP),
            )
            .show(ctx, |ui| {
                theme::card_frame(ui.style()).show(ui, |ui| {
                    reconnect_strip(ui, v, session);
                });
            });
    }

    if v.side_panel_open {
        // 侧栏是**面板**（而不是浮层）：它确实要占据右侧一条，画面随之变窄——这是用户主动展开的
        // 结果，不是浮层那种隐现。标题栏自带关闭按钮，避免用户只能再点一次面板里的开关。
        egui::SidePanel::right("session_side")
            .resizable(true)
            .default_width(300.0)
            .frame(theme::card_frame(&ctx.style()))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    widgets::inline_title(ui, Icon::Download, "文件与剪贴板");
                    widgets::right_row_sized(ui, 28.0, |ui| {
                        if widgets::icon_button(ui, Icon::Close, "关闭侧栏").clicked() {
                            v.side_panel_open = false;
                        }
                    });
                });
                ui.add_space(6.0);
                widgets::divider(ui);
                ui.add_space(6.0);
                side_contents(ui, v, session, state, active);
            });
    }

    // 关键帧请求速率：管理面只累计计数，这里按累计值差分每秒结算一次（与帧率同款）。
    // 只有控制器会发关键帧请求；被控端保持 0，角标里不显示。
    if active.role == SessionRole::Controller {
        let total = state
            .keyframe_requests
            .iter()
            .copied()
            .fold(0_u32, u32::saturating_add);
        v.poll_keyframe_rate(total, Instant::now());
    }

    // 模态弹层（锁屏确认）与下拉面板打开时不画统计角标：两者都要独占视线（面板会盖住角标）。
    if v.stats_overlay && v.panel.is_none() && !v.confirm_lock {
        stats_overlay(ctx, v, active, state);
    }
}

/// 会话标签条（多会话时才出现）：贴顶全宽 36 高，`glass_fill` 底 + 底部 1px `divider`。
///
/// 标签条的激活态表达的是**本窗口会话**（不是引擎焦点）：焦点由标签上的 6px 圆点表达。
/// 被控会话的标签禁用（没有独立窗口可切），只带「被控」文字与解释性 tooltip。
fn tab_strip(
    ctx: &egui::Context,
    v: &mut RemoteView,
    session: &SessionHandle,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
) {
    let p = theme::palette(ctx.style().as_ref());
    let width = ctx.screen_rect().width();
    let area = egui::Area::new(egui::Id::new("session_tab_strip"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::LEFT_TOP, egui::vec2(0.0, 0.0))
        .show(ctx, |ui| {
            let frame = theme::tab_strip_frame(ui.style()).show(ui, |ui| {
                // Area 按内容自适应宽度：不显式给宽，条就不会铺满窗口。
                ui.set_min_size(egui::vec2(width, TAB_STRIP_HEIGHT));
                egui::ScrollArea::horizontal()
                    .id_salt("session_tab_strip_scroll")
                    .scroll_bar_visibility(
                        egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                    )
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            for summary in &state.sessions {
                                session_tab(ui, session, sessions, summary, &p);
                            }
                        });
                    });
            });
            // 底部 1px divider（`Frame` 只能四边描边，画不出「只有底边」）。
            let rect = frame.response.rect;
            ui.painter().line_segment(
                [
                    egui::pos2(rect.left(), rect.bottom() - 0.5),
                    egui::pos2(rect.right(), rect.bottom() - 0.5),
                ],
                egui::Stroke::new(1.0_f32, p.divider),
            );
        });
    v.tab_strip_rect = Some(area.response.rect);
}

/// 标签条里的单个标签（02 §5.2）：状态点 7 + 名称（截断）+（被控）「被控」+（焦点且非本窗口）
/// 6px 圆点 + ✕（仅激活或悬停时显示，位置常驻避免悬停跳宽）。
fn session_tab(
    ui: &mut Ui,
    own_session: &SessionHandle,
    sessions: &Arc<SessionViews>,
    summary: &SessionSummary,
    p: &theme::Palette,
) {
    let is_own = summary.session_id == own_session.id();
    let controlled = summary.role == SessionRole::Controlled;
    let name_font = FontId::new(12.5, egui::FontFamily::Proportional);
    let show_focus = summary.focused && !is_own;
    // 固定开销：左 12 + 点 7 + 间隔 6 +（被控）26 +（焦点点）12 + ✕ 18 + 右 12。
    let fixed: f32 = 12.0
        + 7.0
        + 6.0
        + if controlled { 26.0 } else { 0.0 }
        + if show_focus { 12.0 } else { 0.0 }
        + 18.0
        + 12.0;
    let max_name = (220.0 - fixed).max(60.0);
    let name = widgets::truncate_to_width(ui.painter(), &summary.peer_name, &name_font, max_name);
    let name_w = ui
        .painter()
        .layout_no_wrap(name.clone(), name_font.clone(), p.text)
        .size()
        .x;
    let width = (fixed + name_w).min(220.0);
    // 被控标签禁用：只收 hover，不响应点击（点了没画面变化 = 用户以为坏了）。
    let sense = if controlled {
        egui::Sense::hover()
    } else {
        egui::Sense::click()
    };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, TAB_STRIP_HEIGHT), sense);
    if is_own {
        // 激活（本窗口）：底 surface + 顶部 2px accent（品牌渐变）。
        ui.painter().rect_filled(rect, 0.0, p.surface);
        theme::brand_fill(
            ui.painter(),
            Rect::from_min_size(rect.min, egui::vec2(rect.width(), 2.0)),
            0.0,
            p.brand_from,
            p.brand_to,
        );
    } else if resp.hovered() && !controlled {
        ui.painter().rect_filled(rect, 0.0, p.surface_alt);
    }
    // 标签之间的 1px 分隔（上下各留 6，不贴满 36 高）。
    ui.painter().line_segment(
        [
            egui::pos2(rect.right() - 0.5, rect.top() + 6.0),
            egui::pos2(rect.right() - 0.5, rect.bottom() - 6.0),
        ],
        egui::Stroke::new(1.0_f32, p.divider),
    );

    let mut inner = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect.shrink2(egui::vec2(12.0, 0.0)))
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    inner.spacing_mut().item_spacing.x = 6.0;
    let (dot, _) = inner.allocate_exact_size(egui::vec2(7.0, 7.0), egui::Sense::hover());
    inner
        .painter()
        .circle_filled(dot.center(), 3.5, widgets::session_dot_color(summary, p));
    let text_color = if is_own || (resp.hovered() && !controlled) {
        p.text
    } else {
        p.text_weak
    };
    let font = if is_own {
        icons::heading_font(12.5)
    } else {
        name_font
    };
    inner.label(RichText::new(name).font(font).color(text_color));
    if controlled {
        inner.label(RichText::new("被控").size(11.0).color(p.warn));
    }
    if show_focus {
        let (dot, _) = inner.allocate_exact_size(egui::vec2(6.0, 6.0), egui::Sense::hover());
        inner.painter().circle_filled(dot.center(), 3.0, p.accent);
    }
    if !controlled
        && (is_own || resp.hovered())
        && widgets::chip_close_button(&mut inner, p, "断开此会话（不影响其它会话）").clicked()
    {
        own_session.manager().abort_session(&summary.session_id);
    }

    if controlled {
        resp.on_hover_text("被控会话没有独立窗口；切换焦点后请看主窗口顶部的被控横幅");
        return;
    }
    if resp.clicked() {
        if is_own {
            // 点本窗口自己的标签：只把引擎焦点对齐过来（不能走 `activate` 去锁同一个视图）。
            own_session.focus();
        } else {
            sessions.activate(
                ui.ctx(),
                own_session.manager(),
                &summary.session_id,
                summary.role,
            );
        }
    }
    resp.on_hover_text("Ctrl+Tab 切换 · Ctrl+Shift+Tab 反向 · Ctrl+1…9 直达");
}

/// 控制中心顶栏内容（`ui` 位于 `theme::toolbar_frame` 之内）。
///
/// 从左到右：状态簇 │ 6 个栏目 │ 全屏 + 退出。四档渲染（[`ToolbarTier`]）在渲染前就定好——
/// `Area` 不会换行，事后补救来不及。
fn control_center(
    ui: &mut Ui,
    v: &mut RemoteView,
    session: &SessionHandle,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
    tier: ToolbarTier,
) {
    let p = theme::palette(ui.style());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(BAR_ITEM_SPACING, 4.0);
        status_cluster(ui, v, session, sessions, state, active, tier, &p);
        widgets::toolbar_divider(ui);
        category_buttons(ui, v, state, tier);
        widgets::toolbar_divider(ui);
        // 常驻动作：全屏（图标 toggle）+ 退出（Danger **文字**按钮——破坏性动作不能图标-only）。
        if widgets::toolbar_toggle(
            ui,
            Icon::Fullscreen,
            v.fullscreen,
            "切换全屏（F11；全屏时 Esc 退出）",
        )
        .clicked()
        {
            v.fullscreen = !v.fullscreen;
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(v.fullscreen));
        }
        if widgets::button_sized(ui, "退出", None, widgets::ButtonKind::Danger, 32.0, 13.0)
            .on_hover_text("结束本次远程会话")
            .clicked()
        {
            session.abort();
        }
    });
}

/// 状态簇：状态点（+ 状态文字）· 延迟胶囊 ·（路径文字）· 模式徽标 ·（仅观看）请求控制。
#[expect(
    clippy::too_many_arguments,
    reason = "状态簇读的是同一份会话上下文；参数与 `control_center` 一致才好看懂"
)]
fn status_cluster(
    ui: &mut Ui,
    v: &mut RemoteView,
    session: &SessionHandle,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
    tier: ToolbarTier,
    p: &theme::Palette,
) {
    // 状态点：延迟已知时按延迟上色（一眼看出链路好坏），否则用弱色；悬停给状态文字。
    let dot = state.latency_ms.map_or(p.text_weak, latency_color);
    let (dot_rect, dot_resp) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().circle_filled(dot_rect.center(), 4.0, dot);
    dot_resp.on_hover_text(state_label(active.state));
    if tier.shows_state_text() {
        ui.label(
            RichText::new(state_label(active.state))
                .size(12.0)
                .color(p.text_weak),
        );
    }
    // 延迟胶囊：无延迟时显示「延迟 —」，形状与有值时一致（不因一次心跳丢包跳大小）。
    let (text, color) = state.latency_ms.map_or_else(
        || ("延迟 —".to_owned(), p.text_weak),
        |ms| (format!("{ms} ms"), latency_color(ms)),
    );
    let pill_tip = match (state.transport, state.latency_ms) {
        (Some(path), Some(ms)) => format!("{} · {ms} ms", transport_label(path)),
        (Some(path), None) => transport_label(path).to_owned(),
        (None, Some(ms)) => format!("延迟 {ms} ms"),
        (None, None) => "延迟 —".to_owned(),
    };
    latency_pill(ui, &text, color, p.accent_dim, &pill_tip);
    if tier.shows_path_text() {
        if let Some(path) = state.transport {
            // 唯一给「直连」的额外颜色：P2P 直连用 teal，其余弱色。
            let color = if path == TransportPath::Direct {
                p.teal
            } else {
                p.text_weak
            };
            ui.label(RichText::new(transport_label(path)).size(11.5).color(color));
        }
    }
    // 非「完全控制」模式常驻显示模式徽标：否则用户会以为画面点不动是坏了。
    if active.mode != RemoteMode::Control {
        let tip = if active.mode == RemoteMode::ViewOnly {
            "仅观看：键鼠输入不会发送到远端；「交互」面板里可请求控制"
        } else {
            "仅文件传输：不传输画面，也不会发送键鼠输入"
        };
        widgets::badge(
            ui,
            mode_short(active.mode),
            widgets::Tone::Accent,
            Some(Icon::Shield),
        )
        .on_hover_text(tip);
    }
    // 仅观看时给显式升级入口（T1 常驻；窄档从「交互」面板进，避免顶栏溢出）。
    if active.mode == RemoteMode::ViewOnly
        && tier == ToolbarTier::Full
        && widgets::button_sized(
            ui,
            "请求控制",
            Some(Icon::Shield),
            widgets::ButtonKind::Secondary,
            26.0,
            12.0,
        )
        .on_hover_text("结束当前仅观看会话并重新请求「完全控制」；对方需要再次确认接入")
        .clicked()
    {
        request_control(v, session, sessions, state, active);
    }
}

/// 延迟胶囊：高 22、圆角 11、`accent_dim` 底、12 号 `latency_color` 文字。
fn latency_pill(ui: &mut Ui, text: &str, color: Color32, bg: Color32, tip: &str) {
    let font = FontId::new(12.0, egui::FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, color);
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(galley.size().x + 16.0, 22.0),
        egui::Sense::hover(),
    );
    ui.painter().rect_filled(rect, CornerRadius::same(11), bg);
    ui.painter().galley(
        egui::pos2(
            rect.center().x - galley.size().x / 2.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        color,
    );
    resp.on_hover_text(tip);
}

/// 六个栏目按钮（窄档降级见 02 §6.2：T3 只留图标、T4 把「交互」「工具」收进「更多」）。
fn category_buttons(ui: &mut Ui, v: &mut RemoteView, state: &RemoteUiState, tier: ToolbarTier) {
    let displays = v.displays();
    let display_disabled = displays.len() <= 1;
    let display_reason = if displays.is_empty() {
        "对端尚未上报显示器列表"
    } else {
        "仅一台显示器"
    };
    let items: [(ControlPanelKind, &str, Icon); 6] = [
        (ControlPanelKind::Display, "显示屏", Icon::Displays),
        (ControlPanelKind::Quality, "画质", Icon::Sparkle),
        (ControlPanelKind::Window, "窗口", Icon::Window),
        (ControlPanelKind::Sound, "声音", Icon::Speaker),
        (ControlPanelKind::Interact, "交互", Icon::Mouse),
        (ControlPanelKind::Tools, "工具", Icon::Wrench),
    ];
    let icon_only = !tier.shows_category_text();
    let overflow = tier == ToolbarTier::Overflow;
    for (idx, (kind, label, icon)) in items.iter().enumerate() {
        // T4：只留前 4 个栏目，「交互」「工具」进「更多」。
        if overflow && idx >= 4 {
            break;
        }
        let tip = category_tip(*kind, v, state, &displays);
        let disabled =
            (*kind == ControlPanelKind::Display && display_disabled).then_some(display_reason);
        let active = v.panel == Some(*kind);
        // 声音栏目的图标跟随开关：关掉转发时换成带叉的喇叭（比只靠 tooltip 更早被看见）。
        let icon = match kind {
            ControlPanelKind::Sound if !v.audio_enabled => Icon::SpeakerMuted,
            _ => *icon,
        };
        if category_button(ui, icon, label, &tip, icon_only, active, disabled) {
            v.panel = if active { None } else { Some(*kind) };
        }
    }
    if overflow {
        let active = v.panel == Some(ControlPanelKind::More);
        if category_button(
            ui,
            Icon::More,
            "更多",
            "更多：交互 / 工具",
            icon_only,
            active,
            None,
        ) {
            v.panel = if active {
                None
            } else {
                Some(ControlPanelKind::More)
            };
        }
    }
}

/// 栏目按钮的 tooltip：**必须带当前值摘要**——T3 起按钮只剩图标，tooltip 是唯一的信息通道。
fn category_tip(
    kind: ControlPanelKind,
    v: &RemoteView,
    state: &RemoteUiState,
    displays: &[rust_tunnel_remote::DisplayInfo],
) -> String {
    let current = v
        .selected_display()
        .or_else(|| displays.first().map(|d| d.id));
    let display_name = current
        .and_then(|id| displays.iter().find(|d| d.id == id))
        .map_or("—", |d| d.name.as_str());
    let _ = state;
    match kind {
        ControlPanelKind::Display => format!("显示屏（{display_name}）"),
        ControlPanelKind::Quality => {
            format!("画质（{} · {} fps）", v.quality.label(), v.frame_rate())
        }
        ControlPanelKind::Window => format!("窗口（{}）", v.scale.label()),
        ControlPanelKind::Sound => format!("声音（{}）", if v.audio_enabled { "开" } else { "关" }),
        ControlPanelKind::Interact => "交互".to_owned(),
        ControlPanelKind::Tools => "工具".to_owned(),
        ControlPanelKind::More => "更多".to_owned(),
    }
}

/// 单个栏目按钮：高 32、圆角 10、内边距 8、图标 16（+ 间距 5 + 文字 12.5）。
///
/// 激活（对应面板展开）= `accent_dim` 底 + 图标/文字 `accent` + 底缘 2px `accent` 指示线
/// （宽 = 按钮宽 − 16）。禁用时 `text_disabled` 且只给 `on_disabled_hover_text` 说明原因。
fn category_button(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    tip: &str,
    icon_only: bool,
    active: bool,
    disabled: Option<&str>,
) -> bool {
    let p = theme::palette(ui.style());
    let font = FontId::new(12.5, egui::FontFamily::Proportional);
    let label_w = if icon_only {
        0.0
    } else {
        ui.painter()
            .layout_no_wrap(label.to_owned(), font.clone(), p.text)
            .size()
            .x
            + 5.0
    };
    let width = if icon_only {
        32.0
    } else {
        8.0 + 16.0 + label_w + 8.0
    };
    let mut clicked = false;
    // 不用 `add_enabled_ui(false)`：禁用 Ui 会把自绘输出整体再压一层透明度，`text_disabled`
    // 叠上去后图标几乎看不见（截图评审实测）。这里直接用 `Sense::hover` 表达"不可点"，
    // 用满不透明度的 `text_disabled` 画图标，并把原因放进悬停提示。
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(width, 32.0),
        if disabled.is_some() {
            egui::Sense::hover()
        } else {
            egui::Sense::click()
        },
    );
    let radius = CornerRadius::same(10);
    if active {
        ui.painter().rect_filled(rect, radius, p.accent_dim);
    } else if resp.hovered() && disabled.is_none() {
        ui.painter().rect_filled(rect, radius, p.surface_alt);
    }
    let fg = if disabled.is_some() {
        p.text_disabled
    } else if active {
        p.accent
    } else if resp.hovered() {
        p.text
    } else {
        p.text_weak
    };
    let icon_x = if icon_only {
        rect.center().x - 8.0
    } else {
        rect.left() + 8.0
    };
    icons::paint(
        ui.painter(),
        Rect::from_min_size(
            egui::pos2(icon_x, rect.center().y - 8.0),
            egui::vec2(16.0, 16.0),
        ),
        icon,
        fg,
        1.6,
    );
    if !icon_only {
        ui.painter().text(
            egui::pos2(rect.left() + 8.0 + 16.0 + 5.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            font,
            fg,
        );
    }
    if active {
        // 底缘 2px 指示线：宽 = 按钮宽 − 16（左右各内缩 8）。
        let bar = Rect::from_min_size(
            egui::pos2(rect.left() + 8.0, rect.bottom() - 2.0),
            egui::vec2(rect.width() - 16.0, 2.0),
        );
        ui.painter()
            .rect_filled(bar, CornerRadius::same(1), p.accent);
    }
    if resp.has_focus() {
        widgets::paint_focus_ring(ui.painter(), rect, 10, &p);
    }
    if disabled.is_none() && resp.clicked() {
        clicked = true;
    }
    let _ = if let Some(reason) = disabled {
        resp.on_hover_text(reason)
    } else {
        resp.on_hover_text(tip)
    };
    clicked
}

/// 下拉面板宽度（01 §4.4.3）。
fn panel_width(kind: ControlPanelKind) -> f32 {
    match kind {
        ControlPanelKind::Display | ControlPanelKind::Sound | ControlPanelKind::Interact => 300.0,
        ControlPanelKind::Quality => 372.0,
        ControlPanelKind::Window => 320.0,
        ControlPanelKind::Tools => 280.0,
        ControlPanelKind::More => 240.0,
    }
}

/// 控制中心的下拉面板：`Area` 锚 `CENTER_TOP`（与胶囊同轴居中，避免对齐按钮引入 1 帧错位）。
///
/// 关闭路径：再点同一栏目 / 点面板外 / `Esc`（`handle_shortcuts`）。点面板外时**不算**点在
/// 顶栏或标签条上——那些是栏目按钮自己的地盘（点它们是切换或关闭面板，不是「点外面」）。
fn control_panel(
    ctx: &egui::Context,
    v: &mut RemoteView,
    session: &SessionHandle,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
    top: f32,
) {
    let Some(kind) = v.panel else {
        return;
    };
    let width = panel_width(kind);
    // 面板里有 ComboBox（窗口面板的三个下拉）：它的弹层是独立 `Area`，点弹层选项时指针**不在**
    // panel_rect 里。若那一帧也按「点面板外」处理，选一项就会把整个面板关掉——所以本帧开始前
    // 有弹层开着就跳过这次外点判定（下一帧弹层已关，再点外面才关面板）。
    let popup_open = ctx.memory(egui::Memory::any_popup_open);
    let area = egui::Area::new(egui::Id::new("session_control_panel"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, top))
        .show(ctx, |ui| {
            theme::panel_frame(ui.style()).show(ui, |ui| {
                ui.set_width(width);
                // 小窗口（最小 640×480）里「窗口」面板放不下：限高滚动，别让面板伸出屏幕。
                let max_h = (ctx.screen_rect().height() - top - 12.0).max(160.0);
                egui::ScrollArea::vertical()
                    .id_salt("session_control_panel_scroll")
                    .max_height(max_h)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        panel_body(ui, v, session, sessions, state, active, kind);
                    });
            });
        });
    let panel_rect = area.response.rect;
    let pressed = ctx.input(|i| i.pointer.any_pressed());
    let pos = ctx.input(|i| i.pointer.interact_pos());
    if !popup_open && pressed && pos.is_some_and(|pos| !panel_click_inside(v, pos, panel_rect)) {
        v.panel = None;
        ctx.request_repaint();
    }
}

/// 指针是否落在「面板自己的地盘」上（面板 / 顶栏 / 标签条）——用于「点面板外关闭」的判据。
fn panel_click_inside(v: &RemoteView, pos: egui::Pos2, panel_rect: egui::Rect) -> bool {
    panel_rect.contains(pos)
        || v.toolbar_rect.is_some_and(|bar| bar.contains(pos))
        || v.tab_strip_rect.is_some_and(|strip| strip.contains(pos))
}

/// 面板内容分派（六个栏目 + T4 的「更多」）。
fn panel_body(
    ui: &mut Ui,
    v: &mut RemoteView,
    session: &SessionHandle,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
    kind: ControlPanelKind,
) {
    match kind {
        ControlPanelKind::Display => panel_display(ui, v, session),
        ControlPanelKind::Quality => panel_quality(ui, v, session),
        ControlPanelKind::Window => panel_window(ui, v, session),
        ControlPanelKind::Sound => {
            panel_group_title(ui, "声音", true);
            panel_sound_rows(ui, v, session, state);
        }
        ControlPanelKind::Interact => {
            panel_group_title(ui, "交互", true);
            panel_interact_rows(ui, v, session, sessions, state, active);
        }
        ControlPanelKind::Tools => {
            panel_group_title(ui, "工具", true);
            panel_tools_rows(ui, v, session, state);
        }
        ControlPanelKind::More => {
            // T4：「交互」「工具」两组共用同一套行渲染（不复制第二份实现）。
            panel_group_title(ui, "交互", true);
            panel_interact_rows(ui, v, session, sessions, state, active);
            panel_group_title(ui, "工具", false);
            panel_tools_rows(ui, v, session, state);
        }
    }
}

/// 面板分组标题：12 `text_weak`，上外边距 12（首组 0），下外边距 6。
fn panel_group_title(ui: &mut Ui, title: &str, first: bool) {
    let p = theme::palette(ui.style());
    if first {
        ui.add_space(2.0);
    } else {
        ui.add_space(12.0);
    }
    ui.label(RichText::new(title).size(12.0).color(p.text_weak));
    ui.add_space(6.0);
}

/// 面板底部提示：11.5 `text_disabled`，上外边距 8。
fn panel_caption(ui: &mut Ui, text: &str) {
    let p = theme::palette(ui.style());
    ui.add_space(8.0);
    ui.add(egui::Label::new(RichText::new(text).size(11.5).color(p.text_disabled)).wrap());
}

/// 面板里的非控件说明行（11.5 `text_weak`，左内边距 16 与行文字对齐）。
fn panel_note(ui: &mut Ui, text: &str) {
    let p = theme::palette(ui.style());
    ui.horizontal(|ui| {
        ui.add_space(16.0);
        ui.add(egui::Label::new(RichText::new(text).size(11.5).color(p.text_weak)).wrap());
    });
}

/// 面板里的行式按钮（左对齐、左内边距 16 与行文字对齐）。
///
/// 返回是否点击。`tip` 用于可用态，`disabled_tip` 用于禁用态（禁用必须有原因说明）。
fn panel_action_row(
    ui: &mut Ui,
    label: &str,
    icon: Option<Icon>,
    kind: widgets::ButtonKind,
    enabled: bool,
    tip: &str,
    disabled_tip: &str,
) -> bool {
    let mut clicked = false;
    ui.horizontal(|ui| {
        ui.add_space(16.0);
        let resp = ui
            .add_enabled_ui(enabled, |ui| {
                if !enabled {
                    ui.set_opacity(0.45);
                }
                let resp = widgets::button(ui, label, icon, kind);
                if resp.clicked() {
                    clicked = true;
                }
                resp
            })
            .inner;
        if enabled {
            let _ = resp.on_hover_text(tip);
        } else {
            let _ = resp.on_disabled_hover_text(disabled_tip);
        }
    });
    clicked
}

/// 「显示屏」面板：显示器行式单选（名称 13 + 分辨率 / 主屏 11.5 + 选中 `Check`）。
fn panel_display(ui: &mut Ui, v: &mut RemoteView, session: &SessionHandle) {
    let p = theme::palette(ui.style());
    let displays = v.displays();
    panel_group_title(ui, "显示屏", true);
    if displays.is_empty() {
        panel_note(ui, "对端尚未上报显示器列表");
        return;
    }
    let current = v
        .selected_display()
        .or_else(|| displays.first().map(|d| d.id));
    let mut pick = None;
    for display in &displays {
        let selected = current == Some(display.id);
        let width = ui.available_width().max(120.0);
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 40.0), egui::Sense::click());
        if selected {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(8), p.accent_dim);
        } else if resp.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(8), p.surface_alt);
        }
        let name_color = if selected { p.accent } else { p.text };
        ui.painter().text(
            egui::pos2(rect.left() + 8.0, rect.top() + 12.0),
            egui::Align2::LEFT_CENTER,
            display.name.as_str(),
            FontId::new(13.0, egui::FontFamily::Proportional),
            name_color,
        );
        let mut sub = format!("{}×{}", display.width, display.height);
        if display.primary {
            sub.push_str(" · 主屏");
        }
        ui.painter().text(
            egui::pos2(rect.left() + 8.0, rect.top() + 28.0),
            egui::Align2::LEFT_CENTER,
            sub,
            FontId::new(11.5, egui::FontFamily::Proportional),
            p.text_weak,
        );
        if selected {
            icons::paint(
                ui.painter(),
                Rect::from_center_size(
                    egui::pos2(rect.right() - 16.0, rect.center().y),
                    egui::vec2(14.0, 14.0),
                ),
                Icon::Check,
                p.accent,
                1.6,
            );
        }
        if resp.clicked() {
            pick = Some(display.id);
        }
    }
    if let Some(id) = pick {
        v.set_selected_display(id, session);
        // 切屏后收起面板：用户要的是「看新屏」，不是继续盯着面板。
        v.panel = None;
    }
}

/// 「画质」面板：4 张预设卡 + 帧率上限 + 两个编码开关（01 §4.4.4）。
fn panel_quality(ui: &mut Ui, v: &mut RemoteView, session: &SessionHandle) {
    let p = theme::palette(ui.style());
    panel_group_title(ui, "画质", true);
    let content_w = ui.available_width().max(160.0);
    let gap = 8.0;
    let card_w = ((content_w - gap * 3.0) / 4.0).max(60.0);
    let mut picked = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for preset in QualityPreset::all() {
            if quality_card(ui, preset, card_w, v.quality == preset, &p) {
                picked = Some(preset);
            }
        }
    });
    if let Some(preset) = picked {
        v.set_quality(preset, session);
    }
    // 「原生」档的说明：控制端拿不到「对端是否允许原生」，所以不做禁用态，只在卡下说明。
    widgets::right_row_sized(ui, 16.0, |ui| {
        ui.label(
            RichText::new("需对端允许原生分辨率")
                .size(11.0)
                .color(p.text_disabled),
        );
    });
    ui.add_space(2.0);
    widgets::settings_row(ui, "帧率上限", None, |ui| {
        // 帧率是**上限**：QoS 闭环仍可在拥塞时降到 15。可选值只有 30 / 60。
        if let Some(fps) =
            widgets::segmented_compact(ui, v.frame_rate(), &[(30u8, "30"), (60u8, "60")])
        {
            v.set_frame_rate(fps, session);
        }
    });
    ui.add_space(4.0);
    widgets::divider(ui);
    // 控制端编码请求：只改**持久化镜像**，由父窗口的 `sync_display_prefs` 回写 gui.toml
    // 并下发引擎。引擎在**会话开始时**读取这两个请求，故只对下一次连接生效。
    let mut h265 = v.prefer_h265;
    let env_note = crate::remote::h265_disabled_by_env()
        .then_some("（当前被环境变量 RUST_TUNNEL_DISABLE_H265 强制关闭）");
    if widgets::switch_row_with_note(
        ui,
        "优先 H.265/HEVC",
        Some("双方硬件都支持时省 25–50% 码率；缺能力自动回退 H.264 → VP9"),
        env_note,
        &mut h265,
    ) {
        v.prefer_h265 = h265;
    }
    widgets::switch_row(
        ui,
        "文字优先（4:4:4）",
        Some("请求对端用 4:4:4 编码（色度不子采样、文字彩边最少）；需对端允许且双方支持"),
        &mut v.prefer_444,
    );
    panel_caption(ui, "下次连接生效");
}

/// 画质预设卡（01 §4.4.4）：宽 80 / 高 76 / 圆角 12；选中 = `accent_dim` 底 + 1.5px `accent`
/// 描边 + 右上勾点。
fn quality_card(
    ui: &mut Ui,
    preset: QualityPreset,
    width: f32,
    selected: bool,
    p: &theme::Palette,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 76.0), egui::Sense::click());
    let radius = CornerRadius::same(12);
    if selected {
        ui.painter().rect_filled(rect, radius, p.accent_dim);
        ui.painter().rect_stroke(
            rect,
            radius,
            Stroke::new(1.5_f32, p.accent),
            StrokeKind::Inside,
        );
    } else {
        let fill = if resp.hovered() {
            p.surface_alt
        } else {
            p.surface_raised
        };
        let edge = if resp.hovered() {
            p.stroke_strong
        } else {
            p.stroke
        };
        ui.painter().rect_filled(rect, radius, fill);
        ui.painter()
            .rect_stroke(rect, radius, Stroke::new(1.0_f32, edge), StrokeKind::Inside);
    }
    let opts = preset.options();
    let name_color = if selected { p.accent } else { p.text };
    let name_font = if selected {
        icons::heading_font(12.5)
    } else {
        FontId::new(12.5, egui::FontFamily::Proportional)
    };
    ui.painter().text(
        egui::pos2(rect.center().x, rect.top() + 18.0),
        egui::Align2::CENTER_CENTER,
        preset.label(),
        name_font,
        name_color,
    );
    // 码率文案取自 `QualityPreset::options()`（不新造数字）；原生档写「最高码率」。
    let bitrate = if preset == QualityPreset::Native {
        "最高码率".to_owned()
    } else if opts.target_bitrate_kbps >= 1000 {
        format!("{} Mbps", opts.target_bitrate_kbps / 1000)
    } else {
        format!("{} kbps", opts.target_bitrate_kbps)
    };
    ui.painter().text(
        egui::pos2(rect.center().x, rect.top() + 40.0),
        egui::Align2::CENTER_CENTER,
        bitrate,
        FontId::new(11.0, egui::FontFamily::Proportional),
        p.text_weak,
    );
    ui.painter().text(
        egui::pos2(rect.center().x, rect.top() + 58.0),
        egui::Align2::CENTER_CENTER,
        format!("{} fps", opts.max_fps),
        FontId::new(11.0, egui::FontFamily::Proportional),
        p.text_disabled,
    );
    if selected {
        let center = egui::pos2(rect.right() - 14.0, rect.top() + 14.0);
        ui.painter().circle_filled(center, 7.0, p.accent);
        icons::paint(
            ui.painter(),
            Rect::from_center_size(center, egui::vec2(10.0, 10.0)),
            Icon::Check,
            p.on_accent,
            1.6,
        );
    }
    resp.clicked()
}

/// 「窗口」面板：尺寸 / 缩放 / 放大增强与算法 / 锐化强度 / 全屏 / 收起 / 自动隐藏 / 隐藏窗口。
#[expect(
    clippy::too_many_lines,
    reason = "九项都读写同一组 RemoteView 字段，按项拆函数只会把 v/session 反复传一遍"
)]
fn panel_window(ui: &mut Ui, v: &mut RemoteView, session: &SessionHandle) {
    panel_group_title(ui, "窗口", true);
    let sizes: Vec<_> = WindowSize::ALL.iter().map(|s| (*s, s.label())).collect();
    if let Some(picked) = widgets::select_row(ui, "窗口尺寸", None, v.window_size, &sizes) {
        // 改档即重算内尺寸并锁死（`size_initialized`），下一帧 `patch` 会下发。
        v.window_size = picked;
        let monitor = ui.ctx().input(|i| i.viewport().monitor_size);
        v.inner_size = v.desired_inner(monitor, ui.ctx().pixels_per_point());
        v.size_initialized = true;
    }
    let scales: Vec<_> = ViewScale::ALL.iter().map(|s| (*s, s.label())).collect();
    if let Some(picked) = widgets::select_row(ui, "缩放档", None, v.scale, &scales) {
        v.scale = picked;
    }
    let hint = match v.scale {
        ViewScale::Fit => "等比铺满窗口（可放大可缩小）",
        ViewScale::FitNoUpscale => "只缩不放：窗口更大时按 1:1 居中留白",
        _ => "按物理像素，100% = 不缩放；超出窗口时中键拖拽平移",
    };
    panel_note(ui, hint);
    // 放大增强：只影响本机 GPU 上屏，1:1 与缩小时着色器自动不生效。
    widgets::switch_row(
        ui,
        "放大时增强",
        Some("远端画面被放大时做 FSR1 / CAS 增强；1:1 与缩小时自动不生效"),
        &mut v.sharpen,
    );
    // 放大算法：关闭增强时选算法无意义 → 禁用（让「当前不生效」可见）。
    let modes: Vec<_> = crate::prefs::UpscaleMode::ALL
        .iter()
        .map(|m| (*m, m.label()))
        .collect();
    let ir = ui.add_enabled_ui(v.sharpen, |ui| {
        widgets::select_row(ui, "放大算法", None, v.upscale_mode, &modes)
    });
    if let Some(mode) = ir.inner {
        v.upscale_mode = mode;
    }
    if !v.sharpen {
        let _ = ir.response.on_disabled_hover_text("需先开启「放大时增强」");
    }
    // 锐化强度：关闭时禁用但**保留数值**（下次打开不用重调）。
    let mut strength = v.sharpen_strength;
    let ir = ui.add_enabled_ui(v.sharpen, |ui| {
        widgets::slider_row(
            ui,
            "锐化强度",
            None,
            &mut strength,
            0..=100,
            "%",
            "默认 42%；过高会让文字出现描边感",
        )
    });
    if ir.inner {
        v.sharpen_strength = strength;
    }
    if !v.sharpen {
        let _ = ir.response.on_disabled_hover_text("需先开启「放大时增强」");
    }
    ui.add_space(4.0);
    widgets::divider(ui);
    // 全屏：等价于顶栏的全屏图标按钮。
    let mut fullscreen = v.fullscreen;
    if widgets::switch_row(
        ui,
        "全屏",
        Some("F11 切换；全屏时 Esc 退出"),
        &mut fullscreen,
    ) {
        v.fullscreen = fullscreen;
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::Fullscreen(fullscreen));
    }
    // 收起工具条：走一对方法而不是裸改字段（展开还要置可见并重置自动隐藏计时）。
    let mut collapsed = v.toolbar_collapsed;
    if widgets::switch_row(
        ui,
        "收起工具条",
        Some("只显示延迟胶囊；点它可展开"),
        &mut collapsed,
    ) {
        if collapsed {
            v.collapse_toolbar();
        } else {
            v.expand_toolbar();
        }
    }
    // 自动隐藏只作用于展开态（收起态本来就不参与），收起期间禁用并说明原因。
    let autohide_hint = if v.toolbar_collapsed {
        "收起工具条时不生效"
    } else {
        "静止后淡出；移到窗口上缘召回"
    };
    ui.add_enabled_ui(!v.toolbar_collapsed, |ui| {
        widgets::switch_row(
            ui,
            "工具条自动隐藏",
            Some(autohide_hint),
            &mut v.toolbar_autohide,
        );
    });
    if panel_action_row(
        ui,
        "隐藏此窗口",
        Some(Icon::ChevronDown),
        widgets::ButtonKind::Secondary,
        true,
        "隐藏窗口但保留会话；可在主窗口「远程」页或标签条召回",
        "",
    ) {
        hide_window(ui.ctx(), v, session);
    }
}

/// 「声音」面板的行（声音转发 + 状态行 + 播放音量）。「更多」面板复用同一套。
fn panel_sound_rows(
    ui: &mut Ui,
    v: &mut RemoteView,
    session: &SessionHandle,
    state: &RemoteUiState,
) {
    let available = state.audio_available;
    let reason = state
        .audio_reason
        .as_deref()
        .unwrap_or("本机或对端没有音频能力");
    let mut enabled = v.audio_enabled;
    let changed = ui
        .add_enabled_ui(available, |ui| {
            widgets::switch_row(
                ui,
                "声音转发",
                Some("关闭后本机静音，同时停止对端采集（省带宽）"),
                &mut enabled,
            )
        })
        .inner;
    if changed {
        v.audio_enabled = enabled;
        session.set_audio_enabled(enabled);
    }
    if !available {
        panel_note(ui, reason);
    }
    // 已请求但没在转发：被控端本地停止、设备故障或还没起播。
    if v.audio_enabled && !state.audio_enabled {
        let line = match state.audio_reason.as_deref() {
            Some(reason) => format!("已请求转发，但对端未在发送：{reason}"),
            None => "已请求转发，等待对端开始发送".to_owned(),
        };
        panel_note(ui, &line);
    }
    let mut volume = v.audio_volume;
    if widgets::slider_row(
        ui,
        "播放音量",
        None,
        &mut volume,
        0..=100,
        "%",
        "本机播放音量，不改变对端采集；静音请关「声音转发」",
    ) {
        v.audio_volume = volume;
        session.set_audio_volume(u32::from(volume));
    }
}

/// 「交互」面板的行（剪贴板 / 独占键盘 / 锁屏远端 / 请求控制）。「更多」面板复用同一套。
fn panel_interact_rows(
    ui: &mut Ui,
    v: &mut RemoteView,
    session: &SessionHandle,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
) {
    // 关同步就丢弃去重基线：下次开启会以当时的剪贴板重新开始，而不是补发关闭期间积压的变化。
    if widgets::switch_row(ui, "剪贴板自动同步", None, &mut v.clipboard_sync_enabled)
        && !v.clipboard_sync_enabled
    {
        v.clipboard_sync = None;
    }
    widgets::switch_row(
        ui,
        "独占键盘",
        Some("键盘事件全部发给远端；Ctrl/Cmd+Alt+Shift+K 退出"),
        &mut v.exclusive_keyboard,
    );
    ui.add_space(4.0);
    widgets::divider(ui);
    // 锁屏只在「完全控制」模式可用：仅观看/仅文件传输不该改变远端机器状态。
    let can_lock = active.mode == RemoteMode::Control;
    if panel_action_row(
        ui,
        "锁屏远端",
        Some(Icon::Lock),
        widgets::ButtonKind::Danger,
        can_lock,
        "锁定远端屏幕（会先弹出二次确认；锁屏后画面可能无法继续采集）",
        "仅『完全控制』模式可锁定远端屏幕",
    ) {
        // 锁屏不可逆 → 先弹确认框，由 `lock_confirm_modal` 在用户确认后才真正下发。
        v.confirm_lock = true;
        v.panel = None;
    }
    // 请求控制只在仅观看时出现（其它模式整行不渲染）。
    if active.mode == RemoteMode::ViewOnly
        && panel_action_row(
            ui,
            "请求控制",
            Some(Icon::Shield),
            widgets::ButtonKind::Secondary,
            true,
            "结束当前仅观看会话并重新请求「完全控制」；对方需要再次确认接入",
            "",
        )
    {
        request_control(v, session, sessions, state, active);
    }
}

/// 「工具」面板的行（侧栏 / 统计角标 / 测延迟 / 重试 P2P）。「更多」面板复用同一套。
fn panel_tools_rows(
    ui: &mut Ui,
    v: &mut RemoteView,
    session: &SessionHandle,
    state: &RemoteUiState,
) {
    widgets::switch_row(ui, "文件与剪贴板侧栏", None, &mut v.side_panel_open);
    widgets::switch_row(
        ui,
        "统计角标",
        Some("在画面右上角常显延迟 / fps / 码率"),
        &mut v.stats_overlay,
    );
    // 详细统计：角标关着时禁用（避免「勾了但看不到」）。
    let mut detail = v.stats_detail;
    let overlay_on = v.stats_overlay;
    let hint = if overlay_on {
        "三组指标：链路 / 被控端 / 画面"
    } else {
        "先开启统计角标"
    };
    let changed = ui
        .add_enabled_ui(overlay_on, |ui| {
            widgets::switch_row(ui, "详细统计", Some(hint), &mut detail)
        })
        .inner;
    if changed {
        v.stats_detail = detail;
    }
    ui.add_space(4.0);
    widgets::divider(ui);
    // 测延迟：点击后 1.2s 内按钮文字显示「已发送」（延迟读数在顶栏胶囊 / 角标更新）。
    let sent = v
        .ping_sent_at
        .is_some_and(|at| at.elapsed() < PING_FEEDBACK);
    let label = if sent { "已发送" } else { "测延迟" };
    if panel_action_row(
        ui,
        label,
        None,
        widgets::ButtonKind::Secondary,
        true,
        "立刻探测一次往返延迟",
        "",
    ) {
        session.ping();
        v.ping_sent_at = Some(Instant::now());
        ui.ctx().request_repaint_after(PING_FEEDBACK);
    }
    // 只在中继会话上出现：再点一次也只是「再试一次打洞」，不会打断会话。
    if state.transport == Some(TransportPath::Relay)
        && panel_action_row(
            ui,
            "立即重试 P2P",
            Some(Icon::Route),
            widgets::ButtonKind::Secondary,
            true,
            "立即尝试把会话升级到 P2P（当前走中继；失败不影响会话）",
            "",
        )
    {
        session.trigger_migration();
    }
}

/// 首次控制器会话的操作提示浮层（不抢焦点、不挡画面操作，点「知道了」后持久关闭）。
///
/// 放在底部居中；它是**可交互** `Area`（里面有按钮），`capture_input` 用
/// `layer_id_at(pos) == 面板层` 判定指针是否在画面上——点在提示上的按钮不会注入远端。
/// 面板 / 锁屏确认打开时不画（三层浮层叠一起会互相遮挡）。
fn session_hint(ctx: &egui::Context, v: &mut RemoteView, has_tabs: bool) {
    if v.session_hint_dismissed || v.confirm_lock || v.panel.is_some() {
        return;
    }
    let text = if has_tabs {
        "点击画面可操作远端；顶部控制中心可调画质 / 窗口 / 声音 / 交互；F11 全屏、Esc 退出全屏；\
         结束会话请用右上角「退出」。多会话时窗口顶部会出现标签条，Ctrl+Tab 切换。"
    } else {
        "点击画面可操作远端；顶部控制中心可调画质 / 窗口 / 声音 / 交互；F11 全屏、Esc 退出全屏；\
         结束会话请用右上角「退出」。"
    };
    let mut dismissed = false;
    egui::Area::new(egui::Id::new("session_first_hint"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -14.0))
        .show(ctx, |ui| {
            theme::card_frame(ui.style()).show(ui, |ui| {
                let p = theme::palette(ui.style());
                ui.set_max_width(560.0);
                ui.horizontal(|ui| {
                    icons::icon(ui, Icon::Info, 16.0, p.accent);
                    ui.add_space(2.0);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("操作提示")
                                .font(icons::heading_font(13.0))
                                .color(p.text),
                        );
                        ui.label(RichText::new(text).size(11.5).color(p.text_weak));
                    });
                    if widgets::button_sized(
                        ui,
                        "知道了",
                        None,
                        widgets::ButtonKind::Secondary,
                        26.0,
                        12.0,
                    )
                    .clicked()
                    {
                        dismissed = true;
                    }
                });
            });
        });
    if dismissed {
        v.session_hint_dismissed = true;
    }
}

/// 「请求控制」：从仅观看升级为完全控制（对同一对端重新发起连接请求）。
///
/// 目标 client_name 从在线客户端列表按展示名反查（`active.peer_name` 是展示名）；列表里
/// 找不到（对端刚离线 / 展示名变了）时用展示名兜底。先 `release_input` 再中断当前只读会话，
/// 并把重连目标更新成 Control——新会话若再断线，自动重连才会按完全控制重试。
fn request_control(
    v: &mut RemoteView,
    session: &SessionHandle,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
) {
    v.release_input(session);
    let target = resolve_peer_client_name(&state.peers, &active.peer_name);
    // 新会话会拿到新的 session_id（旧槽位随只读会话中止被回收），重连目标要记在
    // `SessionViews` 的连接意图里：新槽位出现时按目标客户端名认领，断线后才会按完全控制重连。
    sessions.note_connect_intent(&target, RemoteMode::Control);
    // 先结束当前只读会话再发起新请求：只中止这一条（`abort`），不动其它会话；放在
    // `request_connect` 之前，避免把刚发出的新请求的协商状态一并抹掉。
    session.abort();
    session.request_connect(&target, RemoteMode::Control);
}

/// 按展示名从在线客户端列表反查 `client_name`（查不到时用展示名兜底）。
fn resolve_peer_client_name(peers: &[RemotePeerInfo], peer_name: &str) -> String {
    peers
        .iter()
        .find(|peer| peer.display_name == peer_name)
        .map_or_else(|| peer_name.to_owned(), |peer| peer.client_name.clone())
}

/// 折叠态延迟胶囊（01 §4.4.5）：高 28、圆角 14、玻璃底 + shadow-2；内容 = 状态点 8 + 延迟文字
/// 12 + `ChevronDown` 12。
///
/// 它是**唯一读数**也是**展开入口**：延迟未知时显示 `延迟 —`（形状与有值时一致，不因一次心跳
/// 丢包而跳大小）。点它 = 展开控制中心（[`RemoteView::expand_toolbar`]），**不**打开面板。
fn collapsed_pill(ui: &mut Ui, v: &mut RemoteView, state: &RemoteUiState) {
    let p = theme::palette(ui.style());
    let dot = state.latency_ms.map_or(p.text_weak, latency_color);
    let (text, color) = state.latency_ms.map_or_else(
        || ("延迟 —".to_owned(), p.text_weak),
        |ms| (format!("{ms} ms"), latency_color(ms)),
    );
    if widgets::pill_button(ui, Some(dot), &text, color, "展开控制中心").clicked() {
        v.expand_toolbar();
    }
}

/// 锁屏二次确认弹层：工具条锁屏按钮只置 `confirm_lock`，由这里向用户确认后才真正下发。
///
/// 用 `egui::Modal` 与下拉面板同一套门控：模态期间 `capture_input` 直接返回（点击/按键不注入远端），
/// `should_close()` 消费 Esc（`handle_shortcuts` 在 `confirm_lock` 时不退出全屏），
/// `update_toolbar_visibility` 把弹层打开视为 `modal_open` 让顶栏保持可见。
fn lock_confirm_modal(ctx: &egui::Context, v: &mut RemoteView, session: &SessionHandle) {
    if !v.confirm_lock {
        return;
    }
    let mut confirmed = false;
    let mut cancelled = false;
    let resp = egui::Modal::new(egui::Id::new("session_lock_confirm")).show(ctx, |ui| {
        let p = theme::palette(ui.style());
        ui.set_width(400.0);
        ui.horizontal(|ui| {
            icons::icon(ui, Icon::Lock, 18.0, p.warn);
            ui.add_space(2.0);
            ui.label(
                RichText::new("锁定远端屏幕？")
                    .font(icons::heading_font(18.0))
                    .color(p.text),
            );
        });
        ui.add_space(8.0);
        widgets::info_bar(
            ui,
            widgets::Tone::Warn,
            None,
            "被控端会立即锁定屏幕；若被控端以 GUI 模式运行，锁屏后可能无法继续采集画面，\
             本会话可能需要重新连接才能恢复。",
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            widgets::right_row(ui, |ui| {
                if widgets::button(ui, "锁定", Some(Icon::Lock), widgets::ButtonKind::Danger)
                    .clicked()
                {
                    confirmed = true;
                }
                if widgets::button(ui, "取消", None, widgets::ButtonKind::Secondary).clicked() {
                    cancelled = true;
                }
            });
        });
    });
    if confirmed {
        session.lock_screen();
    }
    if confirmed || cancelled || resp.should_close() {
        v.confirm_lock = false;
        v.last_pointer_move = Instant::now();
    }
}

/// 重连提示条：文案 + 「立即重试 / 停止」（外层 frame 由调用方给）。
fn reconnect_strip(ui: &mut Ui, v: &mut RemoteView, session: &SessionHandle) {
    let Some(note) = v.reconnect_note.clone() else {
        return;
    };
    let warn = theme::palette(ui.style()).warn;
    ui.horizontal(|ui| {
        ui.colored_label(warn, note);
        if v.reconnect_active {
            if ui.button("立即重试").clicked() {
                if let Some(target) = v.reconnect.retry_now(Instant::now()) {
                    session.request_connect(&target.client_name, target.mode);
                }
            }
            if ui.button("停止").clicked() {
                v.reconnect.cancel();
                v.reconnect_note = None;
                v.reconnect_active = false;
            }
        }
    });
}

/// 会话窗口标题：非「完全控制」模式带上模式，避免用户忘了自己为什么点不动鼠标。
fn session_window_title(mode: RemoteMode, peer_name: &str, state: SessionState) -> String {
    let mode_suffix = match mode {
        RemoteMode::Control => "",
        RemoteMode::ViewOnly => "（仅观看）",
        RemoteMode::FileTransfer => "（仅文件传输）",
    };
    format!(
        "远程控制{mode_suffix} — {peer_name} · {}",
        state_label(state)
    )
}

/// 首帧未到时的等待阶段文案。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WaitingCopy {
    /// 主标题。
    title: &'static str,
    /// 副标题（补充说明）。
    subtitle: &'static str,
    /// 是否提供「取消连接」按钮。
    cancellable: bool,
}

/// 按会话状态给出首帧到达前的等待文案。
///
/// 纯函数、单独单测：过去首帧未到一律显示「正在接收远端画面 / 首帧到达后自动开始显示」，
/// 于是「等对方点允许」和「正在打洞」看起来完全一样，用户不知道卡在哪一步、也不知道能取消。
fn waiting_copy(state: SessionState) -> WaitingCopy {
    match state {
        SessionState::Negotiating => WaitingCopy {
            title: "等待对方确认接入…",
            subtitle: "对方需在约 45 秒内点击「允许」；超时未确认会自动取消本次连接",
            cancellable: true,
        },
        SessionState::Connecting => WaitingCopy {
            title: "正在建立安全通道…",
            subtitle: "正在尝试 P2P 直连 / 打洞 / 中继，通常只需几秒",
            cancellable: true,
        },
        SessionState::Active => WaitingCopy {
            title: "正在等待远端首帧",
            subtitle: "首帧到达后自动开始显示",
            cancellable: true,
        },
        SessionState::Ended => WaitingCopy {
            title: "会话已结束",
            subtitle: "正在收尾…",
            cancellable: false,
        },
    }
}

/// 首帧到达前的等待画面：按会话阶段显示文案 + 取消连接。
fn waiting_scene(
    ui: &mut Ui,
    v: &mut RemoteView,
    session: &SessionHandle,
    active: &ActiveSessionInfo,
) {
    let p = theme::palette(ui.style());
    let copy = waiting_copy(active.state);
    let size = ui.available_size();
    // 竖向居中，且顶部至少让开控制中心胶囊（8 + 48）与一条呼吸间距：原来的
    // `centered_and_justified` + `vertical_centered` 实际是**贴顶居中**的，spinner 会钻到
    // 胶囊底下被盖住（截图评审实测）。
    let approx_h = if copy.cancellable { 150.0 } else { 110.0 };
    let top = ((size.y - approx_h) * 0.5).max(TOOLBAR_TOP_OFFSET + TOOLBAR_HEIGHT + 24.0);
    ui.allocate_ui_with_layout(size, egui::Layout::top_down(egui::Align::Center), |ui| {
        ui.add_space(top);
        ui.vertical_centered(|ui| {
            ui.add(egui::Spinner::new().size(26.0).color(p.accent));
            ui.add_space(10.0);
            ui.label(RichText::new(copy.title).size(14.0).color(p.text_weak));
            ui.add_space(2.0);
            ui.label(
                RichText::new(copy.subtitle)
                    .size(11.5)
                    .color(p.text_disabled),
            );
            if copy.cancellable {
                ui.add_space(14.0);
                if widgets::button_sized(
                    ui,
                    "取消连接",
                    Some(Icon::Close),
                    widgets::ButtonKind::Secondary,
                    28.0,
                    12.5,
                )
                .clicked()
                {
                    v.release_input(session);
                    session.abort();
                }
            }
        });
    });
}

/// 「仅文件传输」会话的画面区：该模式不传画面，引导用户使用右侧文件面板。
fn file_transfer_scene(ui: &mut Ui, v: &mut RemoteView) {
    let p = theme::palette(ui.style());
    let size = ui.available_size();
    // 与等待画面同一套竖向居中（顶部让开控制中心胶囊）。
    let top = ((size.y - 200.0) * 0.5).max(TOOLBAR_TOP_OFFSET + TOOLBAR_HEIGHT + 24.0);
    ui.allocate_ui_with_layout(size, egui::Layout::top_down(egui::Align::Center), |ui| {
        ui.add_space(top);
        ui.vertical_centered(|ui| {
            icons::icon(ui, Icon::Download, 34.0, p.accent);
            ui.add_space(10.0);
            ui.label(
                RichText::new("仅文件传输会话")
                    .font(icons::heading_font(15.0))
                    .color(p.text),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "此模式不传输画面；请使用右侧文件面板上传、下载，或把本机文件拖入侧栏上传。",
                )
                .size(12.0)
                .color(p.text_weak),
            );
            if !v.side_panel_open {
                ui.add_space(10.0);
                if widgets::button_sized(
                    ui,
                    "打开文件面板",
                    Some(Icon::Download),
                    widgets::ButtonKind::Primary,
                    30.0,
                    13.0,
                )
                .clicked()
                {
                    v.side_panel_open = true;
                }
            }
        });
    });
}

/// 画面区域：按缩放档位决定绘制尺寸。两个「适应窗口」档都等比适配可用区域
/// （`Fit` 铺满、`FitNoUpscale` 只缩不放）；固定档位用滚动区承载溢出，并支持中键拖拽平移。
fn scene(ui: &mut Ui, v: &mut RemoteView, session: &SessionHandle, active: &ActiveSessionInfo) {
    // 「仅文件传输」没有画面：不要转圈等首帧，直接给出文件面板引导。
    if active.mode == RemoteMode::FileTransfer {
        file_transfer_scene(ui, v);
        return;
    }
    let Some(paint) = v.upload(ui.ctx()) else {
        // 首帧未到：按会话阶段给出等待文案（等待对方确认 / 建立安全通道 / 等待首帧）。
        waiting_scene(ui, v, session, active);
        return;
    };
    let (width, height) = paint.size();
    let avail = ui.available_size();
    // 缩放比例以**物理像素**为基准（见 `view_scale` 的模块文档）：不传 DPI 的话，
    // 150% 屏幕上「100%」会被画成 1.5 倍的双线性放大，「适应窗口」也会整体偏大。
    let want = display_size(v.scale, avail, (width, height), ui.ctx().pixels_per_point());
    if v.scale.is_fit() {
        // 「适应窗口」等比适配可用区域（`Fit` 可放大/缩小，`FitNoUpscale` 只缩不放）。
        // 比例按**物理像素**算，绘制矩形再对齐到整物理像素（见 `paint_image`）。
        let (_id, outer) = ui.allocate_space(avail);
        let rect = egui::Rect::from_center_size(outer.center(), want.min(avail));
        paint_image(ui, v, session, active, &paint, rect);
    } else {
        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // 内容**至少铺满视口**：画面比窗口小时才能居中（ScrollArea 的内容默认左上对齐），
                // 比窗口大时内容就是画面本身，溢出交给滚动条。
                let viewport = ui.available_size();
                let content = want.max(viewport);
                let (outer, _) = ui.allocate_exact_size(content, egui::Sense::click_and_drag());
                let rect = egui::Rect::from_center_size(outer.center(), want.min(content));
                paint_image(ui, v, session, active, &paint, rect);
                // 平移放在绘制之后：`capture_input` 会按远端光标形状设置图标，这里再把
                // 「抓手」盖上去。只有内容真的溢出时才有得平移。
                pan_with_middle(
                    ui,
                    v,
                    rect,
                    content - viewport,
                    active.mode == RemoteMode::Control,
                );
            });
    }
}

/// 中键拖拽平移（仅当画面溢出视口）。
///
/// 完全控制模式下，中键**按下**由 [`RemoteView::capture_input`] 门控：它不把这次按下转达
/// 远端，而是登记 `pan_anchor`（拖动过就只平移，原地松开才补发一次中键点按）。这里只负责把
/// 指针位移换算成滚动区偏移。
///
/// 仅观看 / 仅文件传输模式不注入远端输入，没有「中键该不该转达」的问题，故直接按「指针在
/// 画面上」判定——否则这两种模式下中键平移会整个失效。用 `ScrollAnimation::none()` 而不是
/// 缓动：拖拽必须跟手，缓动会有橡皮筋感。
fn pan_with_middle(
    ui: &Ui,
    v: &RemoteView,
    rect: egui::Rect,
    overflow: egui::Vec2,
    injecting: bool,
) {
    if overflow.x <= 0.5 && overflow.y <= 0.5 {
        return;
    }
    let (down, delta, pos) = ui.input(|i| {
        (
            i.pointer.button_down(egui::PointerButton::Middle),
            i.pointer.delta(),
            i.pointer.latest_pos(),
        )
    });
    if !down || delta == egui::Vec2::ZERO {
        return;
    }
    // 注入模式下只认锚点（工具条上按下中键不该平移）；非注入模式看指针是否在画面最上层。
    let engaged = if injecting {
        v.pan_anchor.is_some()
    } else {
        pos.is_some_and(|p| rect.contains(p) && ui.ctx().layer_id_at(p) == Some(ui.layer_id()))
    };
    if !engaged {
        return;
    }
    // `scroll_with_delta(d)` 让滚动偏移减少 `d`（见 egui `ScrollArea` 的实现），
    // 所以直接传指针位移就是「内容跟着指针一起走」。
    ui.scroll_with_delta_animation(delta, egui::style::ScrollAnimation::none());
    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
}

/// 画一张画面并（完全控制模式时）在其上捕获输入。
///
/// 纹理路径直接 `painter().image`；NV12 路径挂一个 `egui_wgpu` 回调（Y/UV 纹理 + 着色器，
/// GPU 完成 BT.709 转换与缩放）。回调只在 wgpu 渲染器下被调用——`RemoteView::upload` 只在
/// 拿到 `wgpu_render_state` 时才返回 [`FramePaint::Nv12`]，故 Glow 下不会走到这里。
fn paint_image(
    ui: &mut Ui,
    v: &mut RemoteView,
    session: &SessionHandle,
    active: &ActiveSessionInfo,
    image: &FramePaint,
    rect: egui::Rect,
) {
    // 绘制矩形对齐到物理像素网格：起点/尺寸是小数时，双线性采样的相位落在纹素之间，
    // 整幅画面（尤其文字）会各向异性发虚。
    let ppp = ui.ctx().pixels_per_point();
    let rect = snap_to_physical(rect, ppp);
    match image {
        FramePaint::Texture { id, .. } => {
            ui.painter().image(
                *id,
                rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        FramePaint::Nv12 {
            frame,
            target_format,
            ..
        } => {
            ui.painter().add(egui_wgpu::Callback::new_paint_callback(
                rect,
                Nv12Callback {
                    frame: Arc::clone(frame),
                    target_format: *target_format,
                    // 开关只决定传 0 还是滑杆当前强度；着色器仍只在画面被放大时才真正锐化。
                    // FSR 模式下它是 RCAS 的 `con`，CAS 模式下是 CAS 的 `sharpness`，语义一致。
                    sharpen: if v.sharpen {
                        crate::remote::nv12_renderer::cas_sharpen_strength(v.sharpen_strength)
                    } else {
                        0.0
                    },
                    use_fsr: v.upscale_mode == crate::prefs::UpscaleMode::Fsr,
                    out_size: physical_size(rect, ppp),
                },
            ));
        }
        FramePaint::Gpu {
            frame,
            target_format,
            ..
        } => {
            // 零拷贝直出：解码器 GPU 共享纹理经 DX12 导入后由单纹理着色器采样上屏；
            // 视口/scissor 仍由 egui-wgpu 按回调 `rect` 设定（与 NV12 路径同一布局与缩放）。
            ui.painter().add(egui_wgpu::Callback::new_paint_callback(
                rect,
                ZeroCopyCallback::new(Arc::clone(frame), *target_format),
            ));
        }
    }
    v.view_scale_permille = view_scale_permille(rect, image.size(), ppp);
    // 只有「完全控制」模式捕获输入：仅观看 / 仅文件传输不该注入键鼠。
    if active.mode == RemoteMode::Control {
        // 坐标按所选显示器的尺寸映射（由 `capture_input` 内部取），与纹理是否缩放无关。
        v.capture_input(ui, session, rect);
    }
}

/// 画面绘制比例（千分比）：1 个远端像素实际占多少物理像素 ×1000。
///
/// 1000 = 严格 1:1（无重采样）；大于 1000 是放大（双线性，必然发虚）；小于 1000 是缩小
/// （欠采样，文字会闪）。统计角标显示它，用来区分「编码糊」与「显示缩放糊」。
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "比例有界（画面尺寸远小于 i64/f32 精度上限），且只用于显示"
)]
fn view_scale_permille(rect: egui::Rect, image: (u32, u32), pixels_per_point: f32) -> u32 {
    let (width, _) = image;
    if width == 0 {
        return 0;
    }
    let ratio = rect.width() * pixels_per_point / width as f32;
    if !ratio.is_finite() || ratio <= 0.0 {
        return 0;
    }
    u32::try_from((f64::from(ratio) * 1000.0).round() as i64).unwrap_or(0)
}

/// 把绘制矩形对齐到**物理像素**网格（起点与尺寸都取整到 1 物理像素的整数倍）。
///
/// 远端画面是逐像素内容：只要采样点不在纹素中心、或缩放比不是整数，双线性插值就会把
/// 每个像素和邻居混一次——文字边缘首先受害。egui 的几何量是逻辑点，在 125%/150% 这类
/// 非整数 DPI 下几乎必然带小数，故在真正绘制前对齐一次。
fn snap_to_physical(rect: egui::Rect, pixels_per_point: f32) -> egui::Rect {
    let ppp = if pixels_per_point.is_finite() && pixels_per_point > 0.0 {
        pixels_per_point
    } else {
        1.0
    };
    let min_px = (rect.min.to_vec2() * ppp).round();
    let size_px = (rect.size() * ppp).round().max(egui::Vec2::splat(1.0));
    egui::Rect::from_min_size((min_px / ppp).to_pos2(), size_px / ppp)
}

/// 回调 rect 的**物理像素**尺寸（FSR 的离屏目标按它建）。
///
/// `snap_to_physical` 已把 rect 对齐到整物理像素，故这里 round 只是消掉浮点尾差；
/// `max(1.0)` 保证不会出现 0 尺寸纹理（窗口被压到 0 时也安全）。
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "尺寸有界（屏幕远小于 u32 上限），max(1.0) 后非负，仅用于建纹理"
)]
fn physical_size(rect: egui::Rect, ppp: f32) -> (u32, u32) {
    let w = (rect.width() * ppp).round().max(1.0) as u32;
    let h = (rect.height() * ppp).round().max(1.0) as u32;
    (w, h)
}

/// 统计角标（右上角悬浮）。简洁 / 详细两档，数据全部来自本端读数与被控端每秒上报的
/// [`HostStats`]（协议 v8）。
///
/// # 为什么是 `egui::Area` + `interactable(false)`，而不是 `egui::Window`
///
/// 角标盖在画面上，但用户的点击必须**落到远桌面**（点角标附近不该变成「点了本地 UI」）。
/// [`RemoteView::capture_input`] 判定「指针是否在画面上」用的是
/// `ctx.layer_id_at(pos) == Some(画面面板层)`；egui 0.31 的 `Memory::layer_id_at` **只遍历
/// `AreaState::interactable` 为真的层**（见 `egui::Memory::layer_id_at` 的实现）。`egui::Window`
/// 永远是可交互层，会把角标下方一片区域吞掉；`Area` 调 `.interactable(false)` 后则被直接跳过，
/// 点击自然穿透到画面。**不要**在角标里放任何按钮/拖动/滚动控件——它们会把层重新变成可交互。
fn stats_overlay(
    ctx: &egui::Context,
    v: &RemoteView,
    active: &ActiveSessionInfo,
    state: &RemoteUiState,
) {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(active.started_at_ms, |d| {
            u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
        });
    let secs = now_ms.saturating_sub(active.started_at_ms) / 1000;
    // 让到顶部浮层（工具条面板或延迟胶囊）下方：两层都属于前景层，贴顶会互相盖住。
    let top = stats_top_offset(v);
    egui::Area::new(egui::Id::new("session_stats_overlay"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-10.0, top))
        // 不参与「贴边约束」：内容比视口高时默认约束会把顶边整体上推，盖到工具条上。
        .constrain(false)
        .interactable(false)
        .show(ctx, |ui| {
            theme::stats_frame(ui.style()).show(ui, |ui| {
                if v.stats_detail {
                    // 宽屏（≥ 940 逻辑点）一行放三对指标，高度减半；标准窗口一行两对。
                    let wide = ctx.screen_rect().width() >= 940.0;
                    stats_detail(ui, v, active, state, secs, wide);
                } else {
                    stats_compact(ui, state, secs);
                }
            });
        });
}

/// 统计角标距视口顶部的偏移：上一帧实测的工具条 / 胶囊底边 + 8px 间距。
fn stats_top_offset(v: &RemoteView) -> f32 {
    v.toolbar_rect.map_or(32.0, |rect| rect.bottom() + 12.0)
}

/// 简洁档：现代 HUD —— 三块核心指标砖（延迟 / 实测 fps / 码率）+ 左右对齐的明细行。
fn stats_compact(ui: &mut Ui, state: &RemoteUiState, secs: u64) {
    let p = theme::palette(ui.style());
    let host = state.host.as_ref();
    let width = 252.0;
    ui.set_width(width);

    ui.horizontal(|ui| {
        icons::icon(ui, Icon::Pulse, 13.0, p.accent);
        ui.add_space(1.0);
        ui.label(
            RichText::new("会话统计")
                .font(icons::heading_font(13.0))
                .color(p.text),
        );
        widgets::right_row_sized(ui, 18.0, |ui| {
            ui.label(
                RichText::new(format_duration(secs))
                    .size(11.0)
                    .color(p.text_weak),
            );
        });
    });
    ui.add_space(6.0);

    let (latency_text, latency_col) = match state.latency_ms {
        Some(ms) => (ms.to_string(), latency_color(ms)),
        None => (UNKNOWN.to_owned(), p.text_disabled),
    };
    let (fps_text, fps_unit) = match host {
        Some(h) => (h.fps.to_string(), "fps"),
        None => (UNKNOWN.to_owned(), ""),
    };
    let (kbps_text, kbps_unit) = bitrate_parts(host.map(|h| h.sent_kbps));

    let gap = 6.0;
    let tile_w = (width - gap * 2.0) / 3.0;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        metric_tile(ui, tile_w, "延迟", &latency_text, "ms", latency_col, true);
        metric_tile(ui, tile_w, "实测 fps", &fps_text, fps_unit, p.text, false);
        metric_tile(ui, tile_w, "码率", &kbps_text, kbps_unit, p.text, false);
    });

    ui.add_space(8.0);
    widgets::divider(ui);
    ui.add_space(5.0);

    // 简洁档只留一眼要看的核心读数：三块指标砖（延迟 / 实测 fps / 码率）+ 路径 + 端到端。
    // 编码器 / 采集方式 / 采集耗时 / 编码耗时属于排查信息，留在详细档（`stats_detail`）里看。
    let path = state.transport.map_or(UNKNOWN, transport_label).to_owned();
    let rows = [
        ("路径", path, false),
        ("端到端", e2e_cell(state.e2e_ms), true),
    ];
    for (label, value, mono) in &rows {
        stat_reading_row(ui, width, label, value, p.text, *mono);
    }
}

/// 核心指标砖：小标签 + 大数字 + 单位（延迟用话题色）。
fn metric_tile(
    ui: &mut Ui,
    width: f32,
    label: &str,
    value: &str,
    unit: &str,
    value_color: Color32,
    hero: bool,
) {
    let p = theme::palette(ui.style());
    let height = 46.0;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let bg = Color32::from_rgba_unmultiplied(
        p.surface_alt.r(),
        p.surface_alt.g(),
        p.surface_alt.b(),
        if p.dark { 140 } else { 150 },
    );
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::same(8), bg);
    let label_g = ui.painter().layout_no_wrap(
        label.to_owned(),
        egui::FontId::new(10.5, egui::FontFamily::Proportional),
        p.text_weak,
    );
    ui.painter().galley(
        egui::Pos2::new(rect.left() + 7.0, rect.top() + 5.0),
        label_g,
        p.text_weak,
    );
    let size = if hero { 21.0 } else { 16.0 };
    let value_g =
        ui.painter()
            .layout_no_wrap(value.to_owned(), icons::heading_font(size), value_color);
    let value_w = value_g.size().x;
    ui.painter().galley(
        egui::Pos2::new(rect.left() + 7.0, rect.bottom() - 6.0 - value_g.size().y),
        value_g,
        value_color,
    );
    if !unit.is_empty() {
        let unit_size = if hero { 11.5 } else { 10.5 };
        let unit_g = ui.painter().layout_no_wrap(
            unit.to_owned(),
            egui::FontId::new(unit_size, egui::FontFamily::Proportional),
            p.text_weak,
        );
        ui.painter().galley(
            egui::Pos2::new(
                rect.left() + 7.0 + value_w + 3.0,
                rect.bottom() - 8.0 - unit_g.size().y,
            ),
            unit_g,
            p.text_weak,
        );
    }
}

/// 一行读数：标签靠左（弱色），值靠右（等宽 / 比例体可选）。
fn stat_reading_row(
    ui: &mut Ui,
    width: f32,
    label: &str,
    value: &str,
    value_color: Color32,
    mono: bool,
) {
    let p = theme::palette(ui.style());
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 19.0), egui::Sense::hover());
    let label_g = ui.painter().layout_no_wrap(
        label.to_owned(),
        egui::FontId::new(11.5, egui::FontFamily::Proportional),
        p.text_weak,
    );
    let value_font = if mono {
        egui::FontId::new(11.5, egui::FontFamily::Monospace)
    } else {
        egui::FontId::new(12.0, egui::FontFamily::Proportional)
    };
    let value_g = ui
        .painter()
        .layout_no_wrap(value.to_owned(), value_font, value_color);
    let center_y = rect.center().y;
    ui.painter().galley(
        egui::Pos2::new(rect.left() + 2.0, center_y - label_g.size().y / 2.0),
        label_g,
        p.text_weak,
    );
    ui.painter().galley(
        egui::Pos2::new(
            rect.right() - 2.0 - value_g.size().x,
            center_y - value_g.size().y / 2.0,
        ),
        value_g,
        value_color,
    );
}

/// 码率拆成「数值 + 单位」两个部分（整数拆分，避免浮点精度告警）；未知返回 `—`。
fn bitrate_parts(kbps: Option<u32>) -> (String, &'static str) {
    match kbps {
        None => (UNKNOWN.to_owned(), ""),
        Some(kbps) if kbps >= 1000 => (format!("{}.{}", kbps / 1000, (kbps % 1000) / 100), "Mbps"),
        Some(kbps) => (kbps.to_string(), "kbps"),
    }
}

/// 详细档：链路 / 被控端 / 画面三组面板；每组一行两对「标签 + 值」，高度比原双列网格少一半。
fn stats_detail(
    ui: &mut Ui,
    v: &RemoteView,
    active: &ActiveSessionInfo,
    state: &RemoteUiState,
    secs: u64,
    wide: bool,
) {
    let p = theme::palette(ui.style());
    let host = state.host.as_ref();
    let width = if wide { 900.0 } else { 640.0 };
    let pairs = if wide { 3 } else { 2 };
    ui.set_width(width);
    ui.horizontal(|ui| {
        icons::icon(ui, Icon::Pulse, 13.0, p.accent);
        ui.add_space(1.0);
        ui.label(
            RichText::new("会话统计")
                .font(icons::heading_font(13.0))
                .color(p.text),
        );
        ui.add_space(4.0);
        widgets::badge(ui, "详细", widgets::Tone::Neutral, None);
        widgets::right_row_sized(ui, 18.0, |ui| {
            ui.label(
                RichText::new(format_duration(secs))
                    .size(11.0)
                    .color(p.text_weak),
            );
        });
    });
    ui.add_space(6.0);
    detail_panel(ui, "链路", width, |ui| {
        kv_grid(
            ui,
            "session_stats_link",
            &link_rows(v, state, &p, secs),
            pairs,
        );
    });
    detail_panel(ui, "被控端", width, |ui| {
        kv_grid(ui, "session_stats_host", &host_rows(host, &p), pairs);
    });
    detail_panel(ui, "画面", width, |ui| {
        kv_grid(
            ui,
            "session_stats_local",
            &local_rows(v, active, state, &p),
            pairs,
        );
    });
}

/// 详细档的一组面板：半透明浅底 + 细描边 + 左侧强调色竖条标题。
fn detail_panel(ui: &mut Ui, title: &str, width: f32, add: impl FnOnce(&mut Ui)) {
    let p = theme::palette(ui.style());
    let inner_w = width - 22.0;
    egui::Frame::new()
        .fill(Color32::from_rgba_unmultiplied(
            p.surface_alt.r(),
            p.surface_alt.g(),
            p.surface_alt.b(),
            if p.dark { 110 } else { 120 },
        ))
        .stroke(egui::Stroke::new(1.0_f32, p.stroke))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.horizontal(|ui| {
                let (bar, _) = ui.allocate_exact_size(egui::vec2(3.0, 11.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(bar, egui::CornerRadius::same(2), p.accent);
                ui.add_space(2.0);
                ui.label(
                    RichText::new(title)
                        .font(icons::heading_font(12.5))
                        .color(p.text),
                );
            });
            ui.add_space(2.0);
            add(ui);
        });
    ui.add_space(6.0);
}

type MetricRow = (&'static str, String, Color32);

/// 明细网格：每行 `pairs` 对「标签 + 值」（`pairs * 2` 列），比原来的单列网格矮一个量级。
fn kv_grid(ui: &mut Ui, id: &str, rows: &[MetricRow], pairs: usize) {
    let p = theme::palette(ui.style());
    egui::Grid::new(id)
        .num_columns(pairs * 2)
        .spacing([10.0, 1.5])
        .show(ui, |ui| {
            for chunk in rows.chunks(pairs) {
                for (label, value, color) in chunk {
                    ui.label(RichText::new(*label).size(11.0).color(p.text_weak));
                    ui.label(RichText::new(value.as_str()).size(11.5).color(*color));
                }
                for _ in chunk.len()..pairs {
                    ui.label("");
                    ui.label("");
                }
                ui.end_row();
            }
        });
}

/// 「链路」组数据：延迟 / 抖动 / 路径 / 可靠层重传与乱序 / 端到端 / 接收侧读数。
fn link_rows(
    v: &RemoteView,
    state: &RemoteUiState,
    p: &theme::Palette,
    secs: u64,
) -> Vec<MetricRow> {
    let ts = state.transport_stats.as_ref();
    let latency_color_value = state.latency_ms.map_or(p.text_disabled, latency_color);
    vec![
        (
            "延迟",
            opt_or_dash(state.latency_ms.map(|ms| format!("{ms} ms"))),
            latency_color_value,
        ),
        (
            "抖动",
            opt_or_dash(state.jitter_ms.map(|ms| format!("{ms} ms"))),
            p.text,
        ),
        (
            "路径",
            state.transport.map_or(UNKNOWN, transport_label).to_owned(),
            p.text,
        ),
        (
            "重传",
            transport_field(ts, |t| {
                format!("RTO {} · 快速 {}", t.rto, t.fast_retransmit)
            }),
            p.text,
        ),
        (
            "乱序",
            transport_field(ts, |t| t.out_of_order.to_string()),
            p.text,
        ),
        (
            "重复 / 窗口外",
            transport_field(ts, |t| format!("{} / {}", t.duplicate, t.out_of_window)),
            p.text,
        ),
        ("端到端（到达）", e2e_cell(state.e2e_ms), p.text),
        (
            "端到端（上屏）",
            opt_or_dash(screen_e2e_ms(v, state).map(|ms| format!("{ms} ms"))),
            p.text,
        ),
        (
            "收码率",
            opt_or_dash(state.recv_kbps.map(format_kbps)),
            p.text,
        ),
        (
            "收包",
            opt_or_dash(state.decode_packets.map(|n| format!("{n}/s"))),
            p.text,
        ),
        (
            "丢包",
            opt_or_dash(state.decode_dropped.map(|n| format!("{n}/s"))),
            p.text,
        ),
        (
            "补丁",
            opt_or_dash(state.decode_patches.map(|n| format!("{n}/s"))),
            p.text,
        ),
        ("关键帧请求", format!("{}/s", v.keyframe_rate), p.text),
        (
            "关键帧原因",
            keyframe_reason_summary(&state.keyframe_requests),
            p.text,
        ),
        ("输入", format!("{}/s", v.input_rate), p.text),
        (
            "解码积压",
            opt_or_dash(state.decode_backlog.map(|n| format!("{n} 帧"))),
            p.text,
        ),
        ("音频", audio_summary(state), p.text),
        ("时长", format_duration(secs), p.text),
    ]
}

/// 统计角标的音频摘要：可用性/启停/播放读数。
///
/// `audio_underruns` / `audio_dropped` 是会话内**累计值**（不换算成每秒），
/// 因为抖动缓冲的自适应本来就以会话为尺度。
fn audio_summary(state: &RemoteUiState) -> String {
    if !state.audio_available {
        return state
            .audio_reason
            .clone()
            .unwrap_or_else(|| "不可用".to_owned());
    }
    if !state.audio_enabled {
        return state
            .audio_reason
            .clone()
            .unwrap_or_else(|| "未开启".to_owned());
    }
    format!(
        "Opus 96 kbps · 收包 {} · 缓冲 {} ms · 欠载 {} · 队列丢 {}",
        state.audio_received, state.audio_buffer_ms, state.audio_underruns, state.audio_dropped
    )
}

/// 「被控端」组数据：身份、编码器 / 采集方式、每秒遥测与 C2/C3/C5 增量。
#[expect(
    clippy::too_many_lines,
    reason = "一张平铺的遥测表：按字段拆函数只会让「漏了一项」更难发现"
)]
fn host_rows(host: Option<&HostStats>, p: &theme::Palette) -> Vec<MetricRow> {
    let text = p.text;
    vec![
        (
            "平台",
            host_field(host, |h| dash(&h.platform).to_owned()),
            text,
        ),
        (
            "编码器",
            host_field(host, |h| dash(&h.encoder_backend).to_owned()),
            text,
        ),
        (
            "编码器名称",
            host_field(host, |h| dash(&h.encoder_name).to_owned()),
            text,
        ),
        (
            "编码器适配器",
            host_field(host, |h| dash(&h.encoder_adapter).to_owned()),
            text,
        ),
        (
            "编码 GPU 输入",
            host_field(host, |h| gpu_cpu(h.gpu_encode).to_owned()),
            text,
        ),
        (
            "采集方式",
            host_field(host, |h| dash(&h.capture_backend).to_owned()),
            text,
        ),
        (
            "采集适配器",
            host_field(host, |h| dash(&h.capture_adapter).to_owned()),
            text,
        ),
        (
            "GPU 零拷贝（采集）",
            host_field(host, |h| gpu_cpu(h.gpu_capture).to_owned()),
            text,
        ),
        (
            "GPU 禁用",
            host_field(host, |h| {
                if h.gpu_disabled {
                    dash(&h.gpu_disabled_reason).to_owned()
                } else {
                    "否".to_owned()
                }
            }),
            text,
        ),
        (
            "原生分辨率",
            host_field(host, |h| yes_no(h.native_resolution).to_owned()),
            text,
        ),
        (
            "采集耗时",
            host_field(host, |h| format_us(h.capture_us)),
            text,
        ),
        (
            "编码耗时",
            host_field(host, |h| format!("{} ms", h.encode_ms)),
            text,
        ),
        (
            "实测 fps",
            host_field(host, |h| format!("{} fps", h.fps)),
            text,
        ),
        (
            "目标 / 实际码率",
            host_field(host, |h| {
                format!(
                    "{} / {}",
                    format_kbps(h.bitrate_kbps),
                    format_kbps(h.sent_kbps)
                )
            }),
            text,
        ),
        (
            "变化面积",
            host_field(host, |h| format_permille(h.changed_permille)),
            text,
        ),
        (
            "活跃档",
            host_field(host, |h| h.activity.label().to_owned()),
            text,
        ),
        (
            "缩放",
            host_field(host, |h| format_permille(u32::from(h.scale_permille))),
            text,
        ),
        (
            "补丁模式",
            host_field(host, |h| yes_no(h.patch_mode).to_owned()),
            text,
        ),
        (
            "关键帧",
            host_field(host, |h| format!("{}/s", h.keyframes)),
            text,
        ),
        (
            "关键帧码率",
            host_field(host, |h| format_kbps(h.idr_kbps)),
            text,
        ),
        (
            "关键帧平均",
            host_field(host, |h| format_avg_keyframe(h.idr_bytes, h.keyframes)),
            text,
        ),
        (
            "普通帧码率",
            host_field(host, |h| format_kbps(h.p_kbps)),
            text,
        ),
        (
            "跳过",
            host_field(host, |h| format!("{}/s", h.skipped)),
            text,
        ),
        (
            "队列深度",
            host_field(host, |h| format!("{} 帧", h.out_queue_depth)),
            text,
        ),
        (
            "背压跳过",
            host_field(host, |h| format!("{}/s", h.out_queue_skips)),
            text,
        ),
        (
            "编码器重建",
            host_field(host, |h| format!("{}/s", h.encoder_rebuilds)),
            text,
        ),
        (
            "强制 IDR",
            host_field(host, |h| format!("{}/s", h.forced_idrs)),
            text,
        ),
        (
            "采集失败",
            host_field(host, |h| format!("{}/s", h.capture_failures)),
            text,
        ),
        (
            "采集回退",
            host_field(host, |h| format!("{}/s", h.capture_fallbacks)),
            text,
        ),
        (
            "打开回退（WGC→DXGI）",
            host_field(host, |h| format!("{}/s", h.capture_open_fallbacks)),
            text,
        ),
        (
            "无新帧",
            host_field(host, |h| format!("{}/s", h.no_new_frame)),
            text,
        ),
    ]
}

/// 「画面 / 本端」组数据：对端信息、codec、尺寸、绘制比例、显示器、本端解码与渲染。
fn local_rows(
    v: &RemoteView,
    active: &ActiveSessionInfo,
    state: &RemoteUiState,
    p: &theme::Palette,
) -> Vec<MetricRow> {
    let text = p.text;
    let display = selected_display_info(v);
    let display_count = v.displays().len();
    let scale_text = match v.view_scale_permille {
        0 => UNKNOWN.to_owned(),
        1000 => "100%（1:1 物理像素）".to_owned(),
        permille if permille > 1000 => {
            format!("{:.0}%（放大，双线性会发虚）", f64::from(permille) / 10.0)
        }
        permille => format!("{:.0}%（缩小）", f64::from(permille) / 10.0),
    };
    vec![
        ("对端", dash(&active.peer_name).to_owned(), text),
        ("对端平台", dash(&active.peer_platform).to_owned(), text),
        ("模式", mode_short(active.mode).to_owned(), text),
        ("codec", codec_label(state.codec).to_owned(), text),
        (
            "编码尺寸",
            opt_or_dash(state.encode_dims.map(|(w, h)| format!("{w}×{h}"))),
            text,
        ),
        (
            "显示尺寸",
            display
                .as_ref()
                .map_or(UNKNOWN.to_owned(), |(w, h, _)| format!("{w}×{h}")),
            text,
        ),
        ("显示缩放", scale_text, text),
        (
            "显示器",
            display.as_ref().map_or_else(
                || UNKNOWN.to_owned(),
                |(_, _, name)| format!("{} · 共 {display_count} 台", dash(name)),
            ),
            text,
        ),
        (
            "显示 fps / 上限",
            format!("{} fps / {} fps", v.fps, v.frame_rate()),
            text,
        ),
        (
            "本端解码",
            dash_opt(state.decode_backend.as_deref()).to_owned(),
            text,
        ),
        (
            "解码适配器",
            dash_opt(state.decode_adapter.as_deref()).to_owned(),
            text,
        ),
        (
            "解码硬件",
            opt_yes_no(state.decode_hardware).to_owned(),
            text,
        ),
        (
            "解码耗时",
            opt_or_dash(state.decode_ms.map(|ms| format!("{ms} ms"))),
            text,
        ),
        ("渲染后端", v.render_backend().to_owned(), text),
        ("上屏耗时", present_gpu_text(), text),
        ("缩放档位", v.scale.label().to_owned(), text),
    ]
}

/// 未知项占位符。
const UNKNOWN: &str = "—";

/// 详细统计里「上屏耗时」一行的文案：来自 [`crate::remote::present_stats`] 的进程内快照
/// （解码完成/到达 → wgpu `paint` 回调的 `present_ms`，以及被合并跳过的中间帧数）。
///
/// 还没采样过时显示占位符；耗时用整数运算格式化成一位小数的毫秒（避免浮点 lint/精度抖动）。
fn present_gpu_text() -> String {
    let snap = crate::remote::present_stats::snapshot();
    if snap.presents == 0 {
        return UNKNOWN.to_owned();
    }
    let avg_tenths = (snap.avg_present_us + 50) / 100;
    let last_tenths = (snap.last_present_us + 50) / 100;
    let max_tenths = (snap.max_present_us + 50) / 100;
    format!(
        "平均 {}.{} ms / 最近 {}.{} ms / 最大 {}.{} ms（合并 {} 帧）",
        avg_tenths / 10,
        avg_tenths % 10,
        last_tenths / 10,
        last_tenths % 10,
        max_tenths / 10,
        max_tenths % 10,
        snap.coalesced
    )
}

/// 空串 / 缺值都显示 `—`。
fn dash(text: &str) -> &str {
    if text.is_empty() {
        UNKNOWN
    } else {
        text
    }
}

/// `Option<&str>` 版的 [`dash`]（`None` 与空串一律 `—`）。
fn dash_opt(text: Option<&str>) -> &str {
    text.map_or(UNKNOWN, dash)
}

/// `Option<T>` 转字符串；`None` → `—`。
fn opt_or_dash<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| UNKNOWN.to_owned(), |v| v.to_string())
}

/// 端到端延迟的单元格。
///
/// `SessionStats::Decode.e2e_ms` 用 `0` 表示「时钟偏差未估计 / 对端没带时间戳」（见
/// `crates/remote/src/stats.rs`），所以这里把 `0` 一并当作未知——否则会话开头那一秒会显示
/// 一个并不可信的「0 ms」。
fn e2e_cell(ms: Option<u32>) -> String {
    match ms {
        Some(ms) if ms > 0 => format!("{ms} ms"),
        _ => UNKNOWN.to_owned(),
    }
}

/// 对被控端遥测取一个字段；`None`（尚未上报）→ `—`。
fn host_field(host: Option<&HostStats>, f: impl FnOnce(&HostStats) -> String) -> String {
    host.map_or_else(|| UNKNOWN.to_owned(), f)
}

/// 对可靠层快照取一个字段；直连/中继路径没有可靠层（`None`）→ `—`。
fn transport_field(
    ts: Option<&TransportStats>,
    f: impl FnOnce(&TransportStats) -> String,
) -> String {
    ts.map_or_else(|| UNKNOWN.to_owned(), f)
}

/// 编码器 / 采集的 GPU/CPU 标记。
fn gpu_cpu(gpu: bool) -> &'static str {
    if gpu {
        "GPU"
    } else {
        "CPU"
    }
}

/// 是 / 否。
fn yes_no(value: bool) -> &'static str {
    if value {
        "是"
    } else {
        "否"
    }
}

/// 是 / 否 / 未知。
fn opt_yes_no(value: Option<bool>) -> &'static str {
    match value {
        Some(v) => yes_no(v),
        None => UNKNOWN,
    }
}

/// codec 的展示名（A1）。
fn codec_label(codec: Option<CodecId>) -> &'static str {
    match codec {
        Some(CodecId::H264) => "H.264 4:2:0",
        Some(CodecId::H265) => "H.265 4:2:0/4:4:4",
        Some(CodecId::Vp9) => "VP9 4:4:4",
        None => UNKNOWN,
    }
}

/// 会话模式短标签（详细档一行放得下；完整说明见 `ui::remote::mode_label`）。
pub(crate) fn mode_short(mode: RemoteMode) -> &'static str {
    match mode {
        RemoteMode::Control => "完全控制",
        RemoteMode::ViewOnly => "仅观看",
        RemoteMode::FileTransfer => "仅文件传输",
    }
}

/// 微秒转毫秒（一位小数）：GPU 采集常在 1 ms 以内，整数毫秒会恒显示 0。
fn format_us(us: u32) -> String {
    format!("{:.1} ms", f64::from(us) / 1000.0)
}

/// 千分比转百分数（一位小数）。
fn format_permille(permille: u32) -> String {
    format!("{:.1}%", f64::from(permille) / 10.0)
}

/// 关键帧平均大小（KB）：`idr_bytes / keyframes`，窗口内没有关键帧时 `—`。
#[expect(
    clippy::cast_precision_loss,
    reason = "字节数只用于展示平均 KB，f64 精度足够"
)]
fn format_avg_keyframe(idr_bytes: u64, keyframes: u32) -> String {
    if keyframes == 0 {
        UNKNOWN.to_owned()
    } else {
        format!("{:.1} KB", idr_bytes as f64 / 1024.0 / f64::from(keyframes))
    }
}

/// 关键帧请求的**原因累计**摘要（C3）：只列非零原因，全零显示 `—`。
///
/// 计数来自 [`RemoteUiState::keyframe_requests`]，由管理器按
/// [`KeyframeReason::index`] 累计；这里用 [`KeyframeReason::from_index`] 反查标签，
/// 不依赖数组顺序。
fn keyframe_reason_summary(counts: &[u32; KeyframeReason::COUNT]) -> String {
    let mut parts = Vec::new();
    for (index, count) in counts.iter().enumerate() {
        if *count == 0 {
            continue;
        }
        if let Some(reason) = KeyframeReason::from_index(index) {
            parts.push(format!("{} {}", reason.label(), count));
        }
    }
    if parts.is_empty() {
        UNKNOWN.to_owned()
    } else {
        parts.join(" · ")
    }
}

/// 会话时长 `分:秒`。
fn format_duration(secs: u64) -> String {
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

/// 当前所选显示器的 `(宽, 高, 名称)`；尚未下发显示器列表时为 `None`。
fn selected_display_info(v: &RemoteView) -> Option<(u32, u32, String)> {
    let selected = v.selected_display();
    v.displays()
        .into_iter()
        .find(|d| Some(d.id) == selected)
        .map(|d| (d.width, d.height, d.name))
}

/// 「采集 → 上屏」端到端延迟（毫秒）。
///
/// 采集时刻来自被控端单调时钟，必须用 `clock_offset_us` 换算到本端时钟；缺时间戳或缺
/// 时钟偏移时返回 `None`。差值饱和到 0：时钟抖动可能让本地算出的「未来」时刻略早于采集，
/// 负延迟没有意义。
fn screen_e2e_ms(v: &RemoteView, state: &RemoteUiState) -> Option<u32> {
    let capture_ts_us = v.last_capture_ts_us()?;
    let offset_us = state.clock_offset_us?;
    Some(e2e_ms_from(
        rust_tunnel_remote::clock::now_us(),
        offset_us,
        capture_ts_us,
    ))
}

/// 「采集 → 现在」的毫秒数（纯算术，便于单测）。
///
/// `offset_us` 是「对端时钟 − 本端时钟」，故 `now + offset - capture` 才是同一个时钟域里的差。
/// 负值（时钟抖动 / 时间戳略超前）饱和到 0。
fn e2e_ms_from(now_us: u64, offset_us: i64, capture_ts_us: u64) -> u32 {
    let elapsed_us =
        (i128::from(now_us) + i128::from(offset_us) - i128::from(capture_ts_us)).max(0);
    u32::try_from(elapsed_us / 1000).unwrap_or(u32::MAX)
}

/// 右侧面板内容：剪贴板 + 文件传输（整体从旧「远程」Tab 迁来）。
fn side_contents(
    ui: &mut Ui,
    v: &mut RemoteView,
    session: &SessionHandle,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
) {
    show_clipboard(ui, v, session);
    show_files(ui, v, session, state, active);
}

/// 剪贴板同步：发送本机剪贴板、索取对端剪贴板、展示收到的对端文本。
///
/// 读取本机剪贴板借 [`crate::remote::SystemClipboard`]（arboard）——egui 0.31 只提供**写**系统
/// 剪贴板的 `Context::copy_text`，没有读取 API。这里只**发起**异步读取（结果由父窗口的
/// [`RemoteView::poll_clipboard`] 每帧取回并填入输入框），绝不阻塞 UI 线程。
fn show_clipboard(ui: &mut Ui, v: &mut RemoteView, session: &SessionHandle) {
    ui.separator();
    ui.horizontal(|ui| {
        ui.label(RichText::new("剪贴板").strong());
        if ui.button("读取本机").clicked() {
            v.request_local_clipboard();
        }
        if ui.button("发送本机剪贴板").clicked() {
            let text = v.inputs_mut().clipboard_out.clone();
            session.send_clipboard(text);
        }
        if ui.button("获取对端剪贴板").clicked() {
            session.request_clipboard();
        }
    });
    ui.add(
        egui::TextEdit::singleline(&mut v.inputs_mut().clipboard_out)
            .desired_width(f32::INFINITY)
            .hint_text("待发送给对端的文本（可点「读取本机」填入）"),
    );
    if let Some(text) = v.inputs_mut().clipboard_in.clone() {
        ui.horizontal(|ui| {
            ui.label(RichText::new("对端剪贴板").weak().small());
            if ui.button("复制到本机").clicked() {
                ui.ctx().copy_text(text.clone());
            }
            if ui.button("清空").clicked() {
                v.inputs_mut().clipboard_in = None;
            }
        });
        // 只读展示：传一份临时副本并关掉交互，用户仍可选中复制。
        let mut shown = text;
        ui.add(
            egui::TextEdit::multiline(&mut shown)
                .desired_rows(2)
                .desired_width(f32::INFINITY)
                .interactive(false),
        );
    }
}

/// 文件面板：本机下载目录、被控端共享目录浏览、上传（手填 / 本机浏览器 / 拖入）、传输进度。
#[expect(
    clippy::cast_precision_loss,
    reason = "传输字节数有界，f32 进度条精度足够"
)]
#[expect(
    clippy::too_many_lines,
    reason = "文件面板是一整块连续操作流（远端目录 / 本机浏览 / 上传 / 传输列表），拆散只会让共享的 ui/v 反复传递"
)]
fn show_files(
    ui: &mut Ui,
    v: &mut RemoteView,
    session: &SessionHandle,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
) {
    ui.separator();

    // 拖入文件上传：仅当「仅文件传输」会话，或侧栏打开且指针位于侧栏内（控制会话里往画面上
    // 拖文件不该被当成上传）。`raw.dropped_files` 是每帧事件，同一帧只能由一个地方消费：
    // 侧栏被收起的「仅文件传输」会话由 `session_viewport_ui` 处理。
    let pointer_in_panel = ui
        .ctx()
        .pointer_hover_pos()
        .is_some_and(|pos| ui.max_rect().contains(pos));
    if active.mode == RemoteMode::FileTransfer || pointer_in_panel {
        let uploaded = upload_dropped_files(ui.ctx(), session, &state.remote_dir);
        if uploaded > 0 {
            tracing::info!(count = uploaded, dir = %state.remote_dir, "已把拖入的文件加入上传队列");
        }
    }

    egui::CollapsingHeader::new("文件传输")
        // 「仅文件传输」会话里文件面板是主界面：默认展开；控制会话里仍默认收起，不挡剪贴板。
        .default_open(active.mode == RemoteMode::FileTransfer)
        .show(ui, |ui| {
            show_download_dir(ui, v);
            ui.add_space(4.0);

            let shown_dir = if state.remote_dir.is_empty() {
                "/".to_owned()
            } else {
                state.remote_dir.clone()
            };
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!("远端目录：{shown_dir}"))
                        .weak()
                        .small(),
                );
                if ui.button("上级").clicked() {
                    session.list_remote_dir(&parent_virtual(&state.remote_dir));
                }
                if ui.button("刷新").clicked() {
                    session.list_remote_dir(&state.remote_dir);
                }
            });
            ui.label(
                RichText::new("可把本机文件直接拖进此面板，上传到当前远端目录")
                    .weak()
                    .small(),
            );

            if state.remote_entries.is_empty() {
                ui.label(
                    RichText::new("（空目录或尚未加载，点「刷新」）")
                        .weak()
                        .small(),
                );
            }
            for entry in &state.remote_entries {
                ui.horizontal(|ui| {
                    let label = if entry.is_dir {
                        format!("[目录] {}", entry.name)
                    } else {
                        entry.name.clone()
                    };
                    if ui.selectable_label(false, label).clicked() {
                        if entry.is_dir {
                            session.list_remote_dir(&entry.path);
                        } else {
                            session.download_remote_file(&entry.path);
                        }
                    }
                    if !entry.is_dir {
                        ui.label(RichText::new(format_bytes(entry.size)).weak().small());
                    }
                });
            }

            ui.add_space(4.0);
            // 上传：轻量本机浏览器选文件（填入路径），或继续手填绝对路径作为回退。
            ui.horizontal_wrapped(|ui| {
                let picker_open = v.inputs_mut().local_picker_open;
                if ui
                    .button(if picker_open {
                        "收起本机浏览"
                    } else {
                        "选择本机文件"
                    })
                    .clicked()
                {
                    let inputs = v.inputs_mut();
                    inputs.local_picker_open = !inputs.local_picker_open;
                    if inputs.local_picker_open && inputs.local_dir.is_none() {
                        let home = crate::remote::local_home_dir();
                        inputs.browse_local_dir(home);
                    }
                }
                ui.label(RichText::new("上传").weak().small());
                ui.add(
                    egui::TextEdit::singleline(&mut v.inputs_mut().upload_local)
                        .desired_width(150.0)
                        .hint_text("本机绝对路径"),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut v.inputs_mut().upload_name)
                        .desired_width(110.0)
                        .hint_text("目标文件名"),
                );
                if ui.button("上传").clicked() {
                    let local = v.inputs_mut().upload_local.clone();
                    let name = v.inputs_mut().upload_name.clone();
                    if !local.is_empty() && !name.is_empty() {
                        let remote = join_virtual(&state.remote_dir, &name);
                        session.upload_local_file(std::path::PathBuf::from(local), &remote);
                    }
                }
            });
            let local_note = v.inputs_mut().local_note.clone();
            if let Some(note) = local_note {
                ui.label(
                    RichText::new(note)
                        .size(11.5)
                        .color(theme::palette(ui.style()).warn),
                );
            }
            local_picker(ui, v);

            if let Some(note) = &state.transfer_note {
                ui.label(RichText::new(note.as_str()).weak().small());
            }
            let now = Instant::now();
            for transfer in &state.transfers {
                let bps = v
                    .inputs_mut()
                    .update_transfer_rate(transfer.id, transfer.done, now);
                let fraction = if transfer.total == 0 {
                    0.0
                } else {
                    transfer.done.min(transfer.total) as f32 / transfer.total as f32
                };
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!(
                        "{}（{}）",
                        transfer.name,
                        transfer.direction.label()
                    ));
                    ui.add(egui::ProgressBar::new(fraction).desired_width(100.0));
                    ui.label(
                        RichText::new(format_transfer_progress(transfer.done, transfer.total))
                            .weak()
                            .small(),
                    );
                    if ui.button("取消").clicked() {
                        session.cancel_transfer(transfer.id);
                    }
                });
                if let Some(bps) = bps {
                    let mut detail = format!("速度 {}", format_speed(bps));
                    if let Some(eta) = format_eta(transfer.done, transfer.total, bps) {
                        detail.push_str(" · ");
                        detail.push_str(&eta);
                    }
                    ui.label(RichText::new(detail).weak().small());
                }
            }
            // 清理已完成 / 取消的传输采样，避免采样表随会话无限增长。
            let active_ids: Vec<u64> = state.transfers.iter().map(|t| t.id).collect();
            v.inputs_mut().retain_transfer_samples(&active_ids);

            if let Some(dir) = session.share_dir() {
                ui.label(
                    RichText::new(format!("本机对外共享：{}", dir.display()))
                        .weak()
                        .small(),
                );
            }
        });
}

/// 本机下载目录 + 「打开文件夹」按钮（下载落盘位置一目了然，并能一键打开）。
fn show_download_dir(ui: &mut Ui, v: &mut RemoteView) {
    let dir = download_dir();
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(format!("本机下载目录：{}", dir.display()))
                .weak()
                .small(),
        );
        if ui
            .button("打开文件夹")
            .on_hover_text("在系统文件管理器中打开下载目录")
            .clicked()
        {
            // 目录可能还没被创建过（尚未下载过任何文件）：先建再打开。
            let opened = std::fs::create_dir_all(&dir).and_then(|()| open::that(&dir));
            if let Err(err) = opened {
                tracing::warn!(error = %err, dir = %dir.display(), "打开下载目录失败");
                v.inputs_mut().local_note = Some(format!("打开下载目录失败：{err}"));
            }
        }
    });
}

/// 轻量「选择本机文件」浏览器：展开后列当前本机目录，点目录进入、点文件填入上传路径。
///
/// 不引入原生文件对话框依赖：`std::fs::read_dir` 列目录（目录优先、限制条数，见
/// [`crate::remote::list_local_entries`]），失败时把原因显示在面板里。
fn local_picker(ui: &mut Ui, v: &mut RemoteView) {
    let inputs = v.inputs_mut();
    if !inputs.local_picker_open {
        return;
    }
    let current = inputs
        .local_dir
        .clone()
        .unwrap_or_else(crate::remote::local_home_dir);
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("本机目录").strong().small());
        ui.label(RichText::new(current.display().to_string()).weak().small());
        if ui.button("上级").clicked() {
            if let Some(parent) = current.parent() {
                inputs.browse_local_dir(parent.to_path_buf());
            }
        }
        if ui.button("刷新").clicked() {
            inputs.browse_local_dir(current.clone());
        }
    });
    let mut clicked_dir: Option<std::path::PathBuf> = None;
    let mut clicked_file: Option<(String, String)> = None;
    egui::ScrollArea::vertical()
        .id_salt("local_picker_scroll")
        .max_height(180.0)
        .show(ui, |ui| {
            if inputs.local_entries.is_empty() {
                ui.label(RichText::new("（此目录没有可显示的文件）").weak().small());
            }
            for entry in &inputs.local_entries {
                ui.horizontal(|ui| {
                    let label = if entry.is_dir {
                        format!("[目录] {}", entry.name)
                    } else {
                        entry.name.clone()
                    };
                    if ui.selectable_label(false, label).clicked() {
                        if entry.is_dir {
                            clicked_dir = Some(entry.path.clone());
                        } else {
                            clicked_file =
                                Some((entry.path.display().to_string(), entry.name.clone()));
                        }
                    }
                    if !entry.is_dir {
                        ui.label(RichText::new(format_bytes(entry.size)).weak().small());
                    }
                });
            }
        });
    if let Some(dir) = clicked_dir {
        inputs.browse_local_dir(dir);
    }
    if let Some((path, name)) = clicked_file {
        inputs.upload_local = path;
        inputs.upload_name = name;
        // 选中文件后收起浏览器：把位置让给「上传」按钮与传输列表。
        inputs.local_picker_open = false;
    }
}

/// 处理本帧拖入窗口的文件：上传到当前远端虚拟目录，文件名取本地文件名；忽略没有 `path` 的项。
///
/// 返回实际入队的文件数。`raw.dropped_files` 是每帧事件（只在这一帧存在），同一帧只应由一个
/// 调用方消费，否则会重复上传。
fn upload_dropped_files(ctx: &egui::Context, session: &SessionHandle, remote_dir: &str) -> usize {
    let paths: Vec<std::path::PathBuf> = ctx.input(|i| {
        i.raw
            .dropped_files
            .iter()
            .filter_map(|file| file.path.clone())
            .collect()
    });
    let mut uploaded = 0;
    for path in paths {
        // 只上传真实文件；拖进来的目录不递归展开（避免误传整棵目录树）。
        if !path.is_file() {
            continue;
        }
        let Some(name) = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            continue;
        };
        let remote = join_virtual(remote_dir, &name);
        session.upload_local_file(path, &remote);
        uploaded += 1;
    }
    uploaded
}

/// 字节数的可读表示：B / KB / MB / GB（KB 起保留一位小数；整数运算避免浮点误差）。
fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    // 用 u128 做「×10 再除」得到一位小数，既避免浮点误差也避免 u64 乘法溢出。
    let scaled = |unit: u64| -> String {
        let tenths = u128::from(bytes) * 10 / u128::from(unit);
        format!("{}.{}", tenths / 10, tenths % 10)
    };
    if bytes < KB {
        format!("{bytes} B")
    } else if bytes < MB {
        format!("{} KB", scaled(KB))
    } else if bytes < GB {
        format!("{} MB", scaled(MB))
    } else {
        format!("{} GB", scaled(GB))
    }
}

/// 传输进度文本：`已传 / 总量 · 百分比`（总量未知时只显示已传）。
fn format_transfer_progress(done: u64, total: u64) -> String {
    if total == 0 {
        return format!("{} · 未知大小", format_bytes(done));
    }
    let clamped = done.min(total);
    let pct = u32::try_from(u128::from(clamped) * 100 / u128::from(total)).unwrap_or(100);
    format!(
        "{} / {} · {pct}%",
        format_bytes(clamped),
        format_bytes(total)
    )
}

/// 传输速度文本：`1.2 MB/s`；无效或非正值显示 `—/s`。
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "速度只用于展示：正值浮点转 u64 在 Rust 里饱和截断，不会回绕"
)]
fn format_speed(bytes_per_sec: f64) -> String {
    if !bytes_per_sec.is_finite() || bytes_per_sec <= 0.0 {
        return format!("{UNKNOWN}/s");
    }
    let rounded = bytes_per_sec.round() as u64;
    format!("{}/s", format_bytes(rounded))
}

/// 剩余时间估算：`剩余 12 秒` / `剩余 2 分 05 秒` / `剩余 1 小时 3 分`。
///
/// 无有效速度、总量未知或已传完时返回 `None`（不显示估算）。
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "剩余字节与速度只用于展示估算；范围远小于 f64 精确整数上限，且已钳到非负"
)]
fn format_eta(done: u64, total: u64, bytes_per_sec: f64) -> Option<String> {
    if !bytes_per_sec.is_finite() || bytes_per_sec <= 0.0 || total == 0 {
        return None;
    }
    let remaining = total.saturating_sub(done);
    if remaining == 0 {
        return None;
    }
    let secs = (remaining as f64 / bytes_per_sec).ceil().max(1.0);
    if secs >= 3600.0 {
        let hours = (secs / 3600.0).floor() as u64;
        let mins = ((secs % 3600.0) / 60.0).floor() as u64;
        return Some(format!("剩余 {hours} 小时 {mins} 分"));
    }
    let secs = secs as u64;
    if secs >= 60 {
        Some(format!("剩余 {} 分 {:02} 秒", secs / 60, secs % 60))
    } else {
        Some(format!("剩余 {secs} 秒"))
    }
}

/// 延迟分档配色：`<60ms` 绿、`<150ms` 黄、其余红。
pub(crate) fn latency_color(ms: u32) -> Color32 {
    if ms < 60 {
        Color32::from_rgb(80, 200, 120)
    } else if ms < 150 {
        Color32::from_rgb(230, 190, 60)
    } else {
        Color32::from_rgb(230, 90, 90)
    }
}

/// 数据面路径的中文标签。
pub(crate) fn transport_label(path: TransportPath) -> &'static str {
    match path {
        TransportPath::Direct => "P2P 直连",
        TransportPath::Relay => "中继",
        TransportPath::Punch => "P2P 打洞",
    }
}

/// 码率显示：`≥1000 kbps` 用 Mbps（一位小数），否则 kbps。
pub(crate) fn format_kbps(kbps: u32) -> String {
    if kbps >= 1000 {
        format!("{:.1} Mbps", f64::from(kbps) / 1000.0)
    } else {
        format!("{kbps} kbps")
    }
}

/// 虚拟路径的上一级（已在根时返回根 `""`）。
fn parent_virtual(path: &str) -> String {
    match path.trim_end_matches('/').rsplit_once('/') {
        Some((parent, _)) => parent.to_owned(),
        None => String::new(),
    }
}

/// 把当前虚拟目录与文件名拼成完整虚拟路径。
fn join_virtual(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{}/{}", dir.trim_end_matches('/'), name)
    }
}

/// 顶栏宽度的**估算预算**（只在单测里用）。
///
/// 这是「改文案 / 加控件别把顶栏撑出窗口」的机械锁：`toolbar_tier_degrades_without_overflow`
/// 断言 [`bar_estimate`] + 容器内边距 ≤ 档位下界。数值是各控件渲染宽度的上限估计，与
/// `control_center` / `status_cluster` / `category_button` 里的尺寸一一对应——**改那边要同步这里**，
/// 否则测试会在 900px 截图之前先炸。
#[cfg(test)]
mod bar_budget {
    use super::{ToolbarTier, BAR_ITEM_SPACING};

    /// 状态点（10×10 的分配区）。
    const STATUS_DOT_W: f32 = 10.0;
    /// 状态文字「已连接」12px。
    const STATE_TEXT_W: f32 = 40.0;
    /// 延迟胶囊「延迟 —」+ 左右 8 内边距。
    const LATENCY_PILL_W: f32 = 56.0;
    /// 路径文字「P2P 打洞」11.5px。
    const PATH_TEXT_W: f32 = 48.0;
    /// 模式徽标「仅观看」+ 图标 + 内边距。
    const MODE_BADGE_W: f32 = 68.0;
    /// 「请求控制」26 高 Secondary（图标 16 + 间距 8 + 文字 48 + 内边距 20）。
    const REQUEST_BTN_W: f32 = 96.0;
    /// 分隔线占位（1×20，宽 11）。
    const DIVIDER_W: f32 = 11.0;
    /// 6 个栏目按钮带文字时的宽度（8 + 图标 16 + 间距 5 + 文字 + 8）。
    const CATEGORY_TEXT_WIDTHS: [f32; 6] = [75.0, 62.0, 62.0, 62.0, 62.0, 62.0];
    /// 图标档按钮（32×32）。
    const ICON_BUTTON_W: f32 = 32.0;
    /// 「退出」Danger 文字按钮（内边距 12×2 + 文字 28）。
    const EXIT_BTN_W: f32 = 52.0;

    /// 顶栏在给定档位下的**估算宽度**（不含容器左右内边距 16）。
    ///
    /// 这是「改文案 / 加控件别把顶栏撑出窗口」的机械锁：`toolbar_tier_degrades_without_overflow`
    /// 断言它 + 16 ≤ 档位下界。数值是各控件渲染宽度的上限估计，与上面的常量一一对应。
    #[expect(
        clippy::cast_precision_loss,
        reason = "控件个数只有十来个，转 f32 算间距的精度损失不可感知"
    )]
    pub(super) fn bar_estimate(
        tier: ToolbarTier,
        has_badge: bool,
        has_request_control: bool,
    ) -> f32 {
        let mut widths: Vec<f32> = Vec::new();
        widths.push(STATUS_DOT_W);
        if tier.shows_state_text() {
            widths.push(STATE_TEXT_W);
        }
        widths.push(LATENCY_PILL_W);
        if tier.shows_path_text() {
            widths.push(PATH_TEXT_W);
        }
        if has_badge {
            widths.push(MODE_BADGE_W);
        }
        // 请求控制只在 T1 常驻（窄档从「交互」面板进，避免顶栏溢出）。
        if has_request_control && tier == ToolbarTier::Full {
            widths.push(REQUEST_BTN_W);
        }
        widths.push(DIVIDER_W);
        match tier {
            ToolbarTier::Full | ToolbarTier::NoStatusText => widths.extend(CATEGORY_TEXT_WIDTHS),
            ToolbarTier::IconsOnly => widths.extend([ICON_BUTTON_W; 6]),
            ToolbarTier::Overflow => widths.extend([ICON_BUTTON_W; 5]),
        }
        widths.push(DIVIDER_W);
        widths.push(ICON_BUTTON_W);
        widths.push(EXIT_BTN_W);
        let gaps = widths.len().saturating_sub(1) as f32;
        widths.iter().sum::<f32>() + BAR_ITEM_SPACING * gaps
    }
}

#[cfg(test)]
mod tests {
    //! 纯逻辑单测：顶栏可见性状态机、顶栏分档预算、Esc 优先级与数据面路径标签。真实的 egui 布局（浮层锚点、弹层模态层）
    //! 无法在无头环境验证，只能由这些单测锁住判定规则。

    use super::*;

    /// 像素对齐：起点与尺寸都落在整物理像素上（否则双线性采样相位落在纹素之间，字发虚）。
    #[test]
    fn snap_to_physical_rounds_both_origin_and_size() {
        // 150% 屏幕：1 物理像素 = 2/3 逻辑点。
        let rect = egui::Rect::from_min_size(egui::pos2(10.3, 4.9), egui::vec2(801.2, 601.7));
        let snapped = snap_to_physical(rect, 1.5);
        for value in [
            snapped.min.x * 1.5,
            snapped.min.y * 1.5,
            snapped.width() * 1.5,
            snapped.height() * 1.5,
        ] {
            assert!(
                (value - value.round()).abs() < 1e-3,
                "应落在整物理像素上：{value}"
            );
        }
        // 非法 DPI 按 1.0 处理，不产生 NaN。
        let fallback = snap_to_physical(rect, f32::NAN);
        assert!(fallback.min.x.is_finite() && fallback.width().is_finite());
    }

    /// 绘制比例读数：1:1 物理像素恰好是 1000‰，放大/缩小分别落在两侧。
    #[test]
    fn view_scale_permille_reports_physical_ratio() {
        // 1920 宽的远端画成 1920 物理像素（1280 逻辑点 @150%）= 1:1。
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1280.0, 720.0));
        assert_eq!(view_scale_permille(rect, (1920, 1080), 1.5), 1000);
        // 画成一半大小。
        let half = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(640.0, 360.0));
        assert_eq!(view_scale_permille(half, (1920, 1080), 1.5), 500);
        // 未知尺寸 → 0（UI 显示「—」）。
        assert_eq!(view_scale_permille(rect, (0, 0), 1.5), 0);
    }

    /// 三条路径的标签**必须互不相同**。
    ///
    /// `transport_label` 的 match 已经是穷尽的（加变体会编译失败），但穷尽**管不住写错值**：
    /// 把 `Punch` 写成「中继」照样编译通过，而它恰好是用户唯一能看见的「字节有没有过服务器」
    /// 的信号——中继与打洞的差别正是本项目要暴露给用户的那一件事。这条锁住「别把两条路合并
    /// 成一个标签」。
    #[test]
    fn transport_labels_are_distinct() {
        let labels = [
            transport_label(TransportPath::Punch),
            transport_label(TransportPath::Direct),
            transport_label(TransportPath::Relay),
        ];
        for (i, a) in labels.iter().enumerate() {
            assert!(!a.is_empty(), "标签不得为空：{labels:?}");
            for b in &labels[i + 1..] {
                assert_ne!(a, b, "不同路径不得共用同一个标签：{labels:?}");
            }
        }
    }

    /// 造一条位于窗口上缘、指定高度的工具条矩形（满宽）。
    fn toolbar_rect(height: f32) -> egui::Rect {
        egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, height))
    }

    /// 造一份决策输入（默认指针未移动、未按下、无浮层）。
    fn inputs(
        autohide: bool,
        was_visible: bool,
        pointer: Option<egui::Pos2>,
        height: f32,
        idle: Duration,
    ) -> ToolbarInputs {
        ToolbarInputs {
            autohide,
            was_visible,
            pointer,
            toolbar_rect: toolbar_rect(height),
            moved: false,
            down: false,
            idle,
            modal_open: false,
        }
    }

    #[test]
    fn autohide_off_keeps_toolbar_always_visible() {
        // autohide=false：无论指针在哪、空闲多久，都可见，且不重置活动计时。
        for pointer in [None, Some(egui::pos2(500.0, 400.0))] {
            for idle in [Duration::ZERO, Duration::from_secs(60)] {
                let d = decide_toolbar_visibility(inputs(false, false, pointer, 44.0, idle));
                assert!(d.visible, "关闭自动隐藏后工具条必须常驻");
                assert!(!d.reset_activity);
            }
        }
    }

    #[test]
    fn pointer_on_wrapped_second_row_keeps_toolbar_visible() {
        // 缺陷 3 的机械锁：工具条折行成两行（实测矩形高 88），指针停在第二行（y≈70）时仍算热区。
        // 旧判据硬编码 `y <= 44`，此时为 false → 工具条会从指针底下消失。
        let d = decide_toolbar_visibility(inputs(
            true,
            true,
            Some(egui::pos2(300.0, 70.0)),
            88.0,
            Duration::from_secs(10),
        ));
        assert!(d.visible, "指针停在折行后的第二行按钮上，工具条不该消失");
        assert!(d.reset_activity, "停在工具条上应重置空闲计时");
    }

    #[test]
    fn idle_pointer_away_hides_toolbar() {
        // 指针不在工具条矩形内且空闲超时 → 隐藏。
        let d = decide_toolbar_visibility(inputs(
            true,
            true,
            Some(egui::pos2(500.0, 400.0)),
            44.0,
            TOOLBAR_IDLE,
        ));
        assert!(!d.visible);
        assert!(!d.reset_activity);
    }

    #[test]
    fn pointer_at_top_edge_recalls_hidden_toolbar() {
        // 隐藏后指针移到上缘窄带（y <= TOOLBAR_HOT）→ 重新可见。
        let d = decide_toolbar_visibility(inputs(
            true,
            false,
            Some(egui::pos2(500.0, 2.0)),
            44.0,
            Duration::from_secs(10),
        ));
        assert!(d.visible);
    }

    /// 可见的延迟胶囊也算热区（自动隐藏后指针停在胶囊上，y 超出 6px 的上缘窄带也要重新展开）。
    /// 隐藏态的实测矩形就是胶囊（见 `render`）。
    #[test]
    fn pointer_on_latency_pill_recalls_hidden_toolbar() {
        let mut i = inputs(
            true,
            false,
            Some(egui::pos2(500.0, 12.0)),
            widgets::PILL_HEIGHT,
            Duration::from_secs(10),
        );
        i.toolbar_rect = egui::Rect::from_min_size(
            egui::pos2(460.0, 0.0),
            egui::vec2(80.0, widgets::PILL_HEIGHT),
        );
        let d = decide_toolbar_visibility(i);
        assert!(d.visible, "指针停在可见的延迟胶囊上应展开面板");
        assert!(d.reset_activity);
    }

    #[test]
    fn modal_open_keeps_toolbar_visible() {
        // 模态级浮层打开时顶栏恒可见（它是浮层的召回入口与档位读数），并重置空闲计时——
        // 关掉浮层后顶栏还该完整停留一个 `TOOLBAR_IDLE` 窗口，而不是立刻消失。
        for was_visible in [true, false] {
            for idle in [Duration::ZERO, Duration::from_secs(60)] {
                let mut i = inputs(
                    true,
                    was_visible,
                    Some(egui::pos2(500.0, 400.0)),
                    44.0,
                    idle,
                );
                i.modal_open = true;
                let d = decide_toolbar_visibility(i);
                assert!(
                    d.visible,
                    "弹层打开时工具条必须可见（was_visible={was_visible}）"
                );
                assert!(d.reset_activity, "弹层打开时应重置空闲计时");
            }
        }
    }

    /// 顶栏四档的断点（02 §6.2）与**防溢出预算**：每档「估算宽度 + 容器内边距 16」都不得超过
    /// 该档的宽度下界。改文案把按钮撑宽、或往某档塞新控件时，这条测试先炸——而不是等到 900px
    /// 截图里才发现整条被 `constrain` 推到屏幕外。
    #[test]
    fn toolbar_tier_degrades_without_overflow() {
        use super::bar_budget::bar_estimate;
        // 断点：≥900 Full / ≥760 NoStatusText / ≥620 IconsOnly / 其余 Overflow。
        assert_eq!(ToolbarTier::of(1000.0), ToolbarTier::Full);
        assert_eq!(ToolbarTier::of(900.0), ToolbarTier::Full);
        assert_eq!(ToolbarTier::of(899.0), ToolbarTier::NoStatusText);
        assert_eq!(ToolbarTier::of(760.0), ToolbarTier::NoStatusText);
        assert_eq!(ToolbarTier::of(759.0), ToolbarTier::IconsOnly);
        assert_eq!(ToolbarTier::of(620.0), ToolbarTier::IconsOnly);
        assert_eq!(ToolbarTier::of(619.0), ToolbarTier::Overflow);

        // 每档的下界（Overflow 用 620：MIN_INNER=640 时它不可达，只是公式兜底）。
        let bounds = [
            (ToolbarTier::Full, 900.0),
            (ToolbarTier::NoStatusText, 760.0),
            (ToolbarTier::IconsOnly, 620.0),
            (ToolbarTier::Overflow, 620.0),
        ];
        for (tier, bound) in bounds {
            for has_badge in [false, true] {
                let width = bar_estimate(tier, has_badge, false) + 16.0;
                assert!(
                    width <= bound,
                    "{tier:?} badge={has_badge} 估算 {width} 超出下界 {bound}"
                );
            }
        }
        // T1 满配（仅观看：模式徽标 + 请求控制）也要放得下。
        let full = bar_estimate(ToolbarTier::Full, true, true) + 16.0;
        assert!(full <= 900.0, "T1 满配估算 {full} 超出 900");

        // 降档必须真的省出宽度（否则「降级」是假的）。
        let widths: Vec<f32> = [
            ToolbarTier::Full,
            ToolbarTier::NoStatusText,
            ToolbarTier::IconsOnly,
            ToolbarTier::Overflow,
        ]
        .iter()
        .map(|tier| bar_estimate(*tier, false, false))
        .collect();
        for pair in widths.windows(2) {
            assert!(pair[0] > pair[1], "降档没有变窄：{widths:?}");
        }
    }

    /// `Esc` 的优先级：**面板 > 全屏 > 透传**。按一次 Esc 只能做一件事——面板打开时若同时
    /// 退出全屏，面板里的滑杆/下拉会跟着一起消失。
    #[test]
    fn esc_closes_panel_before_fullscreen() {
        assert_eq!(decide_esc(true, true), EscAction::ClosePanel);
        assert_eq!(decide_esc(true, false), EscAction::ClosePanel);
        assert_eq!(decide_esc(false, true), EscAction::ExitFullscreen);
        assert_eq!(decide_esc(false, false), EscAction::Passthrough);
    }

    /// 下拉面板与锁屏确认同属「模态级浮层」：顶栏恒可见 + 重置空闲计时。
    ///
    /// 与 `modal_open_keeps_toolbar_visible` 同构，但钉住的是「面板也算浮层」这条判据
    /// （`modal_layer_open` 里漏掉 `panel` 时这里先炸）。
    #[test]
    fn panel_open_keeps_toolbar_visible() {
        let mut v = RemoteView::new();
        assert!(!modal_layer_open(&v), "初始既无面板也无锁屏确认");
        v.panel = Some(ControlPanelKind::Quality);
        assert!(modal_layer_open(&v), "面板打开必须算作浮层打开");
        v.panel = None;
        v.confirm_lock = true;
        assert!(modal_layer_open(&v), "锁屏确认同样算浮层打开");

        v.confirm_lock = false;
        v.panel = Some(ControlPanelKind::Window);
        for was_visible in [true, false] {
            for idle in [Duration::ZERO, Duration::from_secs(60)] {
                let mut i = inputs(
                    true,
                    was_visible,
                    Some(egui::pos2(500.0, 400.0)),
                    44.0,
                    idle,
                );
                i.modal_open = modal_layer_open(&v);
                let d = decide_toolbar_visibility(i);
                assert!(
                    d.visible,
                    "面板打开时顶栏必须可见（was_visible={was_visible}）"
                );
                assert!(d.reset_activity, "面板打开时应重置空闲计时");
            }
        }
    }

    /// 端到端换算：两端时钟经 offset 对齐后求差；负值饱和到 0（时钟抖动不该显示负延迟）。
    #[test]
    fn e2e_ms_aligns_clocks_and_saturates_to_zero() {
        // 采集于对端 9.0s，本端此刻 10.0s，offset=0 → 1000 ms。
        assert_eq!(e2e_ms_from(10_000_000, 0, 9_000_000), 1000);
        // 对端时钟快 2s（offset=+2s）：采集时刻 11.0s 与本端 10.0s 是同一瞬间 → 约 1s。
        assert_eq!(e2e_ms_from(10_000_000, 2_000_000, 11_000_000), 1000);
        // 采集时间戳晚于「现在 + offset」→ 0，而不是下溢成一个巨大的数。
        assert_eq!(e2e_ms_from(10_000_000, 0, 12_000_000), 0);
        // 极值不 panic（饱和到 u32::MAX）。
        assert_eq!(e2e_ms_from(u64::MAX, i64::MAX, 0), u32::MAX);
        assert_eq!(e2e_ms_from(0, i64::MIN, u64::MAX), 0);
    }

    /// 角标里的固定文案：未知项必须是占位符，不能 panic、不能显示空串。
    #[test]
    fn stats_labels_cover_unknown_values() {
        assert_eq!(dash(""), UNKNOWN);
        assert_eq!(dash("xcap"), "xcap");
        assert_eq!(dash_opt(None), UNKNOWN);
        assert_eq!(dash_opt(Some("")), UNKNOWN);
        assert_eq!(codec_label(None), UNKNOWN);
        assert_eq!(codec_label(Some(CodecId::H264)), "H.264 4:2:0");
        assert_eq!(codec_label(Some(CodecId::H265)), "H.265 4:2:0/4:4:4");
        assert_eq!(codec_label(Some(CodecId::Vp9)), "VP9 4:4:4");
        assert_eq!(opt_yes_no(None), UNKNOWN);
        assert_eq!(opt_yes_no(Some(false)), "否");
        // `e2e_ms == 0` 是「尚未估计」的哨兵，不能显示成一个真实的 0 ms。
        assert_eq!(e2e_cell(None), UNKNOWN);
        assert_eq!(e2e_cell(Some(0)), UNKNOWN);
        assert_eq!(e2e_cell(Some(42)), "42 ms");
        assert_eq!(format_us(500), "0.5 ms");
        assert_eq!(format_permille(125), "12.5%");
        assert_eq!(format_avg_keyframe(0, 0), UNKNOWN);
        assert_eq!(format_duration(125), "02:05");
    }

    /// 首帧未到的等待文案必须按会话阶段区分（等待确认 / 建立通道 / 等待首帧）。
    #[test]
    fn waiting_copy_distinguishes_session_phases() {
        let negotiating = waiting_copy(SessionState::Negotiating);
        assert!(
            negotiating.title.contains("等待对方确认"),
            "{negotiating:?}"
        );
        assert!(negotiating.subtitle.contains("45"), "{negotiating:?}");
        assert!(negotiating.subtitle.contains("允许"), "{negotiating:?}");
        assert!(negotiating.cancellable, "等待确认阶段应能取消连接");

        let connecting = waiting_copy(SessionState::Connecting);
        assert!(connecting.title.contains("安全通道"), "{connecting:?}");
        assert!(
            connecting.subtitle.contains("P2P") && connecting.subtitle.contains("中继"),
            "{connecting:?}"
        );
        assert!(connecting.cancellable);

        let active = waiting_copy(SessionState::Active);
        assert!(active.title.contains("首帧"), "{active:?}");
        assert!(active.subtitle.contains("首帧到达"), "{active:?}");
        assert!(active.cancellable);

        // 三种阶段文案互不相同，避免回归成「一律显示正在接收远端画面」。
        assert_ne!(negotiating.title, connecting.title);
        assert_ne!(connecting.title, active.title);
        assert_ne!(negotiating.title, active.title);
    }

    /// 会话窗口标题：非完全控制模式带上模式后缀。
    #[test]
    fn session_window_title_includes_mode_for_non_control() {
        assert_eq!(
            session_window_title(RemoteMode::Control, "NAS", SessionState::Active),
            "远程控制 — NAS · 已连接"
        );
        assert_eq!(
            session_window_title(RemoteMode::ViewOnly, "NAS", SessionState::Active),
            "远程控制（仅观看） — NAS · 已连接"
        );
        assert_eq!(
            session_window_title(RemoteMode::FileTransfer, "NAS", SessionState::Negotiating),
            "远程控制（仅文件传输） — NAS · 协商中"
        );
    }

    /// 「请求控制」反查目标 client_name：命中展示名用 client_name，否则用展示名兜底。
    #[test]
    fn resolve_peer_client_name_prefers_client_name_and_falls_back() {
        let peers = vec![RemotePeerInfo {
            client_name: "home-nas".to_owned(),
            display_name: "HOME-NAS".to_owned(),
            platform: "windows".to_owned(),
            displays: 2,
        }];
        assert_eq!(resolve_peer_client_name(&peers, "HOME-NAS"), "home-nas");
        assert_eq!(resolve_peer_client_name(&peers, "OFFLINE-PC"), "OFFLINE-PC");
        assert_eq!(resolve_peer_client_name(&[], "HOME-NAS"), "HOME-NAS");
    }

    /// 文件传输的字节 / 进度 / 速度 / 剩余时间格式化。
    #[test]
    fn transfer_formatting_helpers() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(format_bytes(3 * 1024 * 1024 + 512 * 1024), "3.5 MB");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1.0 GB");

        assert_eq!(format_transfer_progress(0, 0), "0 B · 未知大小");
        assert_eq!(format_transfer_progress(512, 1024), "512 B / 1.0 KB · 50%");
        assert_eq!(
            format_transfer_progress(2048, 1024),
            "1.0 KB / 1.0 KB · 100%",
            "超出总量时按 100% 封顶"
        );

        assert_eq!(format_speed(1024.0), "1.0 KB/s");
        assert_eq!(format_speed(0.0), "—/s");
        assert_eq!(format_speed(f64::NAN), "—/s");

        assert_eq!(format_eta(0, 1024, 512.0), Some("剩余 2 秒".to_owned()));
        assert_eq!(
            format_eta(0, 600 * 1024, 1024.0),
            Some("剩余 10 分 00 秒".to_owned())
        );
        assert_eq!(format_eta(1024, 1024, 512.0), None, "已传完不再估算");
        assert_eq!(format_eta(0, 1024, 0.0), None, "无有效速度不估算");
        assert_eq!(format_eta(0, 0, 512.0), None, "总量未知不估算");
    }
}
