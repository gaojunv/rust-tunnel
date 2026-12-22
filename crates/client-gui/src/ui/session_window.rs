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

use egui::{Color32, RichText, Ui};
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
    display_size, download_dir, FramePaint, RemoteView, ViewScale, WindowSize, MIN_INNER,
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

/// 首帧尚未实测到工具条矩形时的兜底热区高度（逻辑点）。
///
/// 工具条现在是**浮层**、不再参与布局，因此这个值只用于「指针是否停在工具条上」的几何判据；
/// 实测矩形一到（见 [`RemoteView::toolbar_rect`]）就不再使用它。它也不再承担任何占位职责——
/// 浮层不影响中央面板的可用区域，画面不会因工具条隐现而位移。
const TOOLBAR_FALLBACK_HEIGHT: f32 = widgets::PILL_HEIGHT;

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
    // 主窗口会话条的高亮与切换菜单的「当前」随之更新，用户不必再回主窗口点一次。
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
    // 保留在引擎里，可经工具条切换菜单 / 「远程」页的「显示窗口」召回；要结束会话请用工具条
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
    // 选中前它回退到纹理尺寸——「流畅」档整体缩放过半，鼠标落点会明显偏移。旧工具条靠每帧渲染
    // `display_selector` 顺手同步单显示器；现在选择器进了设置弹层，必须在这里补上。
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
    // 设置弹层在画面**之后**画：它要以浮层身份盖在画面与工具条之上，并吃掉本帧的 Esc
    // （`Modal::should_close` 会消费它，故 `handle_shortcuts` 在弹层打开时不碰 Esc）。
    settings_modal(ctx, &mut v, session, &state);
    // 锁屏二次确认弹层：与设置弹层同一套「模态期间不注入输入、Esc 只关弹层」的规则。
    lock_confirm_modal(ctx, &mut v, session);
    // 首次会话操作提示：不抢焦点、不挡操作；提示本身是可交互浮层，点它的按钮不会注入远端
    // （`capture_input` 用 `layer_id_at` 判定指针是否在画面面板层上）。
    session_hint(ctx, &mut v);

    // 本帧没捕获到（模式非完全控制 / 画面还没到 / 独占组合键刚被拦下 / 切换菜单展开），或窗口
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

/// 本端快捷键：`F11` 切全屏；全屏时 `Esc` 退出全屏（非全屏的 `Esc` 照常透传给远端，见
/// [`RemoteView::capture_input`] 对事件流的过滤）。
///
/// 设置弹层打开时**不处理** Esc：那是「关掉弹层」的语义，由 `egui::Modal::should_close` 自己
/// 消费（它 `consume_key` 掉这一帧的 Esc），本端若同时退出全屏，用户按一次 Esc 会连做两件事。
/// 会话切换快捷键见 [`handle_switch_shortcuts`]：独占键盘与模态弹层打开时整块跳过。
fn handle_shortcuts(
    ctx: &egui::Context,
    v: &mut RemoteView,
    session: &SessionHandle,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
) {
    // 菜单只该在工具条可用时存在：若同时弹出了设置或锁屏确认（模态层独占输入），先收起菜单，
    // 免得关掉模态层后它又「复活」在画面上。
    if v.switch_menu_open && (v.settings_open || v.confirm_lock) {
        v.switch_menu_open = false;
    }
    // 会话切换快捷键只在「非独占键盘、且无模态弹层」时生效：独占键盘的语义是除退出组合键外
    // 全部键盘都给远端，本端截走 Ctrl+Tab 会破坏它；设置 / 锁屏确认弹层正在收集按键。
    if !v.exclusive_keyboard && !v.settings_open && !v.confirm_lock {
        // 切换菜单展开时 Esc 先关菜单（`consume_key` 消费掉这一下，本帧不再当成退出全屏）。
        if v.switch_menu_open
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            v.switch_menu_open = false;
            return;
        }
        handle_switch_shortcuts(ctx, session, sessions, &state.sessions);
    }
    if ctx.input(|i| i.key_pressed(egui::Key::F11)) {
        v.fullscreen = !v.fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(v.fullscreen));
    } else if v.fullscreen
        && !v.settings_open
        && !v.confirm_lock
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

/// 会话窗口里的会话切换快捷键：动作与工具条切换菜单、主窗口会话条完全一致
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

/// 工具条自动隐藏：指针移动、位于工具条**实测矩形**内、或指针按下时显示并重置计时；静止超时后隐藏。
/// 设置弹层打开期间**恒可见**——否则用户改完设置一抬头，工具条已经消失了。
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
        // 任何模态弹层 / 切换菜单（设置 / 锁屏确认 / 会话切换）打开期间工具条都保持可见——
        // 它们是弹层的召回入口，也是「当前档位」的读数；用户关掉后还应完整停留一个
        // `TOOLBAR_IDLE` 窗口。
        modal_open: v.settings_open || v.confirm_lock || v.switch_menu_open,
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
    /// 设置弹层是否打开（打开时工具条恒可见，见 [`decide_toolbar_visibility`]）。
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
        // 设置弹层打开：工具条必须留在原地（它是弹层的召回入口，也是「当前档位」的读数）。
        // 同时重置活动计时——用户关掉弹层后，工具条还该完整停留一个 `TOOLBAR_IDLE` 窗口。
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

/// 首帧尚未实测到工具条矩形时的兜底热区：窗口上缘一条 [`TOOLBAR_FALLBACK_HEIGHT`] 高的满宽带。
fn toolbar_fallback_rect() -> egui::Rect {
    egui::Rect::from_min_size(
        egui::pos2(0.0, 0.0),
        egui::vec2(1.0e6, TOOLBAR_FALLBACK_HEIGHT),
    )
}

/// 渲染窗口主体。`embedded` 分支（集成不支持多窗口时的兜底）退化为一个 egui 窗口承载同样内容。
///
/// # 浮层，而不是面板（缺陷「隐现挪动/缩放画面」的根除）
///
/// 工具条、重连提示、统计角标一律是 `egui::Area`/`egui::Window` 浮层，**不参与布局**：画面矩形
/// 只由窗口尺寸与缩放档位决定。于是工具条隐现既不改变 `Fit` 档的画面尺寸，也不上移固定档的画面
/// 原点——过去 `TopBottomPanel` 一注册就从中央区域扣掉自身高度，隐藏时占位为 0，画面会跳动；
/// 那套「缓存高度常驻占位」的机制随浮层一并删除了。**别再改回面板**。
///
/// # 顶部延迟胶囊 ↔ 贴顶面板
///
/// 窗口上缘**只画一个**浮层，两者互斥、上缘位置完全一致（都贴 y = 0、都上角直角）：
/// - 收起 / 自动隐藏 → 一枚小胶囊（只有延迟读数 + 下拉箭头），点它展开；
/// - 展开 → 一条贴顶面板（状态 + 延迟 + 档位 + 声音 + 动作），收起靠面板上的 `ChevronUp`。
///
/// 不要把两者同时画出来：延迟会在胶囊和面板里各出现一次，而且「小胶囊 + 大面板」两截叠在
/// 一起既重复又不成形状。
#[expect(
    clippy::too_many_lines,
    reason = "窗口主体按「中央画面 / 顶部浮层 / 重连条 / 侧栏 / 切换菜单 / 统计角标」顺序铺陈，拆分只会把同一组参数反复传递"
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
                // 设置弹层打开时不画顶部浮层：它属于前景层，会与 Modal 叠在一起互相遮挡。
                if !v.settings_open {
                    if v.toolbar_collapsed {
                        collapsed_pill(ui, v, state);
                    } else if v.toolbar_visible {
                        let bar = theme::toolbar_frame(ui.style()).show(ui, |ui| {
                            toolbar_contents(ui, v, session, sessions, state, active);
                        });
                        // 实测矩形供**下一帧**的热区判据用（见 `update_toolbar_visibility`）。
                        v.toolbar_rect = Some(bar.response.rect);
                    }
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
        // 嵌入模式没有独立原生窗口：切换菜单同样以浮层画在内容之上。
        if v.switch_menu_open && !v.settings_open {
            switch_menu_overlay(ctx, v, session, sessions, state);
        }
        return;
    }

    // 画面先铺满整块中央区域（浮层不影响它的可用矩形）。
    egui::CentralPanel::default()
        .frame(theme::scene_frame(&ctx.style()))
        .show(ctx, |ui| scene(ui, v, session, active));

    // 顶部只画**一个**浮层，二者互斥：
    // - 面板开着（`!collapsed && visible`）→ 一条贴顶面板，延迟等读数在它自己里面；
    // - 收起 / 自动隐藏 → 一枚同样贴顶的小胶囊，它既是唯一读数，也是重新展开的入口。
    // 两截同时出现既重复显示延迟，又会变成「小胶囊 + 大面板」的怪形状。
    let panel_open = !v.toolbar_collapsed && v.toolbar_visible;
    let rect = if v.settings_open {
        // 设置弹层打开：本帧不画顶部浮层（原因见嵌入分支注释），沿用上一帧的实测矩形。
        v.toolbar_rect.unwrap_or_else(toolbar_fallback_rect)
    } else if panel_open {
        let bar = egui::Area::new(egui::Id::new("session_toolbar"))
            .order(egui::Order::Foreground)
            // 贴顶：锚点 y = 0，上缘不留缝（面板上角是直角，见 `toolbar_frame_top`）。
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                theme::toolbar_frame_top(ui.style()).show(ui, |ui| {
                    toolbar_contents(ui, v, session, sessions, state, active);
                });
            });
        bar.response.rect
    } else {
        // 点胶囊即展开（`expand_toolbar`），计时也随之重置。
        let pill = egui::Area::new(egui::Id::new("session_toolbar_pill"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| collapsed_pill(ui, v, state));
        pill.response.rect
    };
    // 热区 = 当前那一个浮层的实测矩形（面板或胶囊）；设置弹层打开时不更新（本帧没画）。
    if !v.settings_open {
        v.toolbar_rect = Some(rect);
    }

    // 会话切换菜单：浮在工具条正下方，不参与布局、不改变画面矩形（与工具条同为前景浮层）。
    if v.switch_menu_open && !v.settings_open {
        switch_menu_overlay(ctx, v, session, sessions, state);
    }

    // 重连提示浮在工具条下方（同为浮层：它出现/消失也不该挪动画面）。
    if v.reconnect_note.is_some() {
        egui::Area::new(egui::Id::new("session_reconnect"))
            .order(egui::Order::Foreground)
            .anchor(
                egui::Align2::CENTER_TOP,
                egui::vec2(0.0, widgets::PILL_HEIGHT + 44.0),
            )
            .show(ctx, |ui| {
                theme::card_frame(ui.style()).show(ui, |ui| {
                    reconnect_strip(ui, v, session);
                });
            });
    }

    if v.side_panel_open {
        // 侧栏是**面板**（而不是浮层）：它确实要占据右侧一条，画面随之变窄——这是用户主动展开的
        // 结果，不是工具条那种隐现。标题栏自带关闭按钮，避免用户只能再点一次工具条上的「文件」。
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

    // 模态弹层（设置 / 锁屏确认）打开时不画统计角标：模态层要独占视线，读数在弹层底部已有摘要。
    if v.stats_overlay && !v.settings_open && !v.confirm_lock {
        stats_overlay(ctx, v, active, state);
    }
}

/// 浮动工具条的内容（`ui` 位于 `theme::toolbar_frame*` 之内）。
///
/// 分组（从左到右）：状态组（状态点 + 延迟胶囊 + 路径）｜档位摘要芯片（同时是设置入口）｜
/// 工具组（声音 / 文件 / 全屏 / 锁屏，中继会话另有升级 P2P）｜窗口组（收起 / 隐藏 / 结束）。
/// 组间用 16px 细竖线分隔，不再用通高 `ui.separator()` 把工具条切成格子。
fn toolbar_contents(
    ui: &mut Ui,
    v: &mut RemoteView,
    session: &SessionHandle,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
) {
    let p = theme::palette(ui.style());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
        // 会话切换入口：多开（>1 条会话，含被控会话）时才占位；单会话保持旧工具条干净。
        // 当前条目是「本窗口会话」而不是焦点会话——用户在别的窗口操作时这里仍指认自己。
        if state.sessions.len() > 1 {
            let count = state.sessions.len();
            let resp = widgets::summary_chip(
                ui,
                Icon::Switch,
                &format!("{count} 台"),
                "切换远程会话（Ctrl+Tab 下一个 · Ctrl+Shift+Tab 上一个 · Ctrl+1…9 直达）",
            );
            if resp.clicked() {
                v.switch_menu_open = !v.switch_menu_open;
            }
            widgets::toolbar_divider(ui);
        }
        // 状态点：延迟已知时按延迟上色（一眼看出链路好坏），否则用弱色。
        let dot = state.latency_ms.map_or(p.text_weak, latency_color);
        widgets::status_dot(ui, dot, state_label(active.state));
        match state.latency_ms {
            Some(ms) => widgets::pill(ui, &format!("{ms} ms"), latency_color(ms), p.accent_dim),
            None => {
                ui.label(RichText::new("延迟 —").color(p.text_weak).size(12.0));
            }
        }
        if let Some(path) = state.transport {
            ui.label(
                RichText::new(transport_label(path))
                    .color(p.text_weak)
                    .size(11.5),
            );
        }
        // 非「完全控制」模式常驻显示模式徽标：否则用户会以为按钮坏了/画面点不动。
        if active.mode != RemoteMode::Control {
            let tip = if active.mode == RemoteMode::ViewOnly {
                "仅观看：键鼠输入不会发送到远端；可点右侧「请求控制」重新申请完全控制"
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
        // 仅观看时给一个显式升级入口：先松开本端输入、结束只读会话，再向同一对端重新请求
        // 完全控制（对方需要再次确认接入）。
        if active.mode == RemoteMode::ViewOnly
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

        widgets::toolbar_divider(ui);

        // 当前档位摘要 = 设置入口：带齿轮的芯片按钮比裸文字更像可点的控件。
        let summary = format!("{} · {} fps", v.quality.label(), v.frame_rate());
        if widgets::summary_chip(
            ui,
            Icon::Settings,
            &summary,
            "打开会话设置（画质 / 帧率 / 显示器 / 缩放 / 交互）",
        )
        .clicked()
        {
            v.settings_open = true;
            // 两个浮层互斥：开设置就把切换菜单收起来，免得关掉设置后菜单又冒出来。
            v.switch_menu_open = false;
        }
        // 多显示器时在工具条上直接给一个紧凑下拉，不必打开设置弹层就能切屏。
        toolbar_display_switch(ui, v, session);

        widgets::toolbar_divider(ui);
        audio_controls(ui, v, session, state);
        toolbar_actions(ui, v, session, active, state.transport, &p);
    });
}

/// 工具条上的多显示器快捷切换：只有一台显示器时不占位（设置弹层里仍有选择器）。
fn toolbar_display_switch(ui: &mut Ui, v: &mut RemoteView, session: &SessionHandle) {
    let displays = v.displays();
    if displays.len() <= 1 {
        return;
    }
    let current = v
        .selected_display()
        .or_else(|| displays.first().map(|d| d.id));
    let current_name = current
        .and_then(|id| displays.iter().find(|d| d.id == id))
        .map_or("显示器", |d| d.name.as_str());
    let mut picked = current;
    egui::ComboBox::from_id_salt("session_toolbar_display")
        .width(108.0)
        .selected_text(RichText::new(current_name).size(12.0))
        .show_ui(ui, |ui| {
            for display in &displays {
                ui.selectable_value(&mut picked, Some(display.id), display.name.as_str());
            }
        });
    if let Some(id) = picked.filter(|id| Some(*id) != current) {
        v.set_selected_display(id, session);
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

/// 工具条上的声音开关。
///
/// - 开关**同时**是本端静音与「让对端停止采集」：停止采集省 ~100 kbps，也少一份隐私暴露；
/// - 开启态用强调色浅底标示（和文件 / 全屏开关同一套激活语言）；
/// - 播放音量是「进去改一次」的东西，放在[会话设置](settings_sections)里；
/// - 对端不可用时整枚禁用，悬停显示原因。
fn audio_controls(ui: &mut Ui, v: &mut RemoteView, session: &SessionHandle, state: &RemoteUiState) {
    let available = state.audio_available;
    // 图标跟**本地意图**走，而不是对端回报的 `state.audio_enabled`：后者要等一个来回去
    // 更新（甚至可能一直不更新），点下去没有即时反馈就会像「按钮坏了」。对端的真实状态
    // 放在悬停提示与统计角标里。
    let icon = if v.audio_enabled {
        Icon::Speaker
    } else {
        Icon::SpeakerMuted
    };
    let tip = if !available {
        state
            .audio_reason
            .as_deref()
            .unwrap_or("本机或对端没有音频能力")
            .to_owned()
    } else if !v.audio_enabled {
        "开启声音转发".to_owned()
    } else if state.audio_enabled {
        "静音（同时停止对端采集，省带宽）".to_owned()
    } else if let Some(reason) = state.audio_reason.as_deref() {
        // 已请求但没在转发：被控端本地停止、设备故障或还没起播。
        format!("已请求转发，但对端未在发送：{reason}")
    } else {
        "已请求转发，等待对端开始发送".to_owned()
    };
    let response = widgets::toolbar_toggle_enabled(ui, icon, v.audio_enabled, available, &tip);
    if available && response.clicked() {
        v.audio_enabled = !v.audio_enabled;
        session.set_audio_enabled(v.audio_enabled);
    }
}

/// 工具条的动作区：一律用图标按钮（文字按钮在窄窗口下会把工具条撑成两三行）。
///
/// 仍按**从左到右**排：`egui::Area` 按内容自适应宽度，`right_to_left` 会把第一个控件推到
/// 「可用宽度」的右缘（Area 的可用宽度是整个视口），整张卡片会被撑到全屏宽。
/// 工具组在前（文件、全屏、锁屏），窗口组在后（收起、隐藏窗口、红色结束）。
fn toolbar_actions(
    ui: &mut Ui,
    v: &mut RemoteView,
    session: &SessionHandle,
    active: &ActiveSessionInfo,
    transport: Option<TransportPath>,
    p: &theme::Palette,
) {
    if widgets::toolbar_toggle(ui, Icon::Download, v.side_panel_open, "文件传输与剪贴板").clicked()
    {
        v.side_panel_open = !v.side_panel_open;
    }
    if widgets::toolbar_toggle(
        ui,
        Icon::Monitor,
        v.fullscreen,
        "切换全屏（F11；全屏时 Esc 退出）",
    )
    .clicked()
    {
        v.fullscreen = !v.fullscreen;
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::Fullscreen(v.fullscreen));
    }
    // 锁屏只在「完全控制」模式可用：仅观看/仅文件传输不该改变远端机器状态。
    let can_lock = active.mode == RemoteMode::Control;
    let lock = ui
        .add_enabled_ui(can_lock, |ui| {
            let color = (!can_lock).then_some(p.text_disabled);
            widgets::toolbar_icon_colored(
                ui,
                Icon::Lock,
                "锁定远端屏幕（会先弹出二次确认；锁屏后画面可能无法继续采集）",
                color,
            )
        })
        .inner;
    let lock = if can_lock {
        lock
    } else {
        lock.on_disabled_hover_text("仅『完全控制』模式可锁定远端屏幕")
    };
    if lock.clicked() {
        // 锁屏不可逆（且 GUI 被控端锁屏后可能无法继续采集画面）→ 先弹确认框，
        // 由 `lock_confirm_modal` 在用户确认后才真正调用 `session.lock_screen()`。
        v.confirm_lock = true;
    }
    // 只在中继会话上出现：再点一次也只是「再试一次打洞」，不会打断会话。
    if transport == Some(TransportPath::Relay)
        && widgets::toolbar_icon_colored(
            ui,
            Icon::Route,
            "立即尝试把会话升级到 P2P（当前走中继；失败不影响会话）",
            Some(p.accent),
        )
        .clicked()
    {
        session.trigger_migration();
    }

    widgets::toolbar_divider(ui);

    if widgets::toolbar_icon(ui, Icon::ChevronUp, "收起成顶部延迟胶囊（点胶囊展开）").clicked()
    {
        v.collapse_toolbar();
    }
    if widgets::toolbar_icon(
        ui,
        Icon::ChevronDown,
        "隐藏窗口但保留会话（结束会话请用红色按钮）；在「远程」Tab 可点「显示窗口」召回",
    )
    .clicked()
    {
        hide_window(ui.ctx(), v, session);
    }

    widgets::toolbar_divider(ui);

    if widgets::toolbar_close(ui, "结束本次远程会话").clicked() {
        session.abort();
    }
}

/// 工具条「会话切换」下拉浮层：列出 `state.sessions` 全部会话，点击切换、行尾 ✕ 单独断开。
///
/// 浮层是 `egui::Area`（前景层）：`capture_input` 在 `switch_menu_open` 时直接返回，工具条自动
/// 隐藏也把它视为模态（见 `update_toolbar_visibility`），所以点菜单不会注入远端、工具条也不会
/// 在菜单还开着时淡出。点菜单外部 / Esc / 再点按钮都会关闭。
fn switch_menu_overlay(
    ctx: &egui::Context,
    v: &mut RemoteView,
    session: &SessionHandle,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
) {
    // 锚在工具条实测底边下方 6px（首帧尚未测得时退回贴顶默认高度）。
    let top = v.toolbar_rect.map_or(44.0, |rect| rect.bottom()) + 6.0;
    let area = egui::Area::new(egui::Id::new("session_switch_menu"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, top))
        .show(ctx, |ui| {
            theme::card_frame(ui.style()).show(ui, |ui| {
                switch_menu_contents(ui, ctx, v, session, sessions, state);
            });
        });
    let menu_rect = area.response.rect;
    let pointer = ctx.input(|i| i.pointer.interact_pos());
    let pressed = ctx.input(|i| i.pointer.any_pressed());
    // 落在菜单外、也不在工具条上（可能是点切换按钮本身，由按钮的 clicked 决定开合）才收起。
    let inside = pointer.is_some_and(|pos| {
        menu_rect.contains(pos) || v.toolbar_rect.is_some_and(|bar| bar.contains(pos))
    });
    if pressed && !inside {
        v.switch_menu_open = false;
        ctx.request_repaint();
    }
}

/// 切换菜单的内容：会话行（状态点 / 对端名 / 模式 / 延迟 / ✕）与底部快捷键提示。
#[expect(
    clippy::too_many_lines,
    reason = "菜单头 / 会话列表行（状态点+徽标+延迟+✕）/ 底部快捷键提示与动作分派放在一起才看得出交互顺序"
)]
fn switch_menu_contents(
    ui: &mut Ui,
    ctx: &egui::Context,
    v: &mut RemoteView,
    session: &SessionHandle,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
) {
    let p = theme::palette(ui.style());
    ui.set_width(316.0);
    ui.horizontal(|ui| {
        icons::icon(ui, Icon::Switch, 14.0, p.accent);
        ui.label(
            RichText::new("切换会话")
                .font(icons::heading_font(13.5))
                .color(p.text),
        );
        widgets::right_row_sized(ui, 18.0, |ui| {
            widgets::badge(
                ui,
                &format!("{} 个", state.sessions.len()),
                widgets::Tone::Neutral,
                None,
            );
        });
    });
    ui.add_space(6.0);
    widgets::divider(ui);
    ui.add_space(4.0);

    // 整行点击用原始指针位置判定：✕ 是正常按钮（自己消费点击），行内其余文字/点只是 hover
    // 控件，故「点在行矩形内且不是 ✕」就是切换——不必再注册一个会与 ✕ 抢命中顺序的大热区。
    let click_pos = ui.input(|i| {
        i.pointer
            .primary_clicked()
            .then(|| i.pointer.interact_pos())
            .flatten()
    });
    let mut switch_to: Option<(String, SessionRole)> = None;
    let mut abort_sid: Option<String> = None;
    for summary in &state.sessions {
        let is_own = summary.session_id == session.id();
        let fill = if summary.focused {
            p.accent_dim
        } else {
            Color32::TRANSPARENT
        };
        let stroke = if summary.focused {
            egui::Stroke::new(1.0_f32, p.accent)
        } else {
            egui::Stroke::NONE
        };
        let frame = egui::Frame::new()
            .fill(fill)
            .stroke(stroke)
            .corner_radius(egui::CornerRadius::same(7))
            .inner_margin(egui::Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let dot = session_state_color(summary, &p);
                    let (dot_rect, _) =
                        ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                    ui.painter().circle_filled(dot_rect.center(), 3.6, dot);
                    ui.label(
                        RichText::new(summary.peer_name.as_str())
                            .strong()
                            .size(12.5)
                            .color(p.text),
                    );
                    if summary.role == SessionRole::Controlled {
                        widgets::badge(ui, "被控中", widgets::Tone::Warn, None);
                    } else if summary.mode != RemoteMode::Control {
                        widgets::badge(ui, mode_short(summary.mode), widgets::Tone::Accent, None);
                    }
                    if let Some(ms) = summary.latency_ms {
                        ui.label(
                            RichText::new(format!("{ms} ms"))
                                .size(11.0)
                                .color(latency_color(ms)),
                        );
                    }
                    widgets::right_row_sized(ui, 24.0, |ui| {
                        // right_to_left：先加的在最右。✕ 最右，其次是「本窗口 / 焦点」标记。
                        if widgets::icon_button_colored(
                            ui,
                            Icon::Close,
                            "断开此会话（不影响其它会话）",
                            Some(p.text_weak),
                        )
                        .clicked()
                        {
                            abort_sid = Some(summary.session_id.clone());
                        }
                        if is_own {
                            ui.label(RichText::new("本窗口").size(11.0).color(p.text_weak));
                        } else if summary.focused {
                            icons::icon(ui, Icon::Check, 13.0, p.accent);
                        }
                    });
                });
            });
        let rect = frame.response.rect;
        let hovering = ui.rect_contains_pointer(rect);
        if hovering {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        // ✕ 命中时不切换（✕ 按钮自己已经处理这次点击）。
        if abort_sid.as_deref() != Some(summary.session_id.as_str()) {
            if let Some(pos) = click_pos {
                if rect.contains(pos) && hovering {
                    switch_to = Some((summary.session_id.clone(), summary.role));
                }
            }
        }
    }
    ui.add_space(4.0);
    widgets::divider(ui);
    ui.add_space(2.0);
    ui.label(
        RichText::new("Ctrl+Tab 下一个 · Ctrl+Shift+Tab 上一个 · Ctrl+1…9 直达")
            .size(11.0)
            .color(p.text_weak),
    );

    if let Some((session_id, role)) = switch_to {
        if session_id == session.id() {
            // 点的是本窗口自己的行：视图锁此刻正被本回调持有（`session_viewport_ui`），
            // 不能再走 `activate` 去锁同一个视图（自死锁）；只需把引擎焦点对齐到本会话。
            session.focus();
        } else {
            sessions.activate(ctx, session.manager(), &session_id, role);
        }
        v.switch_menu_open = false;
    }
    if let Some(session_id) = abort_sid {
        session.manager().abort_session(&session_id);
        v.switch_menu_open = false;
    }
}

/// 会话摘要的状态点颜色：活跃会话按延迟上色（与工具条同源），协商 / 建立中用警告色。
fn session_state_color(summary: &SessionSummary, p: &theme::Palette) -> Color32 {
    match summary.state {
        SessionState::Active => summary.latency_ms.map_or(p.ok, latency_color),
        SessionState::Negotiating | SessionState::Connecting => p.warn,
        SessionState::Ended => p.text_disabled,
    }
}

/// 顶部延迟胶囊（工具条面板的收起形态）：一枚贴着上缘的小胶囊，显示当前链路延迟。
///
/// 「只显示延迟」是用户的原话，所以这里**不**再放状态点、路径、档位摘要——多一个字符就多挡一点
/// 画面。延迟未知时显示 `延迟 —`，形状与有值时一致（收起的工具条不会因为一次心跳丢包而跳大小）。
///
/// 点它 = 展开面板（[`RemoteView::expand_toolbar`]）。面板展开时**不再画胶囊**——延迟在面板里
/// 已经有一份，两截同显既重复又难看；收起是面板上的「收起」按钮（`ChevronUp`）或自动隐藏。
fn collapsed_pill(ui: &mut Ui, v: &mut RemoteView, state: &RemoteUiState) {
    let p = theme::palette(ui.style());
    let (text, color) = state.latency_ms.map_or_else(
        || ("延迟 —".to_owned(), p.text_weak),
        |ms| (format!("{ms} ms"), latency_color(ms)),
    );
    if widgets::pill_button(ui, &text, color, "展开工具条").clicked() {
        v.expand_toolbar();
    }
}

/// 会话设置弹层：旧工具条上所有「进去改一次」的项都在这里。
///
/// 用 `egui::Modal`（而非自绘浮窗）是为了让输入天然被隔断：模态层铺满整屏并吃掉背景点击，
/// [`RemoteView::capture_input`] 又在 `settings_open` 时直接返回——于是弹层里的每一次点击与
/// 按键都不会被注入远端（把 Ctrl+A 之类的本地操作发给远端是灾难）。关掉弹层的那一次指针活动
/// 会重置自动隐藏计时，否则用户改完设置、手没动，工具条会在松手 3 秒后立刻消失。
fn settings_modal(
    ctx: &egui::Context,
    v: &mut RemoteView,
    session: &SessionHandle,
    state: &RemoteUiState,
) {
    if !v.settings_open {
        return;
    }
    let resp = egui::Modal::new(egui::Id::new("session_settings")).show(ctx, |ui| {
        ui.set_width(520.0);
        let p = theme::palette(ui.style());
        let mut close = false;

        // 头部：图标砖 + 标题 + 一句说明 + 右上关闭。
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::hover());
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::same(9), p.accent_dim);
            icons::paint(
                ui.painter(),
                egui::Rect::from_center_size(rect.center(), egui::Vec2::splat(18.0)),
                Icon::Settings,
                p.accent,
                1.6,
            );
            ui.add_space(4.0);
            ui.vertical(|ui| {
                ui.label(
                    RichText::new("会话设置")
                        .font(icons::heading_font(18.0))
                        .color(p.text),
                );
                ui.add_space(1.0);
                ui.label(
                    RichText::new("改动立即生效并自动记忆")
                        .size(11.5)
                        .color(p.text_weak),
                );
            });
            widgets::right_row(ui, |ui| {
                if widgets::icon_button(ui, Icon::Close, "关闭设置").clicked() {
                    close = true;
                }
            });
        });
        ui.add_space(10.0);

        // 限高滚动：按视口高度动态留出头部与底部摘要/按钮的位置。写死 430 时，默认
        // 750×520 的会话窗口里弹层会比视口还高、被垂直居中顶出上沿（标题与头部看不到）。
        let scroll_max = (ctx.screen_rect().height() - 214.0).max(150.0);
        egui::ScrollArea::vertical()
            .id_salt("session_settings_scroll")
            .max_height(scroll_max)
            .auto_shrink([false, true])
            .show(ui, |ui| settings_sections(ui, v, session));

        ui.add_space(8.0);
        widgets::divider(ui);
        ui.add_space(8.0);

        // 底部摘要：当前链路的关键读数（带色调的小徽标），省得为看一眼延迟去开统计角标。
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
            if let Some(ms) = state.latency_ms {
                widgets::badge(ui, &format!("延迟 {ms} ms"), latency_tone(ms), None);
            }
            if let Some(path) = state.transport {
                widgets::badge(ui, transport_label(path), widgets::Tone::Neutral, None);
            }
            let (width, height) = v.frame_dims();
            if width > 0 && height > 0 {
                widgets::badge(
                    ui,
                    &format!("{width}×{height}"),
                    widgets::Tone::Neutral,
                    None,
                );
            }
            if let Some(ms) = state.decode_ms {
                widgets::badge(ui, &format!("解码 {ms} ms"), widgets::Tone::Neutral, None);
            }
            if let Some(kbps) = state.recv_kbps {
                widgets::badge(
                    ui,
                    &format!("收码率 {}", format_kbps(kbps)),
                    widgets::Tone::Neutral,
                    None,
                );
            }
        });
        ui.add_space(6.0);
        widgets::right_row(ui, |ui| {
            if widgets::primary_button(ui, "完成").clicked() {
                close = true;
            }
            if widgets::secondary_button(ui, "测延迟")
                .on_hover_text("立刻探测一次往返延迟")
                .clicked()
            {
                session.ping();
            }
        });
        close
    });
    // `should_close()` 处理 Esc 与「点背景关闭」；它会在 Esc 按下时**消费**该键，故
    // `handle_shortcuts` 在弹层打开时不再看 Esc（否则按一次会连退出全屏）。
    if resp.inner || resp.should_close() {
        v.settings_open = false;
        v.last_pointer_move = Instant::now();
    }
}

/// 锁屏二次确认弹层：工具条锁屏按钮只置 `confirm_lock`，由这里向用户确认后才真正下发。
///
/// 用 `egui::Modal` 与设置弹层同款：模态期间 `capture_input` 直接返回（点击/按键不注入远端），
/// `should_close()` 消费 Esc（`handle_shortcuts` 在 `confirm_lock` 时不退出全屏），
/// `update_toolbar_visibility` 把弹层打开视为 `modal_open` 让工具条保持可见。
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

/// 首次控制器会话的操作提示浮层（不抢焦点、不挡画面操作，点「知道了」后持久关闭）。
///
/// 放在底部居中；它是**可交互** `Area`（里面有按钮），`capture_input` 用
/// `layer_id_at(pos) == 面板层` 判定指针是否在画面上——点在提示上的按钮不会注入远端。
fn session_hint(ctx: &egui::Context, v: &mut RemoteView) {
    if v.session_hint_dismissed || v.settings_open || v.confirm_lock {
        return;
    }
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
                        ui.label(
                            RichText::new(
                                "点击画面可操作远端；顶部延迟胶囊可展开工具条；右上角设置可调画质 / \
                                 显示器 / 缩放；F11 全屏、Esc 退出全屏；结束会话请用工具条上的红色按钮。",
                            )
                            .size(11.5)
                            .color(p.text_weak),
                        );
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

/// 延迟分档 → 徽标色调（阈值与 [`latency_color`] 一致：<60 绿、<150 黄、其余红）。
fn latency_tone(ms: u32) -> widgets::Tone {
    if ms < 60 {
        widgets::Tone::Ok
    } else if ms < 150 {
        widgets::Tone::Warn
    } else {
        widgets::Tone::Err
    }
}

/// 设置分组卡：浅抬升面 + 细描边 + 左侧强调色小竖条标题。
///
/// 四张卡把「画面 / 交互 / 声音 / 界面」分开，比裸小字标题更容易一眼找到目标项。
fn settings_group(ui: &mut Ui, title: &str, add: impl FnOnce(&mut Ui)) {
    let p = theme::palette(ui.style());
    egui::Frame::new()
        .fill(p.surface_raised)
        .stroke(egui::Stroke::new(1.0_f32, p.stroke))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                let (bar, _) = ui.allocate_exact_size(egui::vec2(3.0, 12.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(bar, egui::CornerRadius::same(2), p.accent);
                ui.add_space(2.0);
                ui.label(
                    RichText::new(title)
                        .font(icons::heading_font(13.5))
                        .color(p.text),
                );
            });
            ui.add_space(2.0);
            add(ui);
        });
    ui.add_space(8.0);
}

/// 设置弹层的四个小节（画面 / 交互 / 声音 / 界面）。
///
/// 从 [`settings_modal`] 拆出来只为控制函数长度；内容与「逐项改一次」的语义完全对应
/// （各控件在改动时才下发，不做每帧轮询）。四个小节顺序展开，再拆只会把共享的 `v`/`session`
/// 反复传一遍，故整体豁免行长上限。
#[expect(
    clippy::too_many_lines,
    reason = "四个设置小节顺序展开；再拆分只会把共享的 v/session 反复传递"
)]
fn settings_sections(ui: &mut Ui, v: &mut RemoteView, session: &SessionHandle) {
    settings_group(ui, "画面", |ui| {
        widgets::labeled_row(ui, "画质", |ui| {
            let picked = widgets::segmented(
                ui,
                v.quality,
                &[
                    (QualityPreset::Smooth, "流畅"),
                    (QualityPreset::Balanced, "均衡"),
                    (QualityPreset::Hd, "高清"),
                    (QualityPreset::Native, "原生"),
                ],
            );
            if let Some(preset) = picked {
                v.set_quality(preset, session);
            }
        });
        widgets::labeled_row(ui, "帧率上限", |ui| {
            // 帧率是**上限**：QoS 闭环仍可在拥塞时降到 15。
            let picked = widgets::segmented(ui, v.frame_rate(), &[(30u8, "30"), (60u8, "60")]);
            if let Some(fps) = picked {
                v.set_frame_rate(fps, session);
            }
        });
        // 控制端编码请求：只改**持久化镜像**，由父窗口的 `sync_display_prefs` 回写 gui.toml
        // 并下发引擎。引擎在**会话开始时**读取这两个请求，所以这里改了只对下一次连接生效
        // （不重建当前编码器、不插 IDR）。被控端是否接受由对端自己的「被控端策略」决定。
        widgets::switch_row(
            ui,
            "优先 H.265/HEVC",
            Some("双方硬件都支持时省 25–50% 码率；缺能力自动回退 H.264 → VP9。下次连接生效"),
            &mut v.prefer_h265,
        );
        widgets::switch_row(
            ui,
            "文字优先（4:4:4）",
            Some(
                "请求对端用 4:4:4 编码（色度不子采样、文字彩边最少）；需对端允许且双方支持 \
                 HEVC 4:4:4 硬件或 VP9，否则回退 H.265/H.264。下次连接生效",
            ),
            &mut v.prefer_444,
        );
        widgets::labeled_row(ui, "显示器", |ui| {
            display_selector(ui, v, session);
        });
        widgets::labeled_row(ui, "缩放", |ui| {
            // 固定档忽略可用区域、溢出交给滚动区（见 `ViewScale`）。比例是**远端像素 :
            // 物理像素**：「100%」在任何 DPI 下都不会被放大（其余档位同理）。
            egui::ComboBox::from_id_salt("session_scale")
                .width(168.0)
                .selected_text(v.scale.label())
                .show_ui(ui, |ui| {
                    for scale in ViewScale::ALL {
                        ui.selectable_value(&mut v.scale, scale, scale.label());
                    }
                });
            let hint = match v.scale {
                ViewScale::Fit => "等比铺满窗口（可放大可缩小）",
                ViewScale::FitNoUpscale => "只缩不放：窗口更大时按 1:1 居中留白",
                _ => "按物理像素，100% = 不缩放；超出窗口时中键拖拽平移",
            };
            ui.label(RichText::new(hint).weak().small());
        });
        // 放大增强：只影响本机 GPU 上屏（FSR1 或 双线性+CAS），1:1 与缩小时着色器自动不生效。
        // 改的是**持久化镜像**，由父窗口的 `sync_display_prefs` 回写 gui.toml。
        widgets::switch_row(
            ui,
            "放大时增强",
            Some("远端画面被放大时做 FSR1 / CAS 增强；1:1 与缩小时自动不生效"),
            &mut v.sharpen,
        );
        widgets::labeled_row(ui, "放大算法", |ui| {
            egui::ComboBox::from_id_salt("session_upscale_mode")
                .width(168.0)
                .selected_text(v.upscale_mode.label())
                .show_ui(ui, |ui| {
                    for mode in crate::prefs::UpscaleMode::ALL {
                        ui.selectable_value(&mut v.upscale_mode, mode, mode.label());
                    }
                });
        });
        widgets::labeled_row(ui, "锐化强度", |ui| {
            // 关闭时滑杆置灰但保留数值：用户下次打开开关不用重调。
            ui.add_enabled(
                v.sharpen,
                egui::Slider::new(&mut v.sharpen_strength, 0..=100).suffix("%"),
            )
            .on_hover_text("默认 42%；过高会让文字出现描边感");
        });
        widgets::labeled_row(ui, "窗口尺寸", |ui| {
            let mut picked = v.window_size;
            egui::ComboBox::from_id_salt("session_window_size")
                .width(168.0)
                .selected_text(picked.label())
                .show_ui(ui, |ui| {
                    for size in WindowSize::ALL {
                        ui.selectable_value(&mut picked, size, size.label());
                    }
                });
            if picked != v.window_size {
                // 改档即重算内尺寸并锁死（`size_initialized`），下一帧 `patch` 会下发。
                v.window_size = picked;
                let monitor = ui.ctx().input(|i| i.viewport().monitor_size);
                v.inner_size = v.desired_inner(monitor, ui.ctx().pixels_per_point());
                v.size_initialized = true;
            }
        });
    });

    settings_group(ui, "交互", |ui| {
        // 关同步就丢弃去重基线：下次开启会以当时的剪贴板重新开始，而不是补发
        // 关闭期间积压的变化。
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
    });

    audio_section(ui, v, session);

    settings_group(ui, "界面", |ui| {
        // 收起 = 画面之上只留一枚延迟胶囊。它是**持久化**的显式选择（工具条上的「收起」也改它），
        // 这里是同一状态的第二个入口：收起后工具条虽然不见了，设置里仍看得到、也改得回来。
        // 走一对方法而不是裸改字段：展开时还要置可见并重置自动隐藏计时，否则开启自动隐藏的
        // 用户一取消勾选，工具条会停在「隐藏」状态，非得再挪一下鼠标才出来。
        if widgets::switch_row(
            ui,
            "收起工具条",
            Some("只显示延迟胶囊；点它可展开"),
            &mut v.toolbar_collapsed,
        ) {
            if v.toolbar_collapsed {
                v.collapse_toolbar();
            } else {
                v.expand_toolbar();
            }
        }
        // 自动隐藏只作用于展开态（收起态本来就不参与），因此在收起期间禁用，免得用户以为
        // 两个开关在打架。
        // 自动隐藏开关：这是**唯一**能让用户关掉「工具条偶尔消失」的入口。改动写进
        // 运行时镜像，由父窗口的 `sync_display_prefs` 回写 gui.toml。
        // `switch_row` 不感知 `Ui` 的 enabled 状态，故收起时用副标题说明「为什么不生效」。
        let hint = if v.toolbar_collapsed {
            "收起工具条时不生效"
        } else {
            "静止后淡出；移到窗口上缘召回"
        };
        ui.add_enabled_ui(!v.toolbar_collapsed, |ui| {
            widgets::switch_row(ui, "工具条自动隐藏", Some(hint), &mut v.toolbar_autohide);
        });
        widgets::switch_row(ui, "显示统计角标", None, &mut v.stats_overlay);
        // 详细档：三组指标（链路 / 被控端 / 画面）。这里只改**持久化镜像**，由父窗口的
        // `sync_display_prefs` 回写 gui.toml；角标关闭时也可先勾选，打开角标即按详细档渲染。
        widgets::switch_row(ui, "统计角标显示详细指标", None, &mut v.stats_detail);
    });
}

/// 「声音」小节：本地播放音量。
///
/// 工具条上只留扬声器开关（每多一个常驻控件，窄窗口就多一次折行）；音量是「想起来才调
/// 一次」的东西，放这里。它是本地增益、不上线，对端仍在发流。
fn audio_section(ui: &mut Ui, v: &mut RemoteView, session: &SessionHandle) {
    settings_group(ui, "声音", |ui| {
        widgets::labeled_row(ui, "播放音量", |ui| {
            let mut volume = v.audio_volume;
            if ui
                .add(egui::Slider::new(&mut volume, 0..=100).suffix("%"))
                .on_hover_text("本机播放音量，不改变对端采集；静音请用工具条扬声器")
                .changed()
            {
                v.audio_volume = volume;
                session.set_audio_volume(u32::from(volume));
            }
        });
    });
}

/// 显示器选择：多显示器时下拉切换，单显示器时把当前显示器同步给引擎。
fn display_selector(ui: &mut Ui, v: &mut RemoteView, session: &SessionHandle) {
    let displays = v.displays();
    if displays.len() > 1 {
        let current = v
            .selected_display()
            .or_else(|| displays.first().map(|d| d.id));
        let mut picked = current;
        egui::ComboBox::from_id_salt("session_display")
            .width(168.0)
            .selected_text(
                current
                    .and_then(|id| displays.iter().find(|d| d.id == id))
                    .map_or("—", |d| d.name.as_str()),
            )
            .show_ui(ui, |ui| {
                for display in &displays {
                    ui.selectable_value(&mut picked, Some(display.id), display.name.as_str());
                }
            });
        if let Some(id) = picked.filter(|id| Some(*id) != current) {
            v.set_selected_display(id, session);
        }
    } else if let Some(display) = displays.first() {
        // 只有一台：没有可选的内容，但仍要把编号同步给引擎（否则输入坐标映射不到显示器）。
        ui.label(display.name.as_str());
        v.set_selected_display(display.id, session);
    } else {
        ui.label(RichText::new("—").weak());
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
    ui.allocate_ui_with_layout(
        size,
        egui::Layout::centered_and_justified(egui::Direction::TopDown),
        |ui| {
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
        },
    );
}

/// 「仅文件传输」会话的画面区：该模式不传画面，引导用户使用右侧文件面板。
fn file_transfer_scene(ui: &mut Ui, v: &mut RemoteView) {
    let p = theme::palette(ui.style());
    let size = ui.available_size();
    ui.allocate_ui_with_layout(
        size,
        egui::Layout::centered_and_justified(egui::Direction::TopDown),
        |ui| {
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
        },
    );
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

#[cfg(test)]
mod tests {
    //! 纯逻辑单测：工具条可见性状态机与数据面路径标签。真实的 egui 布局（浮层锚点、弹层模态层）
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

    /// 造一份决策输入（默认指针未移动、未按下、无设置弹层）。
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
        // 设置弹层打开时工具条恒可见（它是弹层的召回入口与档位读数），并重置空闲计时——
        // 关掉弹层后工具条还该完整停留一个 `TOOLBAR_IDLE` 窗口，而不是立刻消失。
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
