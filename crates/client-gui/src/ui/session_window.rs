//! 独立的远程会话窗口（egui deferred viewport）· v5 浮光玻璃顶栏。
//!
//! # 为什么是独立窗口
//!
//! 把画面塞进主窗口的「远程」页，等于给画面判了死刑：可用区域被页头、横幅、工具条层层压缩，
//! 无法放大、无法全屏，切页还会丢上下文。deferred viewport 是 egui 给原生多窗口的正规通道。
//!
//! # 一扇窗口，多会话切换（v4.2）
//!
//! 多开（同时控制多台机器）时**只开一扇**远程会话窗口：固定 viewport ID
//! [`window_viewport_id`]，窗口里显示哪条会话由 [`SessionViews::displayed_window`] 决定
//! （焦点控制器会话优先，否则按会话顺序第一枚未隐藏的）。标签条 / Ctrl+Tab / 主窗口会话条
//! 切的是「这扇窗里显示哪条会话」——原生窗口的尺寸、位置、全屏状态都延续，不会每多一条
//! 会话就多弹一扇窗。关闭 / 隐藏窗口会把所有控制器视图一起收起（`window_open = false`），
//! 之后从主窗口会话条召回任意一条，再开仍是这一扇。
//!
//! # 窗口 chrome（v5：悬浮玻璃胶囊，取代 v4 的贴边 Edge 标签栏）
//!
//! 会话窗口与主窗口同款**无边框**（Windows `decorations(false)`；macOS fullsize content view +
//! 原生红绿灯，左侧让位 78）。顶部 **54px 顶栏**（`TopBottomPanel::top`，**布局占位**，不遮画面）
//! 是一块透明玻璃架：`backdrop::real_alpha() == true`（macOS 的 NSVisualEffectView、Windows
//! 的 wgpu DX12 + DirectComposition visual → DWM Acrylic，见 `crate::backdrop`）时顶条不画
//! 底色、透出系统模糊；为 `false`（Glow / 非 DX12 后端）时由 `theme::paint_glass_backdrop`
//! 自绘极光玻璃底（与方案 A 效果图一致）：
//! - **左胶囊**（r14 玻璃、38 高、距左 16；macOS 距左 78 让开红绿灯）：每个连上的远程桌面
//!   一个标签（单会话也显示一枚）；激活标签 = 胶囊内浅色 chip（`glass_chip`）+ 顶缘高光，
//!   未激活 hover 淡底；被控标签禁用；✕ 只断开该会话；放不下先压名称宽（每枚名称下限 36），
//!   仍放不下才在胶囊内横向滚动（无浮条，激活标签自动滚进可视区）。点未激活标签
//!   = 把窗口切到那条会话（同时切引擎焦点）。
//! - **右胶囊**（同款 r14 玻璃、距右 16）：6 个 30×30 菜单图标（显示屏 / 画质 / 窗口 / 声音 /
//!   交互 / 工具，激活 = 靛→紫渐变实底 + 光晕 + 白图标；tooltip 恒带当前值摘要）→ 细竖线 →
//!   全屏开关 →（Windows）细竖线 + caption 3 键（最小化 / 最大化·还原 / 关闭，28×30 r10）。
//!   菜单按钮像浏览器工具栏一样排在 caption 左边；macOS 不画 caption（原生红绿灯在左）。
//! - 点菜单向下展开 **382 宽玻璃面板**（r24、`glass_panel`、`shadow_3`、160ms 自 -8px 滑入），
//!   右缘贴近触发它的菜单按钮；面板互斥、点外 / Esc 关闭；面板开着时键鼠不注入远端。
//! - **全屏**（F11 / 顶栏全屏按钮 / 窗口面板）：chrome 全部隐藏，画面铺满；顶部正中常驻一条
//!   **36×4 细拉手**，鼠标移到顶部热区 / 停在拉手上时向下滑出一枚小胶囊（`18 ms │ ⤢ 退出全屏`），
//!   移开自动收起；点击拉手或胶囊直接退出全屏（Esc / F11 也可）。每次进入全屏顶部弹出 2.6s
//!   提示条「已进入全屏 · 点击顶部小条或按 Esc 退出」。
//!
//! # 布局 chrome vs 浮层
//!
//! 顶栏是布局 chrome（先于 `CentralPanel` 占位）：`scene` 只在剩余区域绘制/缩放/捕获输入，
//! 画面不再被任何常驻条遮挡。下拉面板、重连条、统计角标、首次提示、锁屏确认、全屏 HUD 仍是
//! `egui::Area` 浮层（不参与布局）。右侧文件侧栏是真面板（用户主动展开、画面随之变窄），
//! 必须在 `CentralPanel` **之前**、顶栏**之后**展示。
//!
//! # 多会话状态隔离（v4.1）
//!
//! egui 0.31 的 `Memory::data`（滚动偏移、动画进度、下拉开关）、`PanelState` 与 `Id` 键
//! 临时槽是整个 `Context` 共享的（只有 `Memory::areas` / 交互状态按 viewport 分开）。多条
//! 会话共用一扇窗口、按标签切换时，凡是窗口级容器（顶栏 / 侧栏面板 / 各个 `Area` / 动画 Id /
//! 滚动区）都经 [`sid`] 拼上 `session_id`——切换会话时各条会话的滚动位置 / 下拉 / 面板状态
//! 各归各，不会串到上一条会话留着的状态上。`Ui` 后代 Id 由父 `Ui` id 派生，隔离了容器即自动隔离。
//!
//! [`RemoteView::reconcile`]: crate::remote::RemoteView::reconcile

use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use egui::{Color32, CornerRadius, FontId, Rect, RichText, Sense, Stroke, Ui};
use rust_tunnel_common::protocol::{RemoteMode, RemotePeerInfo};
use rust_tunnel_remote::session::HostStats;
use rust_tunnel_remote::stats::{KeyframeReason, TransportStats};
use rust_tunnel_remote::{
    ActiveSessionInfo, CodecId, QualityPreset, RemoteUiState, SessionRole, SessionState,
    SessionSummary, TransportPath,
};

use super::{
    icons::{self, Icon},
    motion, theme, widgets,
};
use crate::remote::frontend::{SessionBackend, UiStateSource};
use crate::remote::nv12_renderer::Nv12Callback;
use crate::remote::sessions::SessionViews;
use crate::remote::zero_copy_renderer::ZeroCopyCallback;
use crate::remote::{
    display_size, download_dir, ControlPanelKind, FramePaint, RemoteView, ViewScale, WindowSize,
    MIN_INNER,
};
use crate::ui::remote::state_label;

/// 唯一的远程会话窗口 viewport ID（父窗口注册窗口、会话窗口给自己发命令、帧通道唤醒都用它）。
///
/// 多开时引擎里可以同时有多条控制器会话，但界面只有**一扇**远程会话窗口：所有会话共用这个
/// 固定 ID，窗口内标签条 / 快捷键 / 主窗口会话条切换的是「窗口里显示哪条会话」
/// （见 [`SessionViews::displayed_window`]），而不是再弹一扇原生窗口。
#[must_use]
pub fn window_viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("remote-session-window")
}

/// 会话窗口内 egui 状态 Id 的命名空间（多开防串台）。
///
/// egui 0.31 的 `Memory::data`（滚动偏移、动画进度、下拉开关、输入框状态）、`PanelState`
/// 与 `Id` 键的临时槽都是**整个 `Context` 共享**的（只有 `Memory::areas` / 交互状态按
/// viewport 分开）。多条会话各开一扇窗口时，若都写死同名 Id（`"session_top_bar"`、
/// `"session_control_panel"` ……），一扇窗滚动 / 展开下拉 / 播动画会同时改到另一扇窗，
/// 表现为标签错位、面板飘到别的窗口或互相遮挡。凡窗口级容器与 `ctx` 键状态一律经本函数
/// 拼上 `session_id`；`Ui` 后代 Id 由父 `Ui` id 派生，自动跟着隔离。
#[must_use]
fn sid(session_id: &str, tag: &'static str) -> egui::Id {
    egui::Id::new((session_id, tag))
}

/// 会话窗口顶部浮光玻璃顶栏高度（54 = 上 8 + 胶囊 38 + 下 8；下方紧接画面）。
const TOP_BAR_HEIGHT: f32 = 54.0;

/// 玻璃胶囊高度（38 = 上下各 4 内边距 + 30 控件高）。
const CAPSULE_H: f32 = 38.0;

/// 胶囊距顶栏上缘（(54 − 38) / 2 = 8）。
const CAPSULE_TOP: f32 = 8.0;

/// 胶囊圆角（r14，与主窗口卡片同族；38 高胶囊两侧各留 5 直边）。
const CAPSULE_R: u8 = 14;

/// 胶囊内边距（左右；上下正好 4 + 30 + 4 = 38）。
const CAPSULE_PAD: f32 = 4.0;

/// 胶囊距窗口左右缘的边距。
const CAPSULE_MARGIN: f32 = 16.0;

/// 左胶囊与右胶囊之间的最小间距。
const CAPSULE_GAP: f32 = 10.0;

/// 标签高度（30，正好填满胶囊内高）。
const TAB_HEIGHT: f32 = 30.0;

/// 单个标签自然最大宽度（超出截断名称；放不下先压名称列，见 [`fit_tab_widths`]）。
const TAB_MAX_W: f32 = 200.0;

/// 顶栏菜单按钮（30×30）与全屏开关的边长。
const MENU_BTN: f32 = 30.0;

/// 胶囊内竖向分隔线：1px 线 + 左右各 5 内缩。
#[cfg(not(target_os = "macos"))]
const BAR_DIVIDER_H: f32 = 16.0;
const BAR_DIVIDER_MARGIN: f32 = 5.0;

/// Windows caption 三键宽（28×30 r10）；三键总宽 84。
const CAPTION_BTN_W: f32 = 28.0;

/// 下拉面板与顶栏底边的间距（0：面板顶 = 胶囊底 46 + 8 = 54 = 顶栏底）。
const PANEL_GAP: f32 = 0.0;

/// 下拉面板顶（浮层锚点 y；不参与布局）。
const PANEL_TOP: f32 = TOP_BAR_HEIGHT + PANEL_GAP;

/// 下拉面板固定宽（v5：382；内容宽 346 → 两张票券各 168 + gap 10）。
const PANEL_WIDTH: f32 = 382.0;

/// 面板贴右缘的默认内缩（无点击锚点：演示态 / 程序化打开）。
const PANEL_DEFAULT_RIGHT_INSET: f32 = 12.0;

/// 面板右缘允许靠近窗口右缘的最小距离（更窄的窗口下夹住，别贴边）。
const PANEL_EDGE_MARGIN: f32 = 12.0;

/// 面板内容滚动上限（内容 > 420 高时滚动）。
const PANEL_MAX_BODY_HEIGHT: f32 = 420.0;
/// `theme::panel_frame` 的上下内边距合计（`Margin::symmetric(18, 18)`）。
const PANEL_VMARGIN: f32 = 36.0;

/// 面板入场时长（160ms 自 -8px 上移 + fade）。
const PANEL_ENTER: Duration = Duration::from_millis(160);

/// 面板入场的位移（像素）。
const PANEL_SLIDE_PX: f32 = 8.0;

/// 重连条距窗口上缘：顶栏 54 + 12 = 66（浮层）。
const RECONNECT_TOP: f32 = TOP_BAR_HEIGHT + 12.0;

/// 「测延迟」点击后按钮文字保持「已发送」的时长。
const PING_FEEDBACK: Duration = Duration::from_millis(1200);

/// 首次操作提示的自动消失时长（6s）。
const HINT_LIFETIME: Duration = Duration::from_secs(6);

/// 全屏 HUD 收成拉手时的尺寸（屏幕上缘正中的细短横线：36×4，距顶 3）。
const HUD_HANDLE_W: f32 = 36.0;

/// 拉手高度。
const HUD_HANDLE_H: f32 = 4.0;

/// 拉手距屏幕上缘。
const HUD_HANDLE_TOP: f32 = 3.0;

/// 悬停后落下的小胶囊高度（26，r13）与距屏幕上缘（2）。
const HUD_PILL_H: f32 = 26.0;
const HUD_PILL_TOP: f32 = 2.0;

/// 胶囊圆角（= 高/2）。
const HUD_PILL_RADIUS: u8 = 13;

/// 触发展开的顶部热区：屏幕上缘 8px、以中线为轴左右各 180px；或指针停在胶囊矩形内。
const HUD_HOT_TOP: f32 = 8.0;
const HUD_HOT_HALF_W: f32 = 180.0;

/// 拉手态的可点 / 可悬停区域（视觉 36×4，命中放宽到 56×14 方便点中）。
const HUD_HIT_W_COLLAPSED: f32 = 56.0;
const HUD_HIT_H_COLLAPSED: f32 = 14.0;

/// 展开态的命中高度（含顶部 2px 缝 + 26 高胶囊 + 2px 余量）。
const HUD_HIT_H_EXPANDED: f32 = 30.0;

/// 全屏首次提示条的展示时长与末尾淡出时长。
const FULLSCREEN_TOAST_LIFETIME: Duration = Duration::from_millis(2600);
const FULLSCREEN_TOAST_FADE: Duration = Duration::from_millis(400);

/// 取会话窗口的锁（中毒时取回内部值：一个视图锁中毒不该拖垮整个 UI）。
fn lock(view: &Arc<Mutex<RemoteView>>) -> MutexGuard<'_, RemoteView> {
    view.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 窗口图标（与主窗口同源）；只解码一次。
fn window_icon() -> Option<Arc<egui::IconData>> {
    static ICON: OnceLock<Option<Arc<egui::IconData>>> = OnceLock::new();
    ICON.get_or_init(crate::load_window_icon).clone()
}

/// 1.2s 呼吸 / 旋转的相位（0..1，f32；`t` 为 egui 输入时间秒）。
///
/// 只有调用方知道「当前是否该呼吸」；本函数**不**申请重绘——由 [`pulse_alpha`] 在真的呼吸时
/// 才 `request_repaint_after(16ms)`（静止画面不产生无谓重绘）。
#[expect(
    clippy::cast_possible_truncation,
    reason = "f64 秒取模 1.2 后转 f32，精度远高于一帧（16ms）"
)]
fn pulse_phase(ctx: &egui::Context, period: f32) -> f32 {
    let t = ctx.input(|i| i.time);
    (t % f64::from(period)) as f32 / period
}

/// 呼吸透明度 0.45–1.0（1.2s 周期，02 §6.10：α 1→0.45→1）；仅 `breathing` 时排 16ms 重绘。
fn pulse_alpha(ctx: &egui::Context, breathing: bool) -> f32 {
    if !breathing {
        return 1.0;
    }
    ctx.request_repaint_after(Duration::from_millis(16));
    let phase = pulse_phase(ctx, 1.2);
    let s = (phase * std::f32::consts::TAU).sin() * 0.5 + 0.5;
    0.45 + 0.55 * s
}

/// 只改透明度、保留色相（`Color32` 是预乘存储，不能拿透明色做插值——那会把色相一起拖黑）。
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "alpha 被夹在 0..=1，乘 255 后落在 u8 区间"
)]
fn with_fade(color: Color32, alpha: f32) -> Color32 {
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), a)
}

/// 会话状态点颜色：活跃按延迟上色（与主窗口会话 chip 同源），协商 / 建立中用 warn，
/// 已结束用 disabled；连接阶段叠加 1.2s 呼吸。
fn state_dot_color(
    ctx: &egui::Context,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
    p: &theme::Palette,
) -> Color32 {
    let base = match active.state {
        SessionState::Active => state.latency_ms.map_or(p.ok, latency_color),
        SessionState::Negotiating | SessionState::Connecting => p.warn,
        SessionState::Ended => p.disabled,
    };
    let breathing = matches!(
        active.state,
        SessionState::Negotiating | SessionState::Connecting
    );
    let alpha = pulse_alpha(ctx, breathing);
    if alpha >= 0.999 {
        base
    } else {
        with_fade(base, alpha)
    }
}

/// 渲染 / 维护唯一的远程会话窗口。每帧由 `GuiApp::update` 调用一次。
///
/// 多开共用**这一扇**原生窗口（固定 viewport ID [`window_viewport_id`]），窗口里显示哪条会话由
/// [`SessionViews::displayed_window`] 决定：焦点控制器会话优先（其视图未隐藏），否则按会话
/// 顺序第一枚未隐藏的控制器会话。切换会话只换内容、不换窗口——原生窗口的尺寸 / 位置 / 全屏
/// 都延续。没有可显示的会话（无控制器会话，或窗口被隐藏：所有控制器视图 `window_open = false`）
/// 时不注册 viewport——父窗口不再注册的 viewport 会被 egui 摘掉、eframe 随之销毁原生窗口。
pub fn show(ctx: &egui::Context, sessions: &Arc<SessionViews>, source: &Arc<dyn UiStateSource>) {
    // 给当前进程里已存在的会话窗口补套系统模糊背景（新窗口下一帧的 `window_ui`
    // 也会再同步一次；这里覆盖「新窗口创建后父窗口先醒」的帧）。
    crate::backdrop::sync(ctx.style().visuals.dark_mode);
    let state = source.snapshot();
    let Some((summary, view, _handle)) = sessions.displayed_window(&state) else {
        // 没有可显示的会话（全部隐藏 / 没有控制器会话）：不注册窗口，清掉初始尺寸缓存。
        sessions.reset_window_size();
        return;
    };
    let title = session_window_title(summary.mode, &summary.peer_name, summary.state);
    // 初始尺寸只在窗口从无到有时算一次并缓存（切会话不跟着换视图重算，见 `window_inner_size`）。
    let inner = sessions.window_inner_size(ctx, &view);

    // 会话窗口同样无边框：Windows `decorations(false)`（顶部 68px 浮光玻璃顶栏提供标签/
    // 拖拽/caption）；macOS 用全尺寸内容视图 + 原生红绿灯（标题隐藏、按钮保留，左侧让位 78）。
    // 透明交换链由 `backdrop::real_alpha()` 决定：macOS（Metal）与 Windows（wgpu DX12 +
    // DirectComposition visual，见 `vendor/egui-wgpu` / `vendor/wgpu-hal` 的补丁）为真，
    // 顶栏透出系统模糊；Glow / 非 DX12 后端为假，顶栏改画极光玻璃底。
    let mut builder = egui::ViewportBuilder::default()
        .with_title(title)
        .with_resizable(true)
        .with_inner_size(inner)
        .with_min_inner_size(MIN_INNER);
    #[cfg(target_os = "windows")]
    {
        builder = builder
            .with_decorations(false)
            .with_transparent(crate::backdrop::real_alpha());
    }
    #[cfg(target_os = "macos")]
    {
        builder = builder
            .with_fullsize_content_view(true)
            // 透明标题栏（NSWindow.titlebarAppearsTransparent）：不透明标题栏时 AppKit 的
            // NSTitlebarContainerView 会盖在内容视图上方（顶 32pt），吞掉顶栏胶囊/菜单按钮的
            // 全部点击（只露出按钮底部几像素）；透明后非红绿灯区域的命中会穿透到内容视图。
            .with_titlebar_shown(false)
            .with_title_shown(false)
            .with_titlebar_buttons_shown(true)
            .with_transparent(crate::backdrop::real_alpha());
    }
    if let Some(icon) = window_icon() {
        builder = builder.with_icon(icon);
    }

    let sessions_cb = Arc::clone(sessions);
    let source_cb = Arc::clone(source);
    ctx.show_viewport_deferred(window_viewport_id(), builder, move |ctx, class| {
        window_ui(ctx, class, &sessions_cb, &source_cb);
    });
}

/// 关闭 / 隐藏唯一的会话窗口（顶栏 caption ✕ 与面板「隐藏此窗口」共用）：**不结束任何会话**。
///
/// 三步缺一不可：
/// 1. 当场补发输入抬起（当前显示的会话 + 其余控制器视图的 `window_ui` 可能停在按住的键上）——
///    回调随后不再运行，没人替它们收尾；
/// 2. 把所有控制器视图的 `window_open` 置 false（同时关掉帧通道的唤醒闸门，且不会因为焦点
///    切到另一条会话又「换条会话冒出来」）并立刻 `Visible(false)` 隐藏原生窗口——不能只靠
///    「父窗口停止注册 viewport」：主窗口空闲时 600 ms 才重绘一帧、隐藏到托盘时干脆没有帧，
///    关窗就会驻留成「点了 X 没反应」的僵尸窗口；
/// 3. 叫醒根窗口跑一帧，让它停止注册这个 viewport、egui 摘掉它、eframe 完成窗口销毁与
///    swapchain 回收。
fn hide_window(
    ctx: &egui::Context,
    v: &mut RemoteView,
    session: &dyn SessionBackend,
    sessions: &Arc<SessionViews>,
) {
    v.release_input(session);
    // 面板 / 菜单锚点属于这个窗口的 UI 状态：下次从主窗口召回时不该带着旧面板一起回来。
    v.panel = None;
    v.panel_anim = None;
    v.panel_right_inset = None;
    v.panel_rect = None;
    v.set_window_open(false);
    // 其余会话的视图一起收起（当前视图的锁在调用方手里，不能在这里再锁它，
    // 见 `SessionViews::hide_other_windows`）。
    sessions.hide_other_windows(&session.snapshot(), session.id());
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    ctx.request_repaint_of(egui::ViewportId::ROOT);
}

/// 唯一会话窗口每个 pass 的入口：按 [`SessionViews::displayed_window`] 选出当前要显示的会话，
/// 再用那条会话自己的视图（[`RemoteView`]：纹理 / 输入门控 / 面板 / 缩放档位）渲染。
///
/// 标签条、Ctrl+Tab / Ctrl+1…9 与主窗口会话条切的都是「窗口里显示哪条会话」：`activate` 改焦点
/// 并把目标的 `window_open` 置 true，下一帧这里自然选中它——同一个 viewport / 同一扇原生窗口。
#[expect(
    clippy::too_many_lines,
    reason = "窗口每个 pass 的编排按时间线铺开（选显示会话 / 切会话收尾 / 焦点同步 / 关窗隐藏 / 全屏与快捷键 / 渲染 / 弹层与提示 / 输入抬起）；拆开只会把十几项共享状态反复传"
)]
fn window_ui(
    ctx: &egui::Context,
    class: egui::ViewportClass,
    sessions: &Arc<SessionViews>,
    source: &Arc<dyn UiStateSource>,
) {
    let Some((_, view, session)) = sessions.displayed_window(&source.snapshot()) else {
        return; // 没有可显示的会话（窗口下一帧会被父窗口摘掉）
    };
    // 换会话了（标签 / 快捷键 / 主窗口会话条）：给换下来的会话补发输入抬起——它本帧不再
    // 渲染，否则离开那一刻按住的键会在远端一直按着（`release_all` 幂等）。
    let switched = if let Some(previous_id) = sessions.note_displayed(session.id()) {
        if let Some((prev_view, prev_handle)) = sessions.slot(&previous_id) {
            let mut previous = lock(&prev_view);
            previous.release_input(&prev_handle);
            previous.capture_this_frame = false;
            previous.exclusive_keyboard = false;
            // 下拉面板属于「当时那扇窗口的这一次操作」：切到别的会话后别在回来时又原样弹开
            //（旧面板还盖在画面上会挡住新画面，点外面才消失）。
            previous.panel = None;
            previous.panel_anim = None;
            previous.panel_right_inset = None;
            previous.panel_rect = None;
        }
        true
    } else {
        false
    };
    let state = session.snapshot();
    // 本会话的 `active` 信息：真机由引擎按会话槽位投影；演示 / 合成快照没有槽位可投影时
    // （`snapshot_for` 回退到全局快照）用会话摘要拼一份，保证多开演示也能切标签看到内容。
    let session_summary = state.sessions.iter().find(|summary| {
        summary.session_id == session.id() && summary.role == SessionRole::Controller
    });
    let derived_active;
    let active = if let Some(active) = state.active.as_ref().filter(|active| {
        active.role == SessionRole::Controller && active.session_id == session.id()
    }) {
        active
    } else {
        let Some(summary) = session_summary else {
            return; // 本会话已结束（父窗口同帧会改显示其它会话 / 停止注册）；这里只是兜底
        };
        derived_active = ActiveSessionInfo {
            session_id: summary.session_id.clone(),
            role: summary.role,
            peer_name: summary.peer_name.clone(),
            peer_platform: summary.peer_platform.clone(),
            mode: summary.mode,
            state: summary.state,
            started_at_ms: summary.started_at_ms,
        };
        &derived_active
    };
    // 会话窗口的系统模糊背景（DWM Acrylic / NSVisualEffectView）：新窗口在这里第一帧就会被
    // 套上；已套过且主题没变时只做一次本线程窗口枚举，开销可忽略。
    crate::backdrop::sync(ctx.style().visuals.dark_mode);
    let mut v = lock(&view);
    // 统计胶囊的延迟迷你折线：每 300ms 采一个 `latency_ms` 样本（内部节流）。
    v.sample_latency(state.latency_ms, Instant::now());

    // 窗口从失焦变为获得焦点（用户点进本窗口 / Alt+Tab 切过来）时把引擎焦点切到当前显示的
    // 会话：主窗口活动会话条的高亮与「当前」随之更新。只认「失焦 → 聚焦」跳变（`window_focused`）：
    // 若每帧按 `vp.focused` 强行对齐，刚用快捷键切走的那一帧窗口可能还没收到 OS 失焦事件，
    // 会把引擎焦点又抢回来。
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
    if window_focused && !v.window_focused {
        // 窗口被激活（点进来 / 从菜单召回 / Alt+Tab）：把当前会话的标签滚进可视区。
        v.tab_scroll_to_own = true;
    }
    v.window_focused = window_focused;

    // 点窗口关闭按钮 / Alt+F4 = 只隐藏窗口、**不结束会话**（与「隐藏此窗口」、主窗口 X 隐藏到托盘
    // 同一套心智）；会话仍在主窗口「进行中的会话」里可召回。
    let vp = ctx.input(|i| i.viewport().clone());
    if vp.close_requested() {
        hide_window(ctx, &mut v, &session, sessions);
        return;
    }
    if !v.window_open {
        // 窗口已隐藏/关闭（刚置位，或关窗后、父窗口摘掉本 viewport 之前的残余 pass）：
        // 不再渲染，也不把输入转给远端。会话本身仍在引擎里。
        return;
    }

    // 全屏状态以 viewport 为准（用户可能用系统快捷键或顶栏 F11 切的）；演示截图环境变量
    // `RUST_TUNNEL_GUI_DEMO_SESSION=fullscreen` 强制走全屏渲染分支（正常启动恒 false）。
    // 换会话进来时先把本视图的旧全屏态对齐到窗口现状，避免把「本来就全屏」误判成刚进入
    // 全屏而重弹首次提示条。
    if switched {
        v.fullscreen = vp.fullscreen.unwrap_or(false) || crate::preview::demo_fullscreen();
    }
    let was_fullscreen = v.fullscreen;
    v.fullscreen = vp.fullscreen.unwrap_or(false) || crate::preview::demo_fullscreen();
    if v.fullscreen && !was_fullscreen && v.fullscreen_hint_at.is_none() {
        // 进入全屏：记下时刻给首次提示条（F11 / 按钮 / 面板 / 系统途径最终都会走到这里，或已在
        // 触发处记过 → 这里的 `is_none()` 防重复重置计时）。
        v.fullscreen_hint_at = Some(Instant::now());
    } else if !v.fullscreen {
        v.fullscreen_hint_at = None;
    }
    if v.fullscreen {
        // 进入全屏时收起下拉面板：全屏里没有顶栏菜单，孤零零的面板会挡住画面。
        v.panel = None;
    }
    handle_shortcuts(ctx, &mut v, &session, sessions, &state);

    // 首帧前把默认显示器同步给引擎：输入坐标按**所选显示器**的尺寸映射，而 `reset_session`
    // 会把 `selected_display` 清成 `None`。
    if v.selected_display().is_none() {
        let displays = v.displays();
        if let Some(display) = displays.first() {
            v.set_selected_display(display.id, &session);
        }
    }

    // 本帧捕获判据：先清零，`capture_input` 真正运行时再置 true（见 `RemoteView::capture_this_frame`）。
    v.capture_this_frame = false;
    // 「仅文件传输」且侧栏被用户收起时，画面区仍要接收拖入的文件。
    if active.mode == RemoteMode::FileTransfer && !v.side_panel_open {
        let uploaded = upload_dropped_files(ctx, &session, &state.remote_dir);
        if uploaded > 0 {
            tracing::info!(count = uploaded, dir = %state.remote_dir, "已把拖入的文件加入上传队列");
        }
    }
    let embedded = matches!(class, egui::ViewportClass::Embedded);
    // 会话视口的样式覆盖：必须在**本视口的第一次绘制之前**装上，且守卫活到回调结束。
    let _style = theme::scoped_session_style(ctx);
    render(&mut v, ctx, &session, sessions, active, &state, embedded);
    // 首帧到达（有画面）是统计角标 / 提示条 / 等待场景的判据：`render` 里的 `scene` 刚刷过。
    let has_frame = v.frame_dims().0 > 0;
    // 锁屏二次确认弹层：模态期间不注入输入、Esc 只关弹层。
    lock_confirm_modal(ctx, &mut v, &session);
    // 首次会话操作提示：不抢焦点、不挡操作；面板打开 / 等待画面 / 首帧前不画。
    session_hint(ctx, &session, &mut v, has_frame);

    // 本帧没捕获到（模式非完全控制 / 画面还没到 / 独占组合键刚被拦下 / 面板展开），或窗口
    // 失焦/最小化 → 补发一次输入抬起，避免远端残留按下的键。`release_all` 幂等。
    let view_unfocused = vp.minimized.unwrap_or(false) || vp.focused == Some(false);
    if !v.capture_this_frame || view_unfocused {
        v.release_input(&session);
    }

    // 标签状态点（呼吸）与统计读数都在变：窗口打开期间按 400ms 续帧（静止画面不成片重绘）。
    if v.window_open {
        ctx.request_repaint_after(Duration::from_millis(400));
    }
}

/// 本帧 `Esc` 该做什么（纯函数，便于表格驱动单测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EscAction {
    /// 顶部菜单面板打开：只关面板，本帧不退出全屏。
    ClosePanel,
    /// 全屏且无面板：退出全屏。
    ExitFullscreen,
    /// 无浮层、非全屏：不消费，透传远端。
    Passthrough,
}

/// `Esc` 的优先级：**面板 > 全屏 > 透传**（02 §4.8）。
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
/// 锁屏确认弹层打开时**不处理** Esc：那是「关掉弹层」的语义，由 Modal 的 `should_close`
/// 自己消费（它 `consume_key` 掉这一帧的 Esc）。
fn handle_shortcuts(
    ctx: &egui::Context,
    v: &mut RemoteView,
    session: &dyn SessionBackend,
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
    // 会话切换快捷键只在「非独占键盘、无模态弹层、无面板」时生效。
    if !v.exclusive_keyboard && !v.confirm_lock && v.panel.is_none() {
        handle_switch_shortcuts(ctx, session, sessions, &state.sessions);
    }
    if ctx.input(|i| i.key_pressed(egui::Key::F11)) {
        v.fullscreen = !v.fullscreen;
        if v.fullscreen {
            v.fullscreen_hint_at = Some(Instant::now());
        } else {
            v.fullscreen_hint_at = None;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(v.fullscreen));
    } else if !v.confirm_lock
        && matches!(
            decide_esc(v.panel.is_some(), v.fullscreen),
            EscAction::ExitFullscreen
        )
        && ctx.input(|i| i.key_pressed(egui::Key::Escape))
    {
        // 刻意**不**在这里把 `v.fullscreen` 改成 false：本帧还要靠它让 `capture_input` 吞掉
        // 这次 Esc（否则它会透传给远端）。下一帧 `vp.fullscreen` 变 false 时自然同步。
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
    session: &dyn SessionBackend,
    sessions: &Arc<SessionViews>,
    list: &[SessionSummary],
) {
    let current = list.iter().position(|s| s.session_id == session.id());
    let Some(idx) = consume_switch_shortcut(ctx, current, list.len()) else {
        return;
    };
    let target = &list[idx];
    if target.session_id != session.id() {
        sessions.activate(
            ctx,
            &|id| session.focus_session(id),
            &target.session_id,
            target.role,
        );
    }
}

// ── 窗口主体（v4：Edge 式顶栏 + 全屏 HUD） ─────────────────────────────────────

/// 渲染窗口主体（非嵌入路径）。`embedded` 走 [`render_embedded`]（集成不支持多窗口时的兜底）。
///
/// # 顶栏是布局 chrome
///
/// `top_bar` 是 `TopBottomPanel::top`：先占掉 40px，`CentralPanel` 只在剩余区域画画面/缩放/
/// 捕获输入，所以画面永远不会被标签条或菜单按钮遮住。全屏时 chrome 隐藏，画面铺满整窗，
/// 顶部只浮一枚倒梯形 HUD（[`fullscreen_hud`]）。
///
/// # 层次（由下到上）
///
/// 顶栏（布局）→ 右侧栏（真面板）→ 画面 → 下拉面板（顶 54）/ 重连条（y = 66）/
/// 统计角标（左下）/ 首次提示（底 12）/ 全屏 HUD（全屏时顶部居中）/ 锁屏确认（Modal）→
/// 8 向缩放热区（最后创建 → 同层内优先命中）。
fn render(
    v: &mut RemoteView,
    ctx: &egui::Context,
    session: &dyn SessionBackend,
    sessions: &Arc<SessionViews>,
    active: &ActiveSessionInfo,
    state: &RemoteUiState,
    embedded: bool,
) {
    if embedded {
        render_embedded(v, ctx, session, sessions, active, state);
        return;
    }
    let p = theme::palette(ctx.style().as_ref());
    let fullscreen = v.fullscreen;
    // ① 浏览器式顶栏（标签条 + 菜单 + caption）。全屏时不画（chrome 隐藏）。
    if !fullscreen && top_bar(ctx, v, session, sessions, state, active) {
        return; // 点了 caption ✕：窗口已隐藏，本帧不再画其余内容
    }
    // ② 右侧文件 / 剪贴板侧栏：唯一的真面板（在 CentralPanel 之前展示才真正占掉右侧一条）。
    if v.side_panel_open {
        side_panel(ctx, v, session, state, active);
    }
    // ③ 画面铺满顶栏之下的剩余区域（全屏时铺满整窗，chrome 全隐）。
    egui::CentralPanel::default()
        .frame(theme::scene_frame(&ctx.style()))
        .show(ctx, |ui| scene(ui, v, session, active));

    // ④ 下拉面板（宽 382、r24 玻璃浮层、右缘贴近触发按钮）；全屏时没有菜单入口，强制关闭。
    if fullscreen {
        v.panel = None;
        fullscreen_hud(ctx, session, state, &p);
        fullscreen_hint(ctx, session, v, &p);
    } else {
        control_panel(ctx, v, session, sessions, state, active);
    }

    // ⑤ 重连条（顶栏 40 + 12 = 52；面板打开时不画，避免与面板重叠）。
    if v.reconnect_note.is_some() && v.panel.is_none() && !v.confirm_lock {
        egui::Area::new(sid(session.id(), "session_reconnect"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, RECONNECT_TOP))
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(p.glass_fill)
                    .stroke(Stroke::new(1.0_f32, p.glass_stroke))
                    .corner_radius(CornerRadius::same(18))
                    .inner_margin(egui::Margin::symmetric(14, 5))
                    .shadow(theme::shadow_2(&p))
                    .show(ui, |ui| reconnect_strip(ui, v, session));
            });
    }

    // 关键帧请求速率：管理面只累计计数，这里按累计值差分每秒结算一次（与帧率同款）。
    // 只有控制器会发关键帧请求；被控端保持 0。
    if active.role == SessionRole::Controller {
        let total = state
            .keyframe_requests
            .iter()
            .copied()
            .fold(0_u32, u32::saturating_add);
        v.poll_keyframe_rate(total, Instant::now());
    }

    // ⑥ 统计角标（左下 12/12，160×96）：面板开 / 模态 / 仅文件 / 首帧前不画。
    if v.stats_overlay
        && v.panel.is_none()
        && !v.confirm_lock
        && active.mode != RemoteMode::FileTransfer
        && (v.frame_dims().0 > 0 || crate::preview::demo_stats())
    {
        stats_overlay(ctx, session, v, active, state);
    }

    // ⑦ 8 向缩放热区：**最后**创建——同层内后注册者先命中，指针落在上缘 5px / 四角 12×12 时
    // 优先缩放而不是拖顶栏（全屏 / 最大化由它自己跳过）。
    widgets::window_resize_handles(ctx);
}

/// 嵌入兜底路径：把同样的菜单塞进一个 `egui::Window`（无独立视口时只有这一条路）。
///
/// 没有浏览器顶栏 / 标签条 / 8 向缩放热区（宿主窗口有自己的标题栏）：一行状态 + 菜单按钮、
/// 内联面板、重连条、侧栏、画面直接按顺序叠在窗口内容里。
fn render_embedded(
    v: &mut RemoteView,
    ctx: &egui::Context,
    session: &dyn SessionBackend,
    sessions: &Arc<SessionViews>,
    active: &ActiveSessionInfo,
    state: &RemoteUiState,
) {
    egui::Window::new("远程控制")
        .id(sid(session.id(), "session_window_embedded"))
        .default_size([900.0, 620.0])
        .show(ctx, |ui| {
            let p = theme::palette(ui.style());
            ui.horizontal(|ui| {
                let mut left = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(ui.max_rect())
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                left.spacing_mut().item_spacing.x = 6.0;
                let dot = state_dot_color(left.ctx(), state, active, &p);
                let (dot_rect, _) =
                    left.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                left.painter().circle_filled(dot_rect.center(), 4.0, dot);
                left.label(
                    RichText::new(format!(
                        "{} · {}",
                        active.peer_name,
                        state_label(active.state)
                    ))
                    .font(icons::heading_font(14.0))
                    .color(p.text_1),
                );
                let mut right = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(ui.max_rect())
                        .layout(egui::Layout::right_to_left(egui::Align::Center)),
                );
                category_buttons(&mut right, v, active, &p);
            });
            ui.add_space(6.0);
            if let Some(kind) = v.panel {
                let frame = theme::panel_frame(ui.style()).show(ui, |ui| {
                    ui.set_width(PANEL_WIDTH - 36.0);
                    widgets::scroll_area_with(
                        ui,
                        "session_panel_embedded_scroll",
                        widgets::ScrollAreaOpts {
                            max_height: Some(PANEL_MAX_BODY_HEIGHT),
                            fit: widgets::ScrollFit::Inset,
                            shrink_to_content: true,
                            stick_to_bottom: false,
                        },
                        |ui| panel_body(ui, v, session, sessions, state, active, kind),
                    );
                });
                v.panel_rect = Some(frame.response.rect);
            } else {
                v.panel_rect = None;
            }
            if v.reconnect_note.is_some() && v.panel.is_none() {
                reconnect_strip(ui, v, session);
            }
            if v.side_panel_open {
                side_contents(ui, v, session, state, active);
            }
            scene(ui, v, session, active);
        });
}

/// 右侧文件 / 剪贴板侧栏（真面板）：右侧贴边、宽 320（W < 900 → 280）、底贴窗底；`card` 底。
///
/// 画面随之变窄是用户主动展开的结果（不是浮层那种隐现）——所以它是唯一不遵守「不推画面」的面板。
/// 它排在顶栏之后自动从顶栏下方开始（顶栏是 `TopBottomPanel`，已占掉垂直空间）。
fn side_panel(
    ctx: &egui::Context,
    v: &mut RemoteView,
    session: &dyn SessionBackend,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
) {
    let p = theme::palette(ctx.style().as_ref());
    let width = if ctx.screen_rect().width() < 900.0 {
        280.0
    } else {
        320.0
    };
    egui::SidePanel::right(sid(session.id(), "session_side"))
        .resizable(false)
        .exact_width(width)
        .frame(egui::Frame::new().fill(p.card).inner_margin(egui::Margin {
            left: 14,
            right: 10,
            top: 10,
            bottom: 10,
        }))
        .show(ctx, |ui| {
            // 顶栏是 TopBottomPanel（先占位），侧栏天然从它下方开始。
            ui.horizontal(|ui| {
                widgets::card_header_with_icon(ui, Some(Icon::Download), "文件与剪贴板", None);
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

// ── 54px 浮光玻璃顶栏（v5） ───────────────────────────────────────────────────

/// 右胶囊宽度：左右 pad 4 + 菜单钮 n×30 +（分隔 11 + 全屏 30）+（非 mac：分隔 11 + caption 3×28）。
fn right_capsule_width(category_count: usize, macos: bool) -> f32 {
    let count = u16::try_from(category_count).map_or(0.0, f32::from);
    // macOS 全屏走左上角绿色按钮（原生全屏），顶栏不再放全屏按钮与分隔线。
    let fullscreen = if macos {
        0.0
    } else {
        1.0 + BAR_DIVIDER_MARGIN * 2.0 + MENU_BTN
    };
    let captions = if macos {
        0.0
    } else {
        1.0 + BAR_DIVIDER_MARGIN * 2.0 + CAPTION_BTN_W * 3.0
    };
    CAPSULE_PAD * 2.0 + count * MENU_BTN + fullscreen + captions
}

/// 会话窗口顶部 54px 玻璃顶栏：**布局 chrome，不消失**；透明底（透出系统模糊）+ 左右两枚
/// r14 玻璃胶囊（高 38、距顶 8）。
///
/// 结构（左 → 右）：左胶囊 = 会话标签条（macOS 距左 78 让开原生红绿灯）→ 空白拖拽区 →
/// 右胶囊 = 6 栏菜单 + 分隔 + 全屏 +（Windows）分隔 + caption 3 键。
///
/// 返回 `true` 表示本帧点了 caption ✕（窗口已隐藏；调用方应停止画其余内容）。
#[expect(
    clippy::too_many_lines,
    reason = "顶栏按「右胶囊 → 左胶囊」的绘制顺序读：拖拽区、胶囊宽度预算、按钮、标签条在同一闭包里按几何依次排布，拆开只会反复传状态"
)]
fn top_bar(
    ctx: &egui::Context,
    v: &mut RemoteView,
    session: &dyn SessionBackend,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
) -> bool {
    let p = theme::palette(ctx.style().as_ref());
    // macOS 顶栏没有 caption ✕（红绿灯在左上角），`hidden` 不会被改写。
    #[cfg(not(target_os = "macos"))]
    let mut hidden = false;
    #[cfg(target_os = "macos")]
    let hidden = false;
    let panel = egui::TopBottomPanel::top(sid(session.id(), "session_top_bar"))
        .resizable(false)
        .show_separator_line(false)
        .exact_height(TOP_BAR_HEIGHT)
        .frame(theme::tab_strip_frame(ctx.style().as_ref()))
        .show(ctx, |ui| {
            let bar = ui.max_rect();
            // 透明交换链不可用时（Glow / 非 DX12 后端）画极光玻璃底；可用时（macOS 的
            // NSVisualEffectView、Windows 的 DWM Acrylic）保持 α=0，让系统模糊直接透出来。
            if !crate::backdrop::real_alpha() {
                theme::paint_glass_backdrop(ui.painter(), bar, &p);
            }
            // 拖拽区先注册（整条）；胶囊里的标签 / 菜单 / caption 之后注册 → 命中优先落进去。
            let drag = ui.interact(
                bar,
                ui.id().with("session_bar_drag"),
                egui::Sense::click_and_drag(),
            );
            if drag.dragged() {
                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            if drag.double_clicked() {
                let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
            }

            // ── 右胶囊：菜单 + 全屏 + caption（贴右 16、与左胶囊同高）────────────────
            let category_count = ControlPanelKind::ALL
                .iter()
                .filter(|kind| !category_hidden(**kind, active.mode))
                .count();
            let right_w = right_capsule_width(category_count, cfg!(target_os = "macos"));
            let right_rect = Rect::from_min_size(
                egui::pos2(
                    bar.right() - CAPSULE_MARGIN - right_w,
                    bar.top() + CAPSULE_TOP,
                ),
                egui::vec2(right_w, CAPSULE_H),
            );
            theme::paint_glass_capsule(ui.painter(), right_rect, CAPSULE_R, p.glass_chrome, &p);
            {
                let inner = right_rect.shrink2(egui::vec2(CAPSULE_PAD, 0.0));
                let mut right = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(inner)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                right.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                category_buttons(&mut right, v, active, &p);
                #[cfg(not(target_os = "macos"))]
                {
                    bar_divider(&mut right, &p);
                    if widgets::toolbar_toggle(
                        &mut right,
                        Icon::Fullscreen,
                        false,
                        "切换全屏（F11；全屏时 Esc 退出）",
                        MENU_BTN,
                    )
                    .clicked()
                    {
                        enter_fullscreen(ctx, v);
                    }
                    bar_divider(&mut right, &p);
                    // caption 3 键（左→右：最小化 / 最大化·还原 / 关闭）。
                    let caption_size = egui::vec2(CAPTION_BTN_W, MENU_BTN);
                    if widgets::glass_caption_button(
                        &mut right,
                        widgets::CaptionKind::Minimize,
                        caption_size,
                    )
                    .clicked()
                    {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                    }
                    let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
                    let max_kind = if maximized {
                        widgets::CaptionKind::Restore
                    } else {
                        widgets::CaptionKind::Maximize
                    };
                    if widgets::glass_caption_button(&mut right, max_kind, caption_size).clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                    }
                    if widgets::glass_caption_button(
                        &mut right,
                        widgets::CaptionKind::Close,
                        caption_size,
                    )
                    .clicked()
                    {
                        hidden = true;
                        hide_window(ctx, v, session, sessions);
                    }
                }
            }
            if hidden {
                return; // 窗口已隐藏：本帧不画标签 / 不响应其它点击
            }

            // ── 左胶囊：会话标签条（macOS 左让位 78 给原生红绿灯）──────────────────
            let left_x = if cfg!(target_os = "macos") {
                theme::MACOS_TRAFFIC_LIGHTS_W
            } else {
                CAPSULE_MARGIN
            };
            let max_left_w = (right_rect.left() - CAPSULE_GAP - (bar.left() + left_x)).max(120.0);
            // 标签宽度预算（多开 v4.1）：放不下先压各标签名称列（下限 36），仍放不下才在
            // 胶囊内横向滚动；预算只按胶囊内可用宽算，不越界压右侧菜单胶囊。
            let name_font = FontId::new(13.0, egui::FontFamily::Proportional);
            let fixed: Vec<f32> = state.sessions.iter().map(tab_fixed_width).collect();
            let names: Vec<f32> = state
                .sessions
                .iter()
                .map(|summary| measure_tab_name_width(ui.painter(), &summary.peer_name, &name_font))
                .collect();
            let inner_avail = (max_left_w - CAPSULE_PAD * 2.0).max(1.0);
            let (tab_widths, _fits) = fit_tab_widths(&fixed, &names, inner_avail);
            let gaps = TAB_SPACING * count_f32(tab_widths.len().saturating_sub(1));
            let natural_w = CAPSULE_PAD * 2.0 + tab_widths.iter().sum::<f32>() + gaps;
            let left_w = natural_w.min(max_left_w);
            let left_rect = Rect::from_min_size(
                egui::pos2(bar.left() + left_x, bar.top() + CAPSULE_TOP),
                egui::vec2(left_w, CAPSULE_H),
            );
            theme::paint_glass_capsule(ui.painter(), left_rect, CAPSULE_R, p.glass_chrome, &p);
            tabs_ui(ui, left_rect, v, session, sessions, state, &tab_widths, &p);
        });
    let rect = panel.response.rect;
    // 顶栏整条外框（含全宽：胶囊之间透出模糊背景的空白段也算顶栏）：点它的任何位置都不算点外。
    v.tab_strip_rect = Some(rect);
    hidden
}

/// 标签条：铺在左胶囊内（四周 `CAPSULE_PAD` 内边距、30 高居中）；宽度由 `top_bar` 用
/// [`fit_tab_widths`] 按胶囊可用宽统一预算后传入。
///
/// # 多开（v4.1）
///
/// 放得下时每枚标签取自然宽（名称封顶 `TAB_MAX_W`）；放不下先把各标签的名称列等比压窄
/// （每枚不少于 `TAB_MIN_NAME_W`）直到恰好铺满胶囊——**不画横向滚动条**：egui 的悬浮滚动条
/// 在 30px 标签高里正好压在名称上（且多窗口共享滚动偏移时更乱）。真压到最小宽还放不下时
/// 退回横向滚动（滚动条隐藏，滚轮 / 触控板横滑可用），并在窗口获得焦点 / 首次打开时把
/// 本窗口的激活标签滚进可视区（`RemoteView::tab_scroll_to_own`）。
#[expect(
    clippy::too_many_arguments,
    reason = "标签条按「胶囊矩形 / 视图状态 / 会话表 / 预算宽 / 调色板」取参；拆成结构体只会多一层只为凑 lint 的包装"
)]
fn tabs_ui(
    ui: &mut Ui,
    capsule: Rect,
    v: &mut RemoteView,
    own: &dyn SessionBackend,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
    widths: &[f32],
    p: &theme::Palette,
) {
    let inner = Rect::from_min_max(
        egui::pos2(capsule.left() + CAPSULE_PAD, capsule.top() + CAPSULE_PAD),
        egui::pos2(capsule.right() - CAPSULE_PAD, capsule.bottom() - CAPSULE_PAD),
    );
    let mut strip = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    strip.spacing_mut().item_spacing.x = TAB_SPACING;
    let want_scroll = v.tab_scroll_to_own;
    egui::ScrollArea::horizontal()
        .id_salt(sid(own.id(), "session_tab_strip_scroll"))
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .max_height(TAB_HEIGHT)
        .auto_shrink([false, false])
        .show(&mut strip, |ui| {
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = TAB_SPACING;
                for (summary, width) in state.sessions.iter().zip(widths.iter().copied()) {
                    let rect = session_tab(ui, own, sessions, summary, width, p);
                    if want_scroll && summary.session_id == own.id() {
                        // `None` = 只滚到「恰好露出」为止；滚过一次就清请求，不跟用户抢滚动。
                        ui.scroll_to_rect(rect, None);
                    }
                }
            });
        });
    if want_scroll {
        v.tab_scroll_to_own = false;
    }
}

/// 相邻标签间距。
const TAB_SPACING: f32 = 2.0;
/// 名称列压窄后的下限（再窄只剩「…」没意义）。
const TAB_MIN_NAME_W: f32 = 36.0;

/// 单枚标签里**不随名称伸缩**的固定部分：左右 padding 10 + 状态点 7 + 间距 6 +（被控）
/// Lock 10+6 +（持焦点）6+6 + 关闭位 24。
fn tab_fixed_width(summary: &SessionSummary) -> f32 {
    let lock_w = if summary.role == SessionRole::Controlled {
        10.0 + 6.0
    } else {
        0.0
    };
    let focus_w = if summary.focused { 6.0 + 6.0 } else { 0.0 };
    10.0 * 2.0 + 7.0 + 6.0 + lock_w + focus_w + 24.0
}

/// 名称在 13px 字体下的自然宽。
fn measure_tab_name_width(painter: &egui::Painter, name: &str, font: &FontId) -> f32 {
    painter
        .layout_no_wrap(name.to_owned(), font.clone(), Color32::WHITE)
        .size()
        .x
}

/// 按可用宽算出每枚标签的最终宽（纯函数，单测锁死）：
/// 1. 自然宽总和放得下 → 原样（名称封顶 `TAB_MAX_W - fixed`）；
/// 2. 放不下 → 每枚先压到最小宽（名称列 ≤ `TAB_MIN_NAME_W`），把剩余余量均分回名称列，
///    不超过各自自然宽；返回 `fits = true`（不滚动）；
/// 3. 连最小宽总和都放不下 → 全取最小宽，返回 `fits = false`（调用方横向滚动）。
fn fit_tab_widths(fixed: &[f32], names: &[f32], avail: f32) -> (Vec<f32>, bool) {
    let n = fixed.len();
    if n == 0 || names.len() != n {
        return (Vec::new(), true);
    }
    let spacing = TAB_SPACING * count_f32(n.saturating_sub(1));
    let natural: Vec<f32> = (0..n)
        .map(|i| fixed[i] + names[i].min((TAB_MAX_W - fixed[i]).max(0.0)))
        .collect();
    let natural_total = natural.iter().sum::<f32>() + spacing;
    if natural_total <= avail {
        return (natural, true);
    }
    let mins: Vec<f32> = (0..n)
        .map(|i| fixed[i] + names[i].min(TAB_MIN_NAME_W))
        .collect();
    let min_total = mins.iter().sum::<f32>() + spacing;
    if min_total >= avail {
        return (mins, min_total <= avail);
    }
    let budget = (avail - min_total) / count_f32(n);
    let widths = (0..n)
        .map(|i| (mins[i] + budget).min(natural[i]))
        .collect();
    (widths, true)
}

/// `usize` → `f32`（数量级最多几十枚标签，f32 精确表示；走 `u16` 避开 pedantic 精度告警）。
fn count_f32(n: usize) -> f32 {
    u16::try_from(n).map_or(f32::from(u16::MAX), f32::from)
}

/// 单个会话标签（浮光玻璃胶囊内）：高 30、r10；激活 = `glass_chip` 浅色块 + 顶缘内高光；
/// 未激活 hover 淡底；状态点 7 + 名称 13（截断，最大宽 200）+（被控）`Lock` 10 +
/// （持焦点）6px `accent` 点 + ✕（视觉 18 / 命中 26；激活或悬停才显示）。
///
/// 宽度由 [`tabs_ui`] 按可用宽统一预算（[`fit_tab_widths`]）后传入，名称列按 `width - fixed`
/// 截断——放不下时各标签一起收窄而不是越界压右侧菜单或叠滚动条。
///
/// 激活态表达的是**本窗口会话**（不是引擎焦点）；点未激活的控制器标签 → `sessions.activate`
/// （窗口切到那条会话并切焦点）；被控标签禁用：无 hover 底、无 ✕、tooltip 说明原因。
/// 返回标签实测矩形（`tabs_ui` 用来把激活标签滚进可视区）。
#[expect(
    clippy::too_many_lines,
    reason = "标签项要按「底 / 点 / 名 / Lock / 焦点点 / ✕」同一坐标系顺序绘制并处理两处命中；拆开只会把同一组定位常量反复传递"
)]
fn session_tab(
    ui: &mut Ui,
    own: &dyn SessionBackend,
    sessions: &Arc<SessionViews>,
    summary: &SessionSummary,
    width: f32,
    p: &theme::Palette,
) -> egui::Rect {
    let is_own = summary.session_id == own.id();
    let controlled = summary.role == SessionRole::Controlled;
    let name_font = FontId::new(13.0, egui::FontFamily::Proportional);
    let pad_x = 10.0;
    let dot_w = 7.0;
    let gap = 6.0;
    let fixed = tab_fixed_width(summary);
    let name_cap = (width - fixed).max(0.0);
    let name = widgets::truncate_to_width(ui.painter(), &summary.peer_name, &name_font, name_cap);
    let name_w = ui
        .painter()
        .layout_no_wrap(name.clone(), name_font.clone(), p.text_1)
        .size()
        .x
        .min(name_cap);
    let sense = if controlled {
        egui::Sense::hover()
    } else {
        egui::Sense::click()
    };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, TAB_HEIGHT), sense);
    let radius = CornerRadius::same(theme::R_MD);
    if is_own {
        // 激活标签：胶囊内浅色 chip（白 10% 深 / 墨 8% 浅）+ 顶缘内高光。
        ui.painter().rect_filled(rect, radius, p.glass_chip);
        ui.painter().hline(
            egui::Rangef::new(rect.left() + 6.0, rect.right() - 6.0),
            rect.top() + 1.0,
            Stroke::new(1.0_f32, theme::glass_rim(p)),
        );
    } else if !controlled && resp.hovered() {
        ui.painter().rect_filled(rect, radius, p.hover);
    }
    let cy = rect.center().y;
    let mut x = rect.left() + pad_x;
    ui.painter().circle_filled(
        egui::pos2(x + 3.5, cy),
        3.5,
        widgets::session_dot_color(summary, p),
    );
    x += dot_w + gap;
    let text_color = if is_own || (!controlled && resp.hovered()) {
        p.text_1
    } else {
        p.text_2
    };
    widgets::paint_text_vcentered(ui.painter(), x, cy, &name, name_font.clone(), text_color);
    x += name_w;
    if controlled {
        x += 6.0;
        icons::paint(
            ui.painter(),
            Rect::from_min_size(egui::pos2(x, cy - 5.0), egui::vec2(10.0, 10.0)),
            Icon::Lock,
            p.text_3,
            1.5,
        );
        x += 10.0;
    }
    if summary.focused {
        x += 6.0;
        ui.painter()
            .circle_filled(egui::pos2(x + 3.0, cy), 3.0, p.accent);
    }
    if resp.has_focus() {
        widgets::paint_focus_ring(ui.painter(), rect, theme::R_MD, p);
    }
    if controlled {
        widgets::tooltip_or_disabled(
            ui,
            &resp,
            false,
            "",
            "被控会话没有独立窗口；切换焦点后请看主窗口顶部的被控横幅",
        );
        return rect;
    }
    // ✕：视觉 18×18、命中 26×26；激活恒显、未激活 hover 才显（位置常驻，悬停不跳宽）。
    // 后注册 → 命中优先于整项；点它只断这一条会话，不再触发切换。
    let close_id = ui.make_persistent_id(("session_tab_close", summary.session_id.as_str()));
    let close_center = egui::pos2(rect.right() - pad_x - 9.0, cy);
    let close_hit = Rect::from_center_size(close_center, egui::vec2(26.0, 26.0));
    let close_resp = ui.interact(close_hit, close_id, egui::Sense::click());
    if is_own || resp.hovered() || close_resp.hovered() {
        let close_btn = Rect::from_center_size(close_center, egui::vec2(20.0, 20.0));
        if close_resp.hovered() {
            ui.painter().rect_filled(
                close_btn,
                CornerRadius::same(theme::R_XS),
                p.glass_chip,
            );
        }
        let close_color = if close_resp.hovered() {
            p.text_1
        } else {
            p.text_2
        };
        icons::paint(
            ui.painter(),
            Rect::from_center_size(close_center, egui::vec2(10.0, 10.0)),
            Icon::Close,
            close_color,
            1.5,
        );
        if close_resp.has_focus() {
            widgets::paint_focus_ring(ui.painter(), close_btn, theme::R_XS, p);
        }
        widgets::tooltip(ui, &close_resp, "断开此会话（不影响其它会话）");
    }
    if close_resp.clicked() {
        own.abort_session(&summary.session_id);
        return rect;
    }
    if resp.clicked() && !is_own {
        // 激活另一条控制器会话：`sessions.activate` 设焦点，窗口随之切到它（窗口隐藏时一并召回）。
        sessions.activate(
            ui.ctx(),
            &|id| own.focus_session(id),
            &summary.session_id,
            summary.role,
        );
    }
    if !controlled && !is_own && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    widgets::tooltip(
        ui,
        &resp,
        "Ctrl+Tab 切换 · Ctrl+Shift+Tab 反向 · Ctrl+1…9 直达",
    );
    rect
}

/// 该栏目在当前会话模式下是否隐藏：仅文件模式隐藏 显示屏 / 画质 / 声音（无可调项）。
#[must_use]
fn category_hidden(kind: ControlPanelKind, mode: RemoteMode) -> bool {
    mode == RemoteMode::FileTransfer
        && matches!(
            kind,
            ControlPanelKind::Display | ControlPanelKind::Quality | ControlPanelKind::Sound
        )
}

/// 顶栏菜单的 6 个图标按钮（30×30，从左到右 = `ControlPanelKind::ALL`；仅文件模式隐藏
/// 显示屏 / 画质 / 声音）。点同一栏关闭、点其它栏直接切换；打开时记录按钮右缘作为面板锚点。
///
/// 为什么用固定宽子 UI：调用方常处于 `right_to_left` 布局（caption 在右）；这里先按可见栏数
/// 占一块定宽区域，块内再按左→右排，两个方向都不乱。
fn category_buttons(
    ui: &mut Ui,
    v: &mut RemoteView,
    active: &ActiveSessionInfo,
    p: &theme::Palette,
) {
    let displays = v.displays();
    let display_disabled = displays.len() <= 1;
    let display_reason = if displays.is_empty() {
        "对端尚未上报显示器列表"
    } else {
        "仅一台显示器"
    };
    let count = ControlPanelKind::ALL
        .iter()
        .filter(|kind| !category_hidden(**kind, active.mode))
        .count();
    let width = u16::try_from(count).map_or(0.0, f32::from) * MENU_BTN;
    ui.allocate_ui_with_layout(
        egui::vec2(width, MENU_BTN),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            for kind in ControlPanelKind::ALL {
                if category_hidden(kind, active.mode) {
                    continue; // 仅文件模式：这三栏没有可调项
                }
                let tip = category_tip(kind, v, &displays);
                let disabled = (kind == ControlPanelKind::Display && display_disabled)
                    .then_some(display_reason);
                let panel_open = v.panel == Some(kind);
                // 声音栏目图标跟随开关：关掉转发时换成带叉的喇叭（比只靠 tooltip 更早被看见）。
                let icon = match kind {
                    ControlPanelKind::Sound if !v.audio_enabled => Icon::SpeakerMuted,
                    _ => category_icon(kind),
                };
                let (clicked, rect) = category_button(ui, icon, &tip, panel_open, disabled, p);
                if clicked {
                    if panel_open {
                        v.panel = None;
                        v.panel_anim = None;
                        v.panel_right_inset = None;
                    } else {
                        v.panel = Some(kind);
                        // 换栏直切也重新起表（160ms 自 -8px 入场）。
                        v.panel_anim = Some((kind, Instant::now()));
                        v.panel_right_inset =
                            Some((ui.ctx().screen_rect().right() - rect.right()).max(0.0));
                    }
                }
            }
        },
    );
}

/// 栏目的图标（18px；声音栏在关闭转发时换成 `SpeakerMuted`，见 [`category_buttons`]）。
fn category_icon(kind: ControlPanelKind) -> Icon {
    match kind {
        ControlPanelKind::Display => Icon::Displays,
        ControlPanelKind::Quality => Icon::Sparkle,
        ControlPanelKind::Window => Icon::Window,
        ControlPanelKind::Sound => Icon::Speaker,
        ControlPanelKind::Interact => Icon::Mouse,
        ControlPanelKind::Tools => Icon::Wrench,
    }
}

/// 栏目按钮的 tooltip：**恒带当前值摘要**（顶栏按钮只有图标，tooltip 是唯一的信息通道）。
fn category_tip(
    kind: ControlPanelKind,
    v: &RemoteView,
    displays: &[rust_tunnel_remote::DisplayInfo],
) -> String {
    let current = v
        .selected_display()
        .or_else(|| displays.first().map(|d| d.id));
    let display_name = current
        .and_then(|id| displays.iter().find(|d| d.id == id))
        .map_or(UNKNOWN, |d| d.name.as_str());
    match kind {
        ControlPanelKind::Display => format!("显示屏（{display_name}）"),
        ControlPanelKind::Quality => {
            format!("画质（{} · {} fps）", v.quality.label(), v.frame_rate())
        }
        ControlPanelKind::Window => format!("窗口（{}）", v.scale.label()),
        ControlPanelKind::Sound => format!("声音（{}）", if v.audio_enabled { "开" } else { "关" }),
        ControlPanelKind::Interact => "交互".to_owned(),
        ControlPanelKind::Tools => "工具".to_owned(),
    }
}

/// 单个菜单按钮（玻璃胶囊内）：30×30、r10、图标 18。默认 `text_2`；hover 叠 `glass_chip` +
/// `text_1`；激活（对应面板开）= 靛→紫渐变实底 + `accent_glow` 光晕 + 白色图标；禁用态
/// `disabled` + tooltip 说明原因。返回（是否点击，按钮矩形供面板锚定）。
fn category_button(
    ui: &mut Ui,
    icon: Icon,
    tip: &str,
    active: bool,
    disabled: Option<&str>,
    p: &theme::Palette,
) -> (bool, Rect) {
    let sense = if disabled.is_some() {
        Sense::hover()
    } else {
        Sense::click()
    };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(MENU_BTN, MENU_BTN), sense);
    let radius = CornerRadius::same(theme::R_MD);
    if active && disabled.is_none() {
        // 激活：渐变实底 + 光晕（方案 A「选中即发光」），与顶栏的靛紫品牌渐变同源。
        ui.painter()
            .add(egui::Shape::Rect(theme::accent_shadow(p).as_shape(rect, radius)));
        theme::brand_fill(
            ui.painter(),
            rect,
            f32::from(theme::R_MD),
            p.accent_fill,
            p.accent_to,
            None,
        );
    } else if disabled.is_none() {
        let hover_t = ui.ctx().animate_bool_with_time(
            resp.id.with("hover"),
            resp.hovered(),
            motion::dur::FAST,
        );
        if hover_t > 0.001 {
            ui.painter().rect_filled(
                rect,
                radius,
                motion::lerp_color(Color32::TRANSPARENT, p.glass_chip, hover_t),
            );
        }
    }
    let fg = if disabled.is_some() {
        p.disabled
    } else if active {
        p.on_accent
    } else if resp.hovered() {
        p.text_1
    } else {
        p.text_2
    };
    icons::paint(
        ui.painter(),
        Rect::from_center_size(rect.center(), egui::vec2(18.0, 18.0)),
        icon,
        fg,
        1.75,
    );
    if resp.has_focus() {
        widgets::paint_focus_ring(ui.painter(), rect, theme::R_MD, p);
    }
    widgets::tooltip_or_disabled(ui, &resp, disabled.is_none(), tip, disabled.unwrap_or(""));
    (disabled.is_none() && resp.clicked(), rect)
}

/// 胶囊内 1px 竖分隔线：左右各 5 内缩、线长 18；颜色用玻璃描边（`glass_stroke`）。
/// macOS 顶栏没有分隔线（只有菜单按钮），故仅在非 macOS 编译。
#[cfg(not(target_os = "macos"))]
fn bar_divider(ui: &mut Ui, p: &theme::Palette) {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(BAR_DIVIDER_MARGIN * 2.0 + 1.0, MENU_BTN), Sense::hover());
    let cy = rect.center().y;
    ui.painter().vline(
        rect.center().x,
        egui::Rangef::new(cy - BAR_DIVIDER_H / 2.0, cy + BAR_DIVIDER_H / 2.0),
        Stroke::new(1.0_f32, p.glass_stroke),
    );
}

/// 进入全屏：关掉下拉面板（全屏没有菜单入口）并请求视口全屏。退出走 HUD / Esc / F11。
/// 仅 Windows 顶栏有全屏按钮；macOS 走窗口绿色按钮 / F11 / 面板开关，不在编译面内。
#[cfg(not(target_os = "macos"))]
fn enter_fullscreen(ctx: &egui::Context, v: &mut RemoteView) {
    v.panel = None;
    v.panel_anim = None;
    v.panel_right_inset = None;
    v.fullscreen = true;
    v.fullscreen_hint_at = Some(Instant::now());
    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
}

/// 延迟读数格式（HUD 用）：`—`（未知）/ `{ms} ms`（< 10 s）/ `{s} s`（≥ 10 s，避免过长）。
#[must_use]
pub(crate) fn format_latency_text(ms: Option<u32>) -> String {
    match ms {
        None => UNKNOWN.to_owned(),
        Some(ms) if ms < 10_000 => format!("{ms} ms"),
        Some(ms) => format!("{:.0} s", f64::from(ms) / 1000.0),
    }
}

/// 指针是否想让全屏 HUD 展开成小胶囊（纯函数，便于单测）：
/// 指针位于屏幕上缘中部热区（`y ≤ 顶 + 8`、`|x − 中线| ≤ 180`）或停在胶囊矩形内（保持展开）。
#[must_use]
fn fullscreen_hud_wants_expand(pointer: Option<egui::Pos2>, screen: Rect, pill_rect: Rect) -> bool {
    let Some(pos) = pointer else {
        return false;
    };
    let in_hot =
        pos.y <= screen.top() + HUD_HOT_TOP && (pos.x - screen.center().x).abs() <= HUD_HOT_HALF_W;
    in_hot || pill_rect.contains(pos)
}

/// 全屏 HUD（A 方案）：屏幕上缘正中一条 **36×4 细拉手**；鼠标移到顶部热区或停在拉手上时向下
/// 滑出一枚小胶囊（`18 ms │ ⤢ 退出全屏`），移开自动收起成拉手。点击拉手或胶囊直接退出全屏。
///
/// 布局：`Area` 锚 `CENTER_TOP`；命中矩形随动画在 56×14（拉手）与 `胶囊宽 × 30`（展开）之间
/// 插值——平时只占屏幕顶端极小一块、不挡远端操作。胶囊从屏幕上缘滑下（y = 2 − (H+2)·(1−eased)，
/// 160ms cubic-out），拉手随之淡出；延迟用等宽固定格宽（`9999 ms` 最宽），位数变化不抖。
#[expect(
    clippy::too_many_lines,
    reason = "拉手 / 胶囊 / 命中矩形共用一个 Area 与一套动画进度；拆开只会把 rect 与 eased 反复传递"
)]
fn fullscreen_hud(
    ctx: &egui::Context,
    session: &dyn SessionBackend,
    state: &RemoteUiState,
    p: &theme::Palette,
) {
    let screen = ctx.screen_rect();
    let latency_text = format_latency_text(state.latency_ms);
    let latency_font = theme::font_num();
    let exit_font = FontId::new(12.0, egui::FontFamily::Proportional);
    // 先量内容宽（不依赖当前帧的 Area）：延迟固定格宽 + 8 + divider 1 + 8 + icon 12 + 4 + 文字 + 左右 12。
    let latency_w = ["9999 ms", "—"]
        .into_iter()
        .map(|sample| {
            ctx.fonts(|fonts| {
                fonts
                    .layout_no_wrap(sample.to_owned(), latency_font.clone(), Color32::WHITE)
                    .size()
                    .x
            })
        })
        .fold(0.0_f32, f32::max);
    let exit_w = ctx.fonts(|fonts| {
        fonts
            .layout_no_wrap("退出全屏".to_owned(), exit_font.clone(), Color32::WHITE)
            .size()
            .x
    });
    let pill_w = (latency_w + 8.0 + 1.0 + 8.0 + 12.0 + 4.0 + exit_w + 24.0).ceil();
    let pill_rect = Rect::from_min_size(
        egui::pos2(
            screen.center().x - pill_w * 0.5,
            screen.top() + HUD_PILL_TOP,
        ),
        egui::vec2(pill_w, HUD_PILL_H),
    );
    let pointer = ctx.input(|i| i.pointer.hover_pos());
    let want = fullscreen_hud_wants_expand(pointer, screen, pill_rect);
    let t = ctx.animate_bool_with_time(
        sid(session.id(), "session_fullscreen_hud_open"),
        want,
        motion::dur::EXPAND,
    );
    let eased = motion::Curve::CubicOut.apply(t);
    let hit_w = HUD_HIT_W_COLLAPSED + (pill_w - HUD_HIT_W_COLLAPSED) * eased;
    let hit_h = HUD_HIT_H_COLLAPSED + (HUD_HIT_H_EXPANDED - HUD_HIT_H_COLLAPSED) * eased;

    let mut exit = false;
    egui::Area::new(sid(session.id(), "session_fullscreen_hud"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 0.0))
        .constrain(false)
        .show(ctx, |ui| {
            let (hit_rect, resp) = ui.allocate_exact_size(egui::vec2(hit_w, hit_h), Sense::click());
            let cx = hit_rect.center().x;
            let top = hit_rect.top();
            let painter = ui.painter().clone();
            // 拉手：未展开时的常驻形态（36×4 圆角短横线），随展开淡出。
            if eased < 0.999 {
                let alpha = 1.0 - eased;
                let handle = Rect::from_center_size(
                    egui::pos2(cx, top + HUD_HANDLE_TOP + HUD_HANDLE_H * 0.5),
                    egui::vec2(HUD_HANDLE_W, HUD_HANDLE_H),
                );
                let handle_radius = CornerRadius::same(2);
                painter.rect_filled(handle, handle_radius, with_fade(p.glass_fill, alpha));
                painter.rect_stroke(
                    handle,
                    handle_radius,
                    Stroke::new(1.0_f32, with_fade(p.glass_stroke, alpha)),
                    egui::StrokeKind::Inside,
                );
            }
            // 落下的胶囊：从屏幕上缘滑下（eased = 0 时整体在屏幕外）；悬停泛一点蓝。
            if eased > 0.001 {
                let dy = -(HUD_PILL_H + HUD_PILL_TOP) * (1.0 - eased);
                let pill = pill_rect.translate(egui::vec2(0.0, dy));
                let hover_t = ui.ctx().animate_bool_with_time(
                    resp.id.with("pill_hover"),
                    resp.hovered(),
                    motion::dur::FAST,
                );
                let fill = motion::lerp_color(p.glass_fill, p.accent, 0.14 * hover_t);
                let radius = CornerRadius::same(HUD_PILL_RADIUS);
                painter.add(egui::Shape::Rect(theme::shadow_2(p).as_shape(pill, radius)));
                painter.rect_filled(pill, radius, fill);
                painter.rect_stroke(
                    pill,
                    radius,
                    Stroke::new(1.0_f32, p.glass_stroke),
                    egui::StrokeKind::Inside,
                );
                // 顶缘内高光（玻璃反光）：沿胶囊上缘内缩 14px 画 1px `glass_highlight`。
                painter.hline(
                    egui::Rangef::new(pill.left() + 14.0, pill.right() - 14.0),
                    pill.top() + 1.5,
                    Stroke::new(1.0_f32, p.glass_highlight),
                );
                let cy = pill.center().y;
                let mut x = pill.left() + 12.0;
                widgets::paint_text_vcentered(
                    &painter,
                    x,
                    cy,
                    &latency_text,
                    latency_font.clone(),
                    p.text_1,
                );
                x += latency_w + 8.0;
                painter.vline(
                    x,
                    egui::Rangef::new(cy - 6.0, cy + 6.0),
                    Stroke::new(1.0_f32, p.divider),
                );
                x += 1.0 + 8.0;
                icons::paint(
                    &painter,
                    Rect::from_min_size(egui::pos2(x, cy - 6.0), egui::vec2(12.0, 12.0)),
                    Icon::Fullscreen,
                    p.accent,
                    1.6,
                );
                x += 12.0 + 4.0;
                widgets::paint_text_vcentered(
                    &painter,
                    x,
                    cy,
                    "退出全屏",
                    exit_font.clone(),
                    p.accent,
                );
            }
            // 提示只在拉手态弹：胶囊展开时它自己写着「退出全屏」，不必再叠 tooltip。
            if eased < 0.5 {
                widgets::tooltip(ui, &resp, "点击退出全屏（F11 / Esc）");
            }
            if resp.hovered() || want {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if resp.clicked() {
                exit = true;
            }
        });
    if exit {
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        ctx.request_repaint();
    }
}

/// 全屏首次提示条（C 方案）：进入全屏后顶部居中出现 2.6s（末尾 0.4s 淡出）：
/// `[Fullscreen] 已进入全屏 · 点击顶部小条或按 Esc 退出`，位于小胶囊下方（y=40）。
///
/// `.interactable(false)`：纯提示，不拦截点击（点击穿透到远端 / HUD 命中区）；到点后清
/// `v.fullscreen_hint_at`，不常驻重绘。
fn fullscreen_hint(
    ctx: &egui::Context,
    session: &dyn SessionBackend,
    v: &mut RemoteView,
    p: &theme::Palette,
) {
    let Some(started) = v.fullscreen_hint_at else {
        return;
    };
    let elapsed = started.elapsed();
    if elapsed >= FULLSCREEN_TOAST_LIFETIME {
        v.fullscreen_hint_at = None;
        return;
    }
    let remaining = FULLSCREEN_TOAST_LIFETIME.saturating_sub(elapsed);
    let fade_from = FULLSCREEN_TOAST_LIFETIME.saturating_sub(FULLSCREEN_TOAST_FADE);
    let opacity = if elapsed <= fade_from {
        1.0
    } else {
        let span = FULLSCREEN_TOAST_FADE.as_secs_f32().max(1e-3);
        (1.0_f32 - (elapsed - fade_from).as_secs_f32() / span).clamp(0.0, 1.0)
    };
    // 展示期间 50ms 一帧推进淡出；到点前不额外唤醒。
    ctx.request_repaint_after(remaining.min(Duration::from_millis(50)));
    const TOAST_TEXT: &str = "已进入全屏 · 点击顶部小条或按 Esc 退出";
    let font = FontId::new(12.5, egui::FontFamily::Proportional);
    egui::Area::new(sid(session.id(), "session_fullscreen_toast"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 40.0))
        .constrain(false)
        .interactable(false)
        .show(ctx, |ui| {
            ui.multiply_opacity(opacity.max(0.001));
            let text_w = ui
                .painter()
                .layout_no_wrap(TOAST_TEXT.to_owned(), font.clone(), p.text_1)
                .size()
                .x;
            let icon_w = 14.0;
            let gap = 6.0;
            let pad_x = 14.0;
            let width = pad_x * 2.0 + icon_w + gap + text_w;
            let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 28.0), Sense::hover());
            let radius = CornerRadius::same(14);
            ui.painter()
                .add(egui::Shape::Rect(theme::shadow_2(p).as_shape(rect, radius)));
            ui.painter().rect_filled(rect, radius, p.glass_fill);
            ui.painter().rect_stroke(
                rect,
                radius,
                Stroke::new(1.0_f32, p.glass_stroke),
                egui::StrokeKind::Inside,
            );
            let cy = rect.center().y;
            let mut x = rect.left() + pad_x;
            icons::paint(
                ui.painter(),
                Rect::from_min_size(egui::pos2(x, cy - 7.0), egui::vec2(14.0, 14.0)),
                Icon::Fullscreen,
                p.text_2,
                1.6,
            );
            x += icon_w + gap;
            widgets::paint_text_vcentered(ui.painter(), x, cy, TOAST_TEXT, font, p.text_1);
        });
}

// ── 顶部菜单下拉面板（v5 玻璃浮层） ─────────────────────────────────────────────

/// 顶栏菜单的下拉面板：宽 **382 固定**、顶 = 顶栏底 54、**右缘贴近触发它的菜单按钮**
/// （`panel_right_inset` 记录按钮右缘到窗口右缘的距离，夹在 [12, W−382−12]）；r24、
/// `glass_panel` 高不透明玻璃底、1px `glass_stroke`、`shadow_3`、padding 18
/// （`theme::panel_frame`）；内容 > 420 高滚动（6px 浮条）。
///
/// 入场 160ms：自 -8px 上移 + fade（[`PANEL_ENTER`]）；换栏直切也重新起表。关闭路径：
/// 再点同一菜单 / 点面板外（[`panel_click_inside`]）/ `Esc`（`handle_shortcuts` 里先于全屏）。
/// 点面板外时不算点在面板、打开的下拉弹层或顶栏（标签 / 菜单）上——那些是面板自己的地盘。
fn control_panel(
    ctx: &egui::Context,
    v: &mut RemoteView,
    session: &dyn SessionBackend,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
) {
    let Some(kind) = v.panel else {
        v.panel_rect = None;
        v.panel_anim = None;
        return;
    };
    if v.panel_anim.map(|(k, _)| k) != Some(kind) {
        v.panel_anim = Some((kind, Instant::now()));
    }
    let elapsed = v.panel_anim.map_or(PANEL_ENTER, |(_, at)| at.elapsed());
    let t = (elapsed.as_secs_f32() / PANEL_ENTER.as_secs_f32()).clamp(0.0, 1.0);
    let eased = motion::Curve::CubicOut.apply(t);
    if t < 1.0 {
        ctx.request_repaint_after(Duration::from_millis(16));
    }
    let dy = -PANEL_SLIDE_PX * (1.0 - eased);
    // 内容区上限 420；同时受窗口剩余高度约束（最小 640×480 时别把面板伸出窗底）。
    let body_max =
        (ctx.screen_rect().height() - PANEL_TOP - 12.0 - 32.0).clamp(160.0, PANEL_MAX_BODY_HEIGHT);
    // 面板右缘贴着触发按钮（像浏览器工具栏菜单），并夹在窗口左右各 12px 边距内。
    let screen_w = ctx.screen_rect().width();
    let max_inset = (screen_w - PANEL_WIDTH - PANEL_EDGE_MARGIN).max(PANEL_EDGE_MARGIN);
    let right_inset = v
        .panel_right_inset
        .unwrap_or(PANEL_DEFAULT_RIGHT_INSET)
        .clamp(PANEL_EDGE_MARGIN, max_inset);
    let area = egui::Area::new(sid(session.id(), "session_control_panel"))
        .order(egui::Order::Foreground)
        .movable(false)
        .anchor(
            egui::Align2::RIGHT_TOP,
            egui::vec2(-right_inset, PANEL_TOP + dy),
        )
        .show(ctx, |ui| {
            // egui 的 Area 自动尺寸会把**上一帧的内容尺寸**当作本帧 `Ui::max_rect` 的可用
            // 空间：面板首次出现用默认 600×400，切到内容矮的栏后下一栏的可用高度又被
            // 锁在上一栏的高度，ScrollArea 只能截断/滚动（同一栏一会儿 400 高、一会儿
            // 只剩标题+一行，切换栏目看起来像「点了没反应」）。所以每帧把宽高重置为确定
            // 值：宽 = 面板宽，高上限 = 正文最大高 + panel_frame 上下 margin，实际高度
            // 再按本栏内容自然收缩（≤ 上限，超出才滚动）。
            ui.set_width(PANEL_WIDTH);
            ui.set_max_height(body_max + PANEL_VMARGIN);
            // 入场 fade（0 → 1）；不给 0 是为了首帧仍参与命中与布局。
            ui.multiply_opacity(eased.max(0.001));
            theme::panel_frame(ui.style()).show(ui, |ui| {
                ui.set_width(PANEL_WIDTH - 36.0);
                // padding 16 正好容纳借位的 8px 悬浮条（不压内容宽 → 画质卡 158×2 + gap 8 不折行）。
                widgets::scroll_area_with(
                    ui,
                    "session_panel_scroll",
                    widgets::ScrollAreaOpts {
                        max_height: Some(body_max),
                        fit: widgets::ScrollFit::Bleed,
                        shrink_to_content: true,
                        stick_to_bottom: false,
                    },
                    |ui| panel_body(ui, v, session, sessions, state, active, kind),
                );
            });
        });
    let panel_rect = area.response.rect;
    v.panel_rect = Some(panel_rect);
    let popup = widgets::open_select_popup_rect(ctx);
    let pressed = ctx.input(|i| i.pointer.any_pressed());
    let pos = ctx.input(|i| i.pointer.interact_pos());
    if pressed && pos.is_some_and(|pos| !panel_click_inside(v, pos, panel_rect, popup)) {
        v.panel = None;
        v.panel_anim = None;
        v.panel_right_inset = None;
        v.panel_rect = None;
        ctx.request_repaint();
    }
}

/// 指针是否落在「面板自己的地盘」上（面板 / 打开的下拉弹层 / 顶栏）——
/// 点这些地方不算「点面板外」；点空白画面才关。
fn panel_click_inside(
    v: &RemoteView,
    pos: egui::Pos2,
    panel_rect: egui::Rect,
    popup: Option<egui::Rect>,
) -> bool {
    panel_rect.contains(pos)
        || popup.is_some_and(|rect| rect.contains(pos))
        || v.tab_strip_rect.is_some_and(|rect| rect.contains(pos))
}

/// 面板内容分派（六个栏目，**没有「更多」**）。
fn panel_body(
    ui: &mut Ui,
    v: &mut RemoteView,
    session: &dyn SessionBackend,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
    kind: ControlPanelKind,
) {
    match kind {
        ControlPanelKind::Display => panel_display(ui, v, session),
        ControlPanelKind::Quality => panel_quality(ui, v, session),
        ControlPanelKind::Window => panel_window(ui, v, session, sessions),
        ControlPanelKind::Sound => panel_sound(ui, v, session, state),
        ControlPanelKind::Interact => panel_interact(ui, v, session, sessions, state, active),
        ControlPanelKind::Tools => panel_tools(ui, v, session, state),
    }
}

/// 面板分组标题（v5）：14 Semibold `text_1`；上 12（首组 0）、下 10。
fn panel_group_title(ui: &mut Ui, title: &str, first: bool) {
    panel_group_title_meta(ui, title, None, first);
}

/// 面板分组标题 + 右侧当前值摘要（v5 画质面板：`均衡 · 6 Mbps · 30 fps`）。
fn panel_group_title_meta(ui: &mut Ui, title: &str, meta: Option<&str>, first: bool) {
    let p = theme::palette(ui.style());
    if !first {
        ui.add_space(12.0);
    }
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 20.0), Sense::hover());
    let cy = rect.center().y;
    widgets::paint_text_vcentered(
        ui.painter(),
        rect.left(),
        cy,
        title,
        icons::heading_font(14.0),
        p.text_1,
    );
    if let Some(meta) = meta {
        ui.painter().text(
            egui::pos2(rect.right(), cy),
            egui::Align2::RIGHT_CENTER,
            meta,
            theme::font_num_s(),
            p.text_2,
        );
    }
    ui.add_space(10.0);
}

/// 画质预设的副行文案（`6 Mbps · 30 fps`；原生 = `最高码率 · 60 fps`）：票券副行与面板
/// 标题摘要共用同一份口径（文案取自 `QualityPreset::options()`，不新造数字）。
fn quality_meta(preset: QualityPreset, frame_rate: u8) -> String {
    let opts = preset.options();
    let bitrate = if preset == QualityPreset::Native {
        "最高码率".to_owned()
    } else if opts.target_bitrate_kbps >= 1000 {
        format!("{} Mbps", opts.target_bitrate_kbps / 1000)
    } else {
        format!("{} kbps", opts.target_bitrate_kbps)
    };
    format!("{bitrate} · {frame_rate} fps")
}

/// 面板卡底 caption：12 `text_3`，上 8。
fn panel_caption(ui: &mut Ui, text: &str) {
    let p = theme::palette(ui.style());
    ui.add_space(8.0);
    ui.add(egui::Label::new(RichText::new(text).size(12.0).color(p.text_3)).wrap());
}

/// 面板内说明行（非控件；12 `text_3`，行高 16 起）。
fn panel_note(ui: &mut Ui, text: &str) {
    let p = theme::palette(ui.style());
    ui.add(egui::Label::new(RichText::new(text).size(12.0).color(p.text_3)).wrap());
}

/// 面板内 warn 说明行（环境变量强制关闭等；12 `warn`）。
fn panel_warn_note(ui: &mut Ui, text: &str) {
    let p = theme::palette(ui.style());
    ui.add(egui::Label::new(RichText::new(text).size(12.0).color(p.warn)).wrap());
}

/// 面板内分隔线：上下各 12（01 §6.23）。
fn panel_divider(ui: &mut Ui) {
    ui.add_space(12.0);
    widgets::divider(ui);
    ui.add_space(12.0);
}

/// 面板里的行式动作钮（左对齐、单独一行）；禁用时按钮走 `disabled` 色并配原因 tooltip。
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
        let resp = ui
            .add_enabled_ui(enabled, |ui| {
                widgets::button_sized(ui, label, icon, kind, 32.0, 13.0)
            })
            .inner;
        widgets::tooltip_or_disabled(ui, &resp, enabled, tip, disabled_tip);
        if enabled && resp.clicked() {
            clicked = true;
        }
    });
    clicked
}

// ── A. 显示屏 ────────────────────────────────────────────────────────────────

/// 「显示屏」面板（02 §4.5 A）：显示器行式单选（行高 40）+ 卡底说明；切屏立即
/// `set_selected_display`（不中断会话）。
fn panel_display(ui: &mut Ui, v: &mut RemoteView, session: &dyn SessionBackend) {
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
        if display_radio_row(ui, display, current == Some(display.id), &p) {
            pick = Some(display.id);
        }
    }
    if let Some(id) = pick {
        v.set_selected_display(id, session);
    }
    panel_caption(ui, "切换显示器只改变本端显示哪块屏幕，不改变分辨率与码率。");
}

/// 显示器单选行（高 40）：圆点 18 + 名称 13.5 + 分辨率 `NumS` 12 `text_3` 右对齐。
fn display_radio_row(
    ui: &mut Ui,
    display: &rust_tunnel_remote::DisplayInfo,
    selected: bool,
    p: &theme::Palette,
) -> bool {
    let width = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 40.0), Sense::click());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(8), p.hover);
    }
    let cy = rect.center().y;
    let ring = egui::pos2(rect.left() + 8.0 + 9.0, cy);
    let ring_color = if selected { p.accent } else { p.border_strong };
    ui.painter()
        .circle_stroke(ring, 9.0, Stroke::new(1.5_f32, ring_color));
    if selected {
        ui.painter().circle_filled(ring, 4.5, p.accent);
    }
    let name_color = if selected { p.text_1 } else { p.text_2 };
    ui.painter().text(
        egui::pos2(rect.left() + 8.0 + 18.0 + 10.0, cy),
        egui::Align2::LEFT_CENTER,
        display.name.as_str(),
        FontId::new(13.5, egui::FontFamily::Proportional),
        name_color,
    );
    ui.painter().text(
        egui::pos2(rect.right() - 8.0, cy),
        egui::Align2::RIGHT_CENTER,
        format!("{}×{}", display.width, display.height),
        theme::font_num_s(),
        p.text_3,
    );
    if resp.has_focus() {
        widgets::paint_focus_ring(ui.painter(), rect, 8, p);
    }
    resp.clicked()
}

// ── B. 画质 ──────────────────────────────────────────────────────────────────

/// 「画质」面板（02 §4.5 B）：2×2 预设小卡 + 帧率上限 + H.265 / 4:4:4 两个下次连接生效的开关。
fn panel_quality(ui: &mut Ui, v: &mut RemoteView, session: &dyn SessionBackend) {
    let p = theme::palette(ui.style());
    let meta = format!(
        "{} · {}",
        v.quality.label(),
        quality_meta(v.quality, v.frame_rate())
    );
    panel_group_title_meta(ui, "画质", Some(&meta), true);
    let gap = 10.0;
    let card_w = ((ui.available_width() - gap) / 2.0).max(120.0);
    let presets = QualityPreset::all();
    let mut picked = None;
    for (row, chunk) in presets.chunks(2).enumerate() {
        if row > 0 {
            ui.add_space(gap);
        }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for preset in chunk {
                if quality_card(ui, *preset, card_w, v.quality == *preset, &p) {
                    picked = Some(*preset);
                }
            }
        });
    }
    if let Some(preset) = picked {
        v.set_quality(preset, session);
    }
    // 「原生」档的说明：控制端拿不到「对端是否允许原生」，所以不做禁用态，只在网格下说明。
    panel_caption(ui, "原生 = 不缩放，需要对方允许");
    if let Some(fps) = widgets::panel_custom_row(ui, "帧率上限", None, 104.0, |ui| {
        widgets::segmented_compact(ui, v.frame_rate(), &[(30u8, "30"), (60u8, "60")])
    }) {
        v.set_frame_rate(fps, session);
    }
    panel_divider(ui);
    // 控制端编码请求：只改**持久化镜像**，由父窗口的 `sync_display_prefs` 回写 gui.toml 并下发
    // 引擎；引擎只在**会话开始时**读取这两个请求，故只对下一次连接生效。
    let mut h265 = v.prefer_h265;
    if widgets::panel_switch_row(
        ui,
        "优先 H.265/HEVC",
        Some("双方硬件都支持时省 25–50% 码率；缺能力自动回退 H.264 → VP9"),
        &mut h265,
    ) {
        v.prefer_h265 = h265;
    }
    if crate::remote::h265_disabled_by_env() {
        panel_warn_note(ui, "（当前被环境变量 RUST_TUNNEL_DISABLE_H265 强制关闭）");
    }
    widgets::panel_switch_row(
        ui,
        "文字优先（4:4:4）",
        Some("请求对端用 4:4:4 编码（色度不子采样、文字彩边最少）；需对端允许且双方支持"),
        &mut v.prefer_444,
    );
    panel_caption(ui, "下次连接生效");
}

/// 画质预设票券（v5 浮光玻璃）：宽 = 面板内容半宽（≈168）、高 68、r16、padding 14/13。
///
/// - 未选中：`glass_plate` 底 + 1px `glass_plate_line` 边（hover 抬到 `glass_plate_hover`）；
/// - 选中：靛→紫渐变实底 + `accent_glow` 光晕 + 1px `glass_rim` 边；名称 14 Semibold
///   白字、副行 `NumS` 白 82%；右上 16 半透明玻璃圆 + 描边 + 白色 `Check` 10。
///
/// 副行文案取自 [`quality_meta`]（数据来自 `QualityPreset::options()`，不新造数字）：原生档
/// 写「最高码率」。
fn quality_card(
    ui: &mut Ui,
    preset: QualityPreset,
    width: f32,
    selected: bool,
    p: &theme::Palette,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 68.0), Sense::click());
    let radius = CornerRadius::same(theme::R_LG);
    if selected {
        ui.painter()
            .add(egui::Shape::Rect(theme::accent_shadow(p).as_shape(rect, radius)));
        if p.dark {
            // 深色：方案 A 稿的「半透明」品牌渐变（`rgba(99,102,241,.40) → rgba(167,139,250,.16)`）
            // 不能直接交给 egui 的 alpha 渐变——线性预乘会把低 alpha 亮蓝放大成实心亮块（实测
            // 渲染成 #5D7EFF 几乎不透明）。这里用面板块色 `glass_plate` 与强调色**预混成不透明色**，观感等价：
            // 卡片像透出深色玻璃底的淡靛→淡紫渐变。描边亮靛、勾选圆亮紫，均不透明。
            let grad_from = theme::mix_color(p.glass_plate, p.accent, 0.40);
            let grad_to = theme::mix_color(p.glass_plate, p.accent_to, 0.16);
            theme::brand_fill(
                ui.painter(),
                rect,
                f32::from(theme::R_LG),
                grad_from,
                grad_to,
                None,
            );
            ui.painter().rect_stroke(
                rect,
                radius,
                Stroke::new(1.0_f32, theme::lerp_toward_white(p.accent, 0.25)),
                egui::StrokeKind::Inside,
            );
        } else {
            // 浅色：不透明品牌渐变（方案 A 稿 `#5A6BF2 → #7B6AF0`），描边透明，只留光晕。
            theme::brand_fill(
                ui.painter(),
                rect,
                f32::from(theme::R_LG),
                p.accent_fill,
                p.accent_to,
                None,
            );
        }
    } else {
        let fill = if resp.hovered() {
            p.glass_plate_hover
        } else {
            p.glass_plate
        };
        ui.painter().rect_filled(rect, radius, fill);
        ui.painter().rect_stroke(
            rect,
            radius,
            Stroke::new(1.0_f32, p.glass_plate_line),
            egui::StrokeKind::Inside,
        );
    }
    let name_color = if selected { p.on_accent } else { p.text_1 };
    ui.painter().text(
        egui::pos2(rect.left() + 14.0, rect.top() + 12.0),
        egui::Align2::LEFT_TOP,
        preset.label(),
        icons::heading_font(14.0),
        name_color,
    );
    let sub_color = if selected {
        with_fade(p.on_accent, 0.82)
    } else {
        p.text_2
    };
    ui.painter().text(
        egui::pos2(rect.left() + 14.0, rect.bottom() - 12.0),
        egui::Align2::LEFT_BOTTOM,
        quality_meta(preset, preset.options().max_fps),
        theme::font_num_s(),
        sub_color,
    );
    if selected {
        // 右上 18 实心勾选圆（方案 A 稿 `.a-check`：距右 10、距顶 10，亮紫蓝实心 + 白勾 +
        // 品牌投影）。旧版「白 22% 圆 + 白勾」在浅/深两种底上都几乎看不见勾，改成实心。
        let center = egui::pos2(rect.right() - 19.0, rect.top() + 19.0);
        let badge = Rect::from_center_size(center, egui::vec2(18.0, 18.0));
        let badge_shadow = if p.dark {
            egui::Shadow {
                offset: [0, 2],
                blur: 8,
                spread: 0,
                color: p.accent_glow,
            }
        } else {
            egui::Shadow {
                offset: [0, 2],
                blur: 6,
                spread: 0,
                color: with_fade(p.accent_fill, 0.16),
            }
        };
        ui.painter()
            .add(badge_shadow.as_shape(badge, CornerRadius::same(9)));
        ui.painter()
            .circle_filled(center, 9.0, theme::lerp_toward_white(p.accent_to, 0.28));
        icons::paint(
            ui.painter(),
            Rect::from_center_size(badge.center(), egui::vec2(11.0, 11.0)),
            Icon::Check,
            p.on_accent,
            2.0,
        );
    }
    if resp.has_focus() {
        widgets::paint_focus_ring(ui.painter(), rect, theme::R_LG, p);
    }
    resp.clicked()
}

// ── C. 窗口 ──────────────────────────────────────────────────────────────────

/// 「窗口」面板：尺寸 / 缩放 / 放大增强与算法 / 锐化强度 / 全屏 / 隐藏此窗口。
/// 两处禁用联动：算法与锐化随「放大时增强」（关着时选了也不生效）。
#[expect(
    clippy::too_many_lines,
    reason = "七项都读写同一组 RemoteView 字段，按项拆函数只会把 v/session 反复传一遍"
)]
fn panel_window(
    ui: &mut Ui,
    v: &mut RemoteView,
    session: &dyn SessionBackend,
    sessions: &Arc<SessionViews>,
) {
    panel_group_title(ui, "窗口", true);
    let sizes: Vec<_> = WindowSize::ALL.iter().map(|s| (*s, s.label())).collect();
    if let Some(picked) = widgets::panel_select_row(
        ui,
        "窗口尺寸",
        None,
        v.window_size,
        &sizes,
        128.0,
        true,
        "选择窗口尺寸档；自适应 = 按远端分辨率决定初始窗口大小",
        "",
    ) {
        // 改档即重算内尺寸并锁死（`size_initialized`），并告诉单窗口收编（它缓存了初始
        // 尺寸，不置位的话下一次 `show` 仍用旧值，档位看起来改了却没反应）。
        v.window_size = picked;
        let monitor = ui.ctx().input(|i| i.viewport().monitor_size);
        v.inner_size = v.desired_inner(monitor, ui.ctx().pixels_per_point());
        v.size_initialized = true;
        v.window_resize_requested = true;
    }
    let scales: Vec<_> = ViewScale::ALL.iter().map(|s| (*s, s.label())).collect();
    let hint = match v.scale {
        ViewScale::Fit => "等比铺满窗口（可放大可缩小）",
        ViewScale::FitNoUpscale => "只缩不放：窗口更大时按 1:1 居中留白",
        _ => "按物理像素，100% = 不缩放；超出窗口时中键拖拽平移",
    };
    if let Some(picked) = widgets::panel_select_row(
        ui,
        "缩放档",
        Some(hint),
        v.scale,
        &scales,
        128.0,
        true,
        "选择画面缩放档",
        "",
    ) {
        v.scale = picked;
    }
    // 放大增强：只影响本机 GPU 上屏，1:1 与缩小时着色器自动不生效。
    widgets::panel_switch_row(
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
    if let Some(mode) = widgets::panel_select_row(
        ui,
        "放大算法",
        None,
        v.upscale_mode,
        &modes,
        128.0,
        v.sharpen,
        "选择放大增强算法（只在放大时生效）",
        "需先开启「放大时增强」",
    ) {
        v.upscale_mode = mode;
    }
    // 锐化强度：关闭时禁用但**保留数值**（下次打开不用重调）。
    let mut strength = v.sharpen_strength;
    if widgets::panel_slider_row(
        ui,
        "锐化强度",
        Some("默认 42%；过高会让文字出现描边感"),
        &mut strength,
        0..=100,
        "%",
        v.sharpen,
        "锐化强度（百分比）",
        "需先开启「放大时增强」",
    ) {
        v.sharpen_strength = strength;
    }
    panel_divider(ui);
    // 全屏：与顶栏全屏按钮（Windows）/ 窗口绿色按钮（macOS）等价；全屏时 chrome 隐藏、顶部倒梯形 HUD 点一下退出。
    let mut fullscreen = v.fullscreen;
    if widgets::panel_switch_row(
        ui,
        "全屏",
        Some("F11 切换；全屏时 Esc 退出，或点顶部倒梯形 HUD 退出"),
        &mut fullscreen,
    ) {
        v.fullscreen = fullscreen;
        if fullscreen {
            v.panel = None;
            v.panel_anim = None;
            v.panel_right_inset = None;
            v.fullscreen_hint_at = Some(Instant::now());
        } else {
            v.fullscreen_hint_at = None;
        }
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::Fullscreen(fullscreen));
    }
    ui.add_space(8.0);
    if panel_action_row(
        ui,
        "隐藏此窗口",
        Some(Icon::ChevronDown),
        widgets::ButtonKind::Secondary,
        true,
        "隐藏窗口但保留会话；可在主窗口「远程」页的会话条召回",
        "",
    ) {
        hide_window(ui.ctx(), v, session, sessions);
    }
}

// ── D. 声音 ──────────────────────────────────────────────────────────────────

/// 「声音」面板（02 §4.5 D）：转发开关（`!audio_available` 禁用 + 原因）+ 条件状态行 +
/// 播放音量滑块。
fn panel_sound(ui: &mut Ui, v: &mut RemoteView, session: &dyn SessionBackend, state: &RemoteUiState) {
    panel_group_title(ui, "声音", true);
    let available = state.audio_available;
    let reason = state
        .audio_reason
        .as_deref()
        .unwrap_or("本机或对端没有音频能力");
    let mut enabled = v.audio_enabled;
    let changed = ui
        .add_enabled_ui(available, |ui| {
            widgets::panel_switch_row(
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
    if widgets::panel_slider_row(
        ui,
        "播放音量",
        None,
        &mut volume,
        0..=100,
        "%",
        true,
        "本机播放音量，不改变对端采集；静音请关「声音转发」",
        "",
    ) {
        v.audio_volume = volume;
        session.set_audio_volume(u32::from(volume));
    }
}

// ── E. 交互 ──────────────────────────────────────────────────────────────────

/// 「交互」面板（02 §4.5 E）：剪贴板自动同步 / 独占键盘 / 锁屏远端（仅完全控制）/
/// 请求控制（仅仅观看出现）。仅文件模式只留「剪贴板自动同步」（02 §4.3 矩阵）。
fn panel_interact(
    ui: &mut Ui,
    v: &mut RemoteView,
    session: &dyn SessionBackend,
    sessions: &Arc<SessionViews>,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
) {
    panel_group_title(ui, "交互", true);
    // 关同步就丢弃去重基线：下次开启会以当时的剪贴板重新开始，而不是补发关闭期间积压的变化。
    if widgets::panel_switch_row(ui, "剪贴板自动同步", None, &mut v.clipboard_sync_enabled)
        && !v.clipboard_sync_enabled
    {
        v.clipboard_sync = None;
    }
    if active.mode == RemoteMode::FileTransfer {
        return;
    }
    widgets::panel_switch_row(
        ui,
        "独占键盘",
        Some("键盘事件全部发给远端；Ctrl/Cmd+Alt+Shift+K 退出"),
        &mut v.exclusive_keyboard,
    );
    panel_divider(ui);
    // 锁屏只在「完全控制」模式可用：仅观看 / 仅文件传输不该改变远端机器状态。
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

// ── F. 工具 ──────────────────────────────────────────────────────────────────

/// 「工具」面板（02 §4.5 F）：侧栏 / 统计角标 / 详细统计（随角标禁用）/ 测延迟 / 重试 P2P
/// （仅中继出现）。
fn panel_tools(ui: &mut Ui, v: &mut RemoteView, session: &dyn SessionBackend, state: &RemoteUiState) {
    panel_group_title(ui, "工具", true);
    widgets::panel_switch_row(ui, "文件与剪贴板侧栏", None, &mut v.side_panel_open);
    widgets::panel_switch_row(
        ui,
        "统计角标",
        Some("在画面左下角常显延迟 / fps / 码率"),
        &mut v.stats_overlay,
    );
    // 详细统计：角标关着时禁用（避免「勾了但看不到」）。
    let overlay_on = v.stats_overlay;
    let detail_note = if overlay_on {
        "三组指标：链路 / 被控端 / 画面"
    } else {
        "先开启统计角标"
    };
    let mut detail = v.stats_detail;
    let changed = ui
        .add_enabled_ui(overlay_on, |ui| {
            widgets::panel_switch_row(ui, "详细统计", Some(detail_note), &mut detail)
        })
        .inner;
    if changed {
        v.stats_detail = detail;
    }
    panel_divider(ui);
    // 测延迟：点击后 1.2s 内按钮文字显示「已发送」（延迟读数在标签 / 全屏 HUD / 角标更新）。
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
            Some(Icon::Link),
            widgets::ButtonKind::Link,
            true,
            "立即尝试把会话升级到 P2P（当前走中继；失败不影响会话）",
            "",
        )
    {
        session.trigger_migration();
    }
    panel_divider(ui);
    // 断开本次会话（破坏性动作放最后、Danger 色；与标签页上的 ✕ 同一语义，给不习惯点标签 ✕
    // 的用户一个明确的文字入口）。
    if panel_action_row(
        ui,
        "断开此会话",
        Some(Icon::Logout),
        widgets::ButtonKind::Danger,
        true,
        "结束本次远程会话（不影响其它会话；等同标签页上的 ✕）",
        "",
    ) {
        session.abort();
    }
}

/// 「请求控制」：从仅观看升级为完全控制（对同一对端重新发起连接请求）。
///
/// 目标 client_name 从在线客户端列表按展示名反查（`active.peer_name` 是展示名）；列表里
/// 找不到（对端刚离线 / 展示名变了）时用展示名兜底。先 `release_input` 再中断当前只读会话，
/// 并把重连目标更新成 Control——新会话若再断线，自动重连才会按完全控制重试。
fn request_control(
    v: &mut RemoteView,
    session: &dyn SessionBackend,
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

// ── 模态 / 重连条 / 首次提示 ──────────────────────────────────────────────────

/// 锁屏二次确认弹层：面板里的锁屏动作只置 `confirm_lock`，由这里向用户确认后才真正下发。
///
/// 用 `widgets::modal_scaffold`（v2 §6.15：scrim + r20 卡 + shadow_3 + 180ms 入场）与下拉面板
/// 同一套门控：模态期间 `capture_input` 直接返回（点击/按键不注入远端），`should_close()`
/// 消费 Esc（`handle_shortcuts` 在 `confirm_lock` 时不做任何事），`update_toolbar_visibility`
/// 把弹层打开视为 `modal_open` 让顶栏保持可见。文案与行为一字不动。
fn lock_confirm_modal(ctx: &egui::Context, v: &mut RemoteView, session: &dyn SessionBackend) {
    if !v.confirm_lock {
        return;
    }
    let mut confirmed = false;
    let mut cancelled = false;
    let ((), should_close) =
        widgets::modal_scaffold(ctx, sid(session.id(), "session_lock_confirm"), 400.0, |ui| {
            let p = theme::palette(ui.style());
            ui.horizontal(|ui| {
                icons::icon(ui, Icon::Lock, 18.0, p.warn);
                ui.add_space(2.0);
                ui.label(
                    RichText::new("锁定远端屏幕？")
                        .font(icons::heading_font(18.0))
                        .color(p.text_1),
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
                    if widgets::button(ui, "取消", None, widgets::ButtonKind::Secondary).clicked()
                    {
                        cancelled = true;
                    }
                });
            });
        });
    if confirmed {
        session.lock_screen();
    }
    if confirmed || cancelled || should_close {
        v.confirm_lock = false;
    }
}

/// 重连条内容（外层 Frame 由调用方给：玻璃浮条 r18 高 36）：`Refresh` 16 `warn` 旋转 1.2s +
/// 文案 13 + Ghost「立即重试」（重连进行中才有按钮；「停止」保留取消自动重连的能力）。
fn reconnect_strip(ui: &mut Ui, v: &mut RemoteView, session: &dyn SessionBackend) {
    let Some(note) = v.reconnect_note.clone() else {
        return;
    };
    let p = theme::palette(ui.style());
    let phase = pulse_phase(ui.ctx(), 1.2);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        // Refresh 旋转：图标语料是固定路径无法旋转，这里用一段 270° 圆弧随相位转动。
        let (rect, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), Sense::hover());
        paint_arc(
            ui.painter(),
            rect.center(),
            6.0,
            phase * std::f32::consts::TAU,
            p.warn,
            1.6,
        );
        ui.label(RichText::new(note).size(13.0).color(p.text_1));
        if v.reconnect_active {
            let retry =
                widgets::button_sized(ui, "立即重试", None, widgets::ButtonKind::Ghost, 26.0, 12.5);
            widgets::tooltip(ui, &retry, "立刻发起下一次重连尝试");
            if retry.clicked() {
                if let Some(target) = v.reconnect.retry_now(Instant::now()) {
                    session.request_reconnect(&target.client_name, target.mode);
                }
            }
            let stop =
                widgets::button_sized(ui, "停止", None, widgets::ButtonKind::Ghost, 26.0, 12.5);
            widgets::tooltip(ui, &stop, "停止自动重连（会话不会恢复）");
            if stop.clicked() {
                v.reconnect.cancel();
                v.reconnect_note = None;
                v.reconnect_active = false;
            }
            // 圆弧转动期间排下一帧（只在重连条可见时，静止画面不产生无谓重绘）。
            ui.ctx().request_repaint_after(Duration::from_millis(16));
        }
    });
}

/// 一段圆弧（重连条的小旋转符）：`start` 为起始角（弧度），扫 270°。
fn paint_arc(
    painter: &egui::Painter,
    center: egui::Pos2,
    radius: f32,
    start: f32,
    color: Color32,
    width: f32,
) {
    let steps = 18;
    let sweep = std::f32::consts::TAU * 0.75;
    let points: Vec<egui::Pos2> = (0..=steps)
        .map(|i| {
            #[expect(clippy::cast_precision_loss, reason = "步号 0..=18 转 f32 是精确值")]
            let a = start + sweep * i as f32 / steps as f32;
            egui::pos2(center.x + radius * a.cos(), center.y + radius * a.sin())
        })
        .collect();
    painter.add(egui::Shape::line(points, Stroke::new(width, color)));
}

/// 首次会话操作提示浮层（v1 §10 #33 文案，一字不改）：底部居中距底 12、玻璃 r12、
/// icon 16 + 说明 12 `text_2` + `Sm`「知道了」；6s 自动消失（视为已读）、面板开 / 模态 /
/// 等待画面 / 首帧前不画。
///
/// 它是**可交互** `Area`（里面有按钮）：`capture_input` 用 `layer_id_at(pos) == 画面层`
/// 判定指针是否在画面上——点在提示上的按钮不会注入远端。
fn session_hint(
    ctx: &egui::Context,
    session: &dyn SessionBackend,
    v: &mut RemoteView,
    has_frame: bool,
) {
    if v.session_hint_dismissed || v.confirm_lock || v.panel.is_some() || !has_frame {
        return;
    }
    let Some(started) = v.hint_shown_at else {
        v.hint_shown_at = Some(Instant::now());
        return; // 首次记录起点，下一帧开始计时显示（避免与首帧的角标/面板同帧抢眼）
    };
    let elapsed = started.elapsed();
    if elapsed >= HINT_LIFETIME {
        // 6s 自然结束同样记为已读：用户已经看见过，不该每次开窗都再弹一次。
        v.session_hint_dismissed = true;
        v.hint_shown_at = None;
        return;
    }
    ctx.request_repaint_after(HINT_LIFETIME.saturating_sub(elapsed));
    let text = "点击画面可操作远端；右上角菜单可调画质 / 窗口 / 声音 / 交互；F11 全屏（顶部 HUD 点一下退出）；\
         点标签页 ✕ 断开该会话，Ctrl+Tab 切换标签。";
    let mut dismissed = false;
    egui::Area::new(sid(session.id(), "session_first_hint"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -12.0))
        .show(ctx, |ui| {
            let p = theme::palette(ui.style());
            egui::Frame::new()
                .fill(p.glass_fill)
                .stroke(Stroke::new(1.0_f32, p.glass_stroke))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(egui::Margin::symmetric(12, 10))
                .shadow(theme::shadow_2(&p))
                .show(ui, |ui| {
                    ui.set_max_width(560.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        icons::icon(ui, Icon::Info, 16.0, p.text_2);
                        ui.add(
                            egui::Label::new(RichText::new(text).size(12.0).color(p.text_2)).wrap(),
                        );
                        let know = widgets::button_sized(
                            ui,
                            "知道了",
                            None,
                            widgets::ButtonKind::Secondary,
                            26.0,
                            12.0,
                        );
                        if know.clicked() {
                            dismissed = true;
                        }
                    });
                });
        });
    if dismissed {
        v.session_hint_dismissed = true;
        v.hint_shown_at = None;
    }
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
// ── 等待 / 仅文件场景（02 §4.7） ──────────────────────────────────────────────

/// 等待阶段的场景图标（56×56 `surface_2` r16 盒内 28 图标）。
fn waiting_scene_icon(state: SessionState) -> Icon {
    match state {
        SessionState::Negotiating => Icon::Shield,
        SessionState::Connecting => Icon::Link,
        SessionState::Active => Icon::Monitor,
        SessionState::Ended => Icon::Clock,
    }
}

/// 居中块（`surface_2` r16 56×56 盒 + 28 图标 + 标题 14 Semibold + 说明 13 `text_2` max 320）。
///
/// 几何中心就是**画面区**（`ui.available_size()`）的中心——顶栏已是布局 chrome
/// （`TopBottomPanel` 先占位），`CentralPanel` 的可用区天然在它之下，不再需要手工加
/// `TOP_BAR_HEIGHT` 偏移（旧公式会把整块往下推半屏）。块顶至少留 24px 不贴边；
/// 等待阶段不画角标 / 提示条，但顶栏菜单仍在（允许先调画质再等首帧）。
fn centered_block(
    ui: &mut Ui,
    icon: Icon,
    title: &str,
    subtitle: &str,
    extra_h: f32,
    add: impl FnOnce(&mut Ui),
) {
    let p = theme::palette(ui.style());
    let size = ui.available_size();
    let approx_h = 56.0 + 12.0 + 20.0 + 6.0 + 40.0 + extra_h;
    let center_y = size.y * 0.5;
    let top = (center_y - approx_h * 0.5).max(24.0);
    ui.allocate_ui_with_layout(size, egui::Layout::top_down(egui::Align::Center), |ui| {
        ui.add_space(top);
        ui.vertical_centered(|ui| {
            let (icon_rect, _) = ui.allocate_exact_size(egui::vec2(56.0, 56.0), Sense::hover());
            ui.painter()
                .rect_filled(icon_rect, CornerRadius::same(16), p.surface_2);
            icons::paint(
                ui.painter(),
                Rect::from_center_size(icon_rect.center(), egui::vec2(28.0, 28.0)),
                icon,
                p.text_2,
                1.6,
            );
            ui.add_space(12.0);
            ui.label(
                RichText::new(title)
                    .font(icons::heading_font(14.0))
                    .color(p.text_1),
            );
            ui.add_space(6.0);
            centered_wrap(ui, subtitle, 13.0, p.text_2, 320.0);
            add(ui);
        });
    });
}

/// 居中的定宽折行文字（`max_w` 内换行，整块在 `vertical_centered` 里居中）。
fn centered_wrap(ui: &mut Ui, text: &str, size: f32, color: Color32, max_w: f32) {
    let galley = ui.painter().layout(
        text.to_owned(),
        FontId::new(size, egui::FontFamily::Proportional),
        color,
        max_w,
    );
    let (rect, _) = ui.allocate_exact_size(galley.size(), Sense::hover());
    ui.painter().galley(rect.min, galley, color);
}

/// 首帧到达前的等待画面：按会话阶段显示文案 + 取消连接（等待确认 / 建立通道 / 等待首帧）。
fn waiting_scene(
    ui: &mut Ui,
    v: &mut RemoteView,
    session: &dyn SessionBackend,
    active: &ActiveSessionInfo,
) {
    let copy = waiting_copy(active.state);
    let mut cancel = false;
    centered_block(
        ui,
        waiting_scene_icon(active.state),
        copy.title,
        copy.subtitle,
        if copy.cancellable { 44.0 } else { 0.0 },
        |ui| {
            if copy.cancellable {
                ui.add_space(14.0);
                if widgets::button_sized(
                    ui,
                    "取消连接",
                    Some(Icon::Close),
                    widgets::ButtonKind::Secondary,
                    32.0,
                    13.0,
                )
                .clicked()
                {
                    cancel = true;
                }
            }
        },
    );
    if cancel {
        v.release_input(session);
        session.abort();
    }
}

/// 「仅文件传输」会话的画面区：该模式不传画面，引导用户使用右侧文件面板。
fn file_transfer_scene(ui: &mut Ui, v: &mut RemoteView) {
    let mut open_panel = false;
    centered_block(
        ui,
        Icon::Download,
        "仅文件传输会话",
        "此模式不传输画面；请使用右侧文件面板上传、下载，或把本机文件拖入侧栏上传。",
        if v.side_panel_open { 0.0 } else { 44.0 },
        |ui| {
            if !v.side_panel_open {
                ui.add_space(10.0);
                if widgets::button_sized(
                    ui,
                    "打开文件面板",
                    Some(Icon::Download),
                    widgets::ButtonKind::Primary,
                    32.0,
                    13.0,
                )
                .clicked()
                {
                    open_panel = true;
                }
            }
        },
    );
    if open_panel {
        v.side_panel_open = true;
    }
}

// ── 统计角标（v5 浮光玻璃胶囊） ──────────────────────────────────────────────

/// 统计胶囊高度（40）与延迟迷你折线框宽（54）。
const STATS_CAPSULE_H: f32 = 40.0;
const STATS_SPARK_W: f32 = 54.0;

/// 统计角标：**左下 16/16** 的玻璃胶囊（`interactable(false)`，点击穿透到远端）。
///
/// # 为什么是 `Area` + `interactable(false)`
///
/// 角标盖在画面上，但用户的点击必须**落到远桌面**。[`RemoteView::capture_input`] 判定
/// 「指针是否在画面上」用的是 `ctx.layer_id_at(pos) == Some(画面面板层)`；egui 0.31 的
/// `Memory::layer_id_at` **只遍历 `AreaState::interactable` 为真的层**。`egui::Window` 永远
/// 是可交互层；`Area` 调 `.interactable(false)` 后被直接跳过 → 点击穿透到画面。**不要**在
/// 角标里放任何按钮 / 滚动控件——它们会把层重新变成可交互。
///
/// 简洁档（默认）是一枚 40 高胶囊：`● 18 ms ∿ 60 fps · 6.2 Mbps`（延迟折线取
/// [`RemoteView::latency_hist`]）；详细档仍是玻璃卡里的三组指标（[`stats_detail`]）。
fn stats_overlay(
    ctx: &egui::Context,
    session: &dyn SessionBackend,
    v: &RemoteView,
    active: &ActiveSessionInfo,
    state: &RemoteUiState,
) {
    let p = theme::palette(ctx.style().as_ref());
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(active.started_at_ms, |d| {
            u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
        });
    let secs = now_ms.saturating_sub(active.started_at_ms) / 1000;
    egui::Area::new(sid(session.id(), "session_stats_overlay"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::LEFT_BOTTOM, egui::vec2(16.0, -16.0))
        // 不参与贴边约束：内容比视口高时默认约束会把底边整体上推，盖到底部提示条上。
        .constrain(false)
        .interactable(false)
        .show(ctx, |ui| {
            if v.stats_detail {
                theme::stats_frame(ui.style()).show(ui, |ui| {
                    // 详细档：同样锚左下，宽卡（≤ 616，保证 640 最小窗里不顶到右边）。
                    let width = (ctx.screen_rect().width() - 48.0).clamp(280.0, 616.0);
                    stats_detail(ui, v, active, state, secs, width, &p);
                });
            } else {
                stats_capsule(ui, v, state, &p);
            }
        });
}

/// 简洁档：单行玻璃胶囊（高 40、r14、`glass_panel` 底 + 玻璃高光 + shadow_3）。
///
/// 从左到右：状态点 8（有延迟读数 = `ok`，否则 `disabled`）→ 延迟（`Num` 13 Semibold，
/// 固定格宽，位数变化不抖；按分档上色）→ 延迟迷你折线 54×18（`accent_to`，取最近 28 个样本）
/// → 帧率 `NumS` 12 → `·` → 收码率 `NumS` 12（无读数显示 `—`）。
fn stats_capsule(ui: &mut Ui, v: &RemoteView, state: &RemoteUiState, p: &theme::Palette) {
    let lat_font = theme::font_num();
    let num_font = theme::font_num_s();
    let latency_text = format_latency_text(state.latency_ms);
    let latency_w = ["9999 ms", "—"]
        .into_iter()
        .map(|sample| {
            ui.painter()
                .layout_no_wrap(sample.to_owned(), lat_font.clone(), Color32::WHITE)
                .size()
                .x
        })
        .fold(0.0_f32, f32::max);
    let fps_text = format!("{} fps", v.fps);
    let fps_w = ui
        .painter()
        .layout_no_wrap("120 fps".to_owned(), num_font.clone(), Color32::WHITE)
        .size()
        .x
        .max(
            ui.painter()
                .layout_no_wrap(fps_text.clone(), num_font.clone(), Color32::WHITE)
                .size()
                .x,
        );
    let kbps_text = state
        .recv_kbps
        .map_or_else(|| "—".to_owned(), format_kbps);
    let kbps_w = ui
        .painter()
        .layout_no_wrap("99.9 Mbps".to_owned(), num_font.clone(), Color32::WHITE)
        .size()
        .x
        .max(
            ui.painter()
                .layout_no_wrap(kbps_text.clone(), num_font.clone(), Color32::WHITE)
                .size()
                .x,
        );
    let pad_x = 14.0;
    let dot = 8.0;
    let gap = 10.0;
    let sep = 6.0;
    let width = pad_x * 2.0
        + dot
        + gap
        + latency_w
        + gap
        + STATS_SPARK_W
        + gap
        + fps_w
        + sep * 2.0
        + kbps_w;
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(width.ceil(), STATS_CAPSULE_H),
        Sense::hover(),
    );
    theme::paint_glass_capsule(ui.painter(), rect, 14, p.glass_panel, p);
    let cy = rect.center().y;
    let mut x = rect.left() + pad_x;
    let dot_color = if state.latency_ms.is_some() {
        p.ok
    } else {
        p.disabled
    };
    ui.painter().circle_filled(egui::pos2(x + 4.0, cy), 4.0, dot_color);
    x += dot + gap;
    let lat_color = state.latency_ms.map_or(p.disabled, latency_color);
    widgets::paint_text_vcentered(ui.painter(), x, cy, &latency_text, lat_font, lat_color);
    x += latency_w + gap;
    paint_latency_spark(
        ui.painter(),
        Rect::from_min_size(egui::pos2(x, cy - 9.0), egui::vec2(STATS_SPARK_W, 18.0)),
        &v.latency_hist,
        p,
    );
    x += STATS_SPARK_W + gap;
    widgets::paint_text_vcentered(ui.painter(), x, cy, &fps_text, num_font.clone(), p.text_2);
    x += fps_w + sep;
    ui.painter()
        .circle_filled(egui::pos2(x, cy), 1.5, with_fade(p.text_2, 0.55));
    x += sep;
    widgets::paint_text_vcentered(ui.painter(), x, cy, &kbps_text, num_font, p.text_2);
}

/// 延迟迷你折线：把样本按 min..max 归一（全相等时画中线），折线 `accent_to` 1.6px；
/// 少于 2 个样本时只画一条基线段（不伪造数据）。
#[expect(
    clippy::cast_precision_loss,
    reason = "样本下标 / 延迟毫秒都是小整数，转 f32 归一化折线坐标精度足够"
)]
fn paint_latency_spark(painter: &egui::Painter, rect: Rect, samples: &[u32], p: &theme::Palette) {
    let mid = rect.center().y;
    if samples.len() < 2 {
        painter.hline(
            rect.x_range(),
            mid,
            Stroke::new(1.2_f32, with_fade(p.accent_to, 0.35)),
        );
        return;
    }
    let mut lo = u32::MAX;
    let mut hi = 0_u32;
    for &sample in samples {
        lo = lo.min(sample);
        hi = hi.max(sample);
    }
    let span = hi.saturating_sub(lo);
    let last = (samples.len() - 1) as f32;
    let pts: Vec<egui::Pos2> = samples
        .iter()
        .enumerate()
        .map(|(i, &sample)| {
            let t = i as f32 / last;
            let level = if span == 0 {
                0.5
            } else {
                (sample - lo) as f32 / span as f32
            };
            egui::pos2(
                rect.left() + rect.width() * t,
                rect.bottom() - 2.0 - (rect.height() - 4.0) * level,
            )
        })
        .collect();
    painter.add(egui::Shape::line(pts, Stroke::new(1.6_f32, p.accent_to)));
}


/// 详细档：三组宽面板（链路 / 被控端 / 画面），每组一行 `pairs` 对「标签 + 值」。
fn stats_detail(
    ui: &mut Ui,
    v: &RemoteView,
    active: &ActiveSessionInfo,
    state: &RemoteUiState,
    secs: u64,
    width: f32,
    p: &theme::Palette,
) {
    let host = state.host.as_ref();
    let pairs = if width >= 540.0 { 2 } else { 1 };
    ui.set_width(width);
    ui.horizontal(|ui| {
        icons::icon(ui, Icon::Pulse, 13.0, p.accent);
        ui.add_space(4.0);
        ui.label(
            RichText::new("会话统计")
                .font(icons::heading_font(13.0))
                .color(p.text_1),
        );
        ui.add_space(4.0);
        widgets::badge(ui, "详细", widgets::Tone::Neutral, None);
        widgets::right_row_sized(ui, 18.0, |ui| {
            ui.label(
                RichText::new(format_duration(secs))
                    .size(11.0)
                    .color(p.text_2),
            );
        });
    });
    ui.add_space(6.0);
    detail_panel(ui, "链路", width, |ui| {
        kv_grid(
            ui,
            "session_stats_link",
            &link_rows(v, state, p, secs),
            pairs,
        );
    });
    detail_panel(ui, "被控端", width, |ui| {
        kv_grid(ui, "session_stats_host", &host_rows(host, p), pairs);
    });
    detail_panel(ui, "画面", width, |ui| {
        kv_grid(
            ui,
            "session_stats_local",
            &local_rows(v, active, state, p),
            pairs,
        );
    });
}
/// 画面区域：按缩放档位决定绘制尺寸。两个「适应窗口」档都等比适配可用区域
/// （`Fit` 铺满、`FitNoUpscale` 只缩不放）；固定档位用滚动区承载溢出，并支持中键拖拽平移。
fn scene(ui: &mut Ui, v: &mut RemoteView, session: &dyn SessionBackend, active: &ActiveSessionInfo) {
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
    session: &dyn SessionBackend,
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
            // 放大增强（FSR1 / CAS）与 NV12 路径同一口径：开关决定传 0 还是滑杆强度，
            // 算法与物理像素尺寸一并传给回调，由着色器按放大区间决定是否真正锐化。
            let sharpen = if v.sharpen {
                crate::remote::nv12_renderer::cas_sharpen_strength(v.sharpen_strength)
            } else {
                0.0
            };
            ui.painter().add(egui_wgpu::Callback::new_paint_callback(
                rect,
                ZeroCopyCallback::new(Arc::clone(frame), *target_format).with_sharpen(
                    sharpen,
                    v.upscale_mode == crate::prefs::UpscaleMode::Fsr,
                    physical_size(rect, ppp),
                ),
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
/// 详细档的一组面板：半透明浅底 + 细描边 + 左侧强调色竖条标题。
fn detail_panel(ui: &mut Ui, title: &str, width: f32, add: impl FnOnce(&mut Ui)) {
    let p = theme::palette(ui.style());
    let inner_w = width - 22.0;
    egui::Frame::new()
        .fill(Color32::from_rgba_unmultiplied(
            p.surface_2.r(),
            p.surface_2.g(),
            p.surface_2.b(),
            if p.dark { 110 } else { 120 },
        ))
        .stroke(egui::Stroke::new(1.0_f32, p.border))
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
                        .color(p.text_1),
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
                    ui.label(RichText::new(*label).size(11.0).color(p.text_2));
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
    let latency_color_value = state.latency_ms.map_or(p.disabled, latency_color);
    vec![
        (
            "延迟",
            opt_or_dash(state.latency_ms.map(|ms| format!("{ms} ms"))),
            latency_color_value,
        ),
        (
            "抖动",
            opt_or_dash(state.jitter_ms.map(|ms| format!("{ms} ms"))),
            p.text_1,
        ),
        (
            "路径",
            state.transport.map_or(UNKNOWN, transport_label).to_owned(),
            p.text_1,
        ),
        (
            "重传",
            transport_field(ts, |t| {
                format!("RTO {} · 快速 {}", t.rto, t.fast_retransmit)
            }),
            p.text_1,
        ),
        (
            "乱序",
            transport_field(ts, |t| t.out_of_order.to_string()),
            p.text_1,
        ),
        (
            "重复 / 窗口外",
            transport_field(ts, |t| format!("{} / {}", t.duplicate, t.out_of_window)),
            p.text_1,
        ),
        ("端到端（到达）", e2e_cell(state.e2e_ms), p.text_1),
        (
            "端到端（上屏）",
            opt_or_dash(screen_e2e_ms(v, state).map(|ms| format!("{ms} ms"))),
            p.text_1,
        ),
        (
            "收码率",
            opt_or_dash(state.recv_kbps.map(format_kbps)),
            p.text_1,
        ),
        (
            "收包",
            opt_or_dash(state.decode_packets.map(|n| format!("{n}/s"))),
            p.text_1,
        ),
        (
            "丢包",
            opt_or_dash(state.decode_dropped.map(|n| format!("{n}/s"))),
            p.text_1,
        ),
        (
            "补丁",
            opt_or_dash(state.decode_patches.map(|n| format!("{n}/s"))),
            p.text_1,
        ),
        ("关键帧请求", format!("{}/s", v.keyframe_rate), p.text_1),
        (
            "关键帧原因",
            keyframe_reason_summary(&state.keyframe_requests),
            p.text_1,
        ),
        ("输入", format!("{}/s", v.input_rate), p.text_1),
        (
            "解码积压",
            opt_or_dash(state.decode_backlog.map(|n| format!("{n} 帧"))),
            p.text_1,
        ),
        ("音频", audio_summary(state), p.text_1),
        ("时长", format_duration(secs), p.text_1),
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
    let text = p.text_1;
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
    let text = p.text_1;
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
    session: &dyn SessionBackend,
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
fn show_clipboard(ui: &mut Ui, v: &mut RemoteView, session: &dyn SessionBackend) {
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
    session: &dyn SessionBackend,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
) {
    ui.separator();

    // 拖入文件上传：仅当「仅文件传输」会话，或侧栏打开且指针位于侧栏内（控制会话里往画面上
    // 拖文件不该被当成上传）。`raw.dropped_files` 是每帧事件，同一帧只能由一个地方消费：
    // 侧栏被收起的「仅文件传输」会话由 `window_ui` 处理。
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
fn upload_dropped_files(ctx: &egui::Context, session: &dyn SessionBackend, remote_dir: &str) -> usize {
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
    //! 纯逻辑单测：全屏 HUD 倒梯形与读数格式、Esc 优先级、8 向缩放热区、页面/面板锚点格式化。
    //! 真实的 egui 布局（顶栏 40 + 画面起点、面板锚定、标签条）由无头 egui 用例锁住。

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

    /// 三条路径的标签**必须互不相同**（中继与打洞的差别是用户唯一能看见的路径信号）。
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

    /// 顶栏菜单收口为**六个栏目**（含声音）：顺序即 `ControlPanelKind::ALL`
    /// （枚举里没有 `More`，编译期已锁；这条钉住常量顺序与「声音」在册）。
    #[test]
    fn toolbar_has_six_columns_with_sound() {
        let all = ControlPanelKind::ALL;
        assert_eq!(all.len(), 6, "六栏（含声音、无「更多」）");
        assert_eq!(
            all,
            [
                ControlPanelKind::Display,
                ControlPanelKind::Quality,
                ControlPanelKind::Window,
                ControlPanelKind::Sound,
                ControlPanelKind::Interact,
                ControlPanelKind::Tools,
            ]
        );
        assert!(all.contains(&ControlPanelKind::Sound));
    }

    /// 8 向缩放热区（与主窗口同源）：角优先于边、最大化 / 全屏不生效；标题栏让位读数按平台。
    #[test]
    fn window_resize_hit_prioritizes_corners() {
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1200.0, 780.0));
        assert_eq!(
            widgets::resize_hit(rect, egui::pos2(2.0, 2.0), false, false),
            Some(widgets::ResizeDir::NorthWest)
        );
        assert_eq!(
            widgets::resize_hit(rect, egui::pos2(2.0, 300.0), false, false),
            Some(widgets::ResizeDir::West)
        );
        assert_eq!(
            widgets::resize_hit(rect, egui::pos2(1198.0, 778.0), false, false),
            Some(widgets::ResizeDir::SouthEast)
        );
        assert_eq!(
            widgets::resize_hit(rect, egui::pos2(600.0, 400.0), false, false),
            None
        );
        assert_eq!(
            widgets::resize_hit(rect, egui::pos2(2.0, 2.0), true, false),
            None,
            "最大化后热区不生效"
        );
        assert_eq!(
            widgets::resize_hit(rect, egui::pos2(2.0, 2.0), false, true),
            None,
            "全屏后热区不生效"
        );
        let (height, macos_pad) = widgets::caption_metrics();
        assert_eq!(height, 54.0);
        if cfg!(target_os = "macos") {
            assert_eq!(macos_pad, 78.0);
        } else {
            assert_eq!(macos_pad, 0.0);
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

    /// 首帧未到时的等待文案必须按会话阶段区分（等待确认 / 建立通道 / 等待首帧）。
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

    /// 延迟读数格式：未知 = `—`，10 s 以内毫秒，以上换秒。
    #[test]
    fn format_latency_text_switches_unit_at_ten_seconds() {
        assert_eq!(format_latency_text(None), "—");
        assert_eq!(format_latency_text(Some(0)), "0 ms");
        assert_eq!(format_latency_text(Some(9)), "9 ms");
        assert_eq!(format_latency_text(Some(12)), "12 ms");
        assert_eq!(format_latency_text(Some(999)), "999 ms");
        assert_eq!(format_latency_text(Some(9999)), "9999 ms");
        assert_eq!(format_latency_text(Some(10_000)), "10 s");
        assert_eq!(format_latency_text(Some(12_345)), "12 s");
    }

    /// 全屏 HUD 展开条件：只有指针进入屏幕上缘中部热区（y ≤ 8、|x − 中线| ≤ 180）或停在胶囊上
    /// 才展开；离开就收回拉手（不挡远端顶部两侧的操作）。同时锁住拉手/胶囊尺寸足够小。
    #[test]
    fn fullscreen_hud_expands_only_near_top_center() {
        assert!(HUD_HANDLE_W <= 40.0 && HUD_HANDLE_H <= 4.0, "拉手要够细");
        assert!(HUD_PILL_H <= 28.0, "胶囊要够矮");
        let screen = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1920.0, 1080.0));
        let pill = Rect::from_min_size(egui::pos2(880.0, 2.0), egui::vec2(160.0, HUD_PILL_H));
        // 顶部中央热区 → 展开。
        assert!(fullscreen_hud_wants_expand(
            Some(egui::pos2(960.0, 4.0)),
            screen,
            pill
        ));
        assert!(fullscreen_hud_wants_expand(
            Some(egui::pos2(960.0 - 180.0, 0.0)),
            screen,
            pill
        ));
        assert!(fullscreen_hud_wants_expand(
            Some(egui::pos2(960.0 + 180.0, 8.0)),
            screen,
            pill
        ));
        // 停在胶囊上（哪怕 y 超过 8）→ 保持展开。
        assert!(fullscreen_hud_wants_expand(
            Some(egui::pos2(960.0, 20.0)),
            screen,
            pill
        ));
        assert!(fullscreen_hud_wants_expand(
            Some(egui::pos2(900.0, 26.0)),
            screen,
            pill
        ));
        // 离顶（场景中）或顶部太靠边 → 收回拉手。
        assert!(!fullscreen_hud_wants_expand(
            Some(egui::pos2(960.0, 40.0)),
            screen,
            pill
        ));
        assert!(!fullscreen_hud_wants_expand(
            Some(egui::pos2(960.0, 300.0)),
            screen,
            pill
        ));
        assert!(!fullscreen_hud_wants_expand(
            Some(egui::pos2(300.0, 2.0)),
            screen,
            pill
        ));
        assert!(!fullscreen_hud_wants_expand(
            Some(egui::pos2(960.0 + 181.0, 2.0)),
            screen,
            pill
        ));
        assert!(!fullscreen_hud_wants_expand(None, screen, pill));
    }

    /// 顶栏右胶囊宽度预算：在最小窗宽 640 下仍给左胶囊留出至少一枚标签的空间
    /// （含 78 的 mac 红绿灯让位也不挤掉右键菜单）。
    #[test]
    fn top_bar_menu_cluster_fits_min_window_with_room_for_tabs() {
        // 右胶囊：pad 4×2 + 菜单 6×30 + (分隔 11 + 全屏 30) + (分隔 11 + caption 3×28) = 324。
        let cluster = right_capsule_width(6, false);
        assert!((cluster - 324.0).abs() < 1e-3, "右胶囊宽度应≈324：{cluster}");
        // 最小窗 640：扣掉右胶囊、左右边距与胶囊间距后，左胶囊仍有 274（容得下两枚短标签）。
        let left_room = MIN_INNER.x - CAPSULE_MARGIN - cluster - CAPSULE_GAP;
        assert!(
            left_room >= 200.0,
            "最小窗 {MIN_INNER:?} 扣掉右胶囊后应至少容得下一枚标签（{left_room}）"
        );
        // 仅文件模式隐藏 显示屏 / 画质 / 声音：少 3 个 30px 按钮，右胶囊更窄。
        let file_cluster = right_capsule_width(3, false);
        assert!(file_cluster < cluster);
        // macOS 无 caption（红绿灯在左）、无顶栏全屏按钮（走绿色按钮原生全屏）：右胶囊只剩 8 + 6×30 = 188。
        let mac_cluster = right_capsule_width(6, true);
        assert!((mac_cluster - 188.0).abs() < 1e-3, "mac 右胶囊≈188：{mac_cluster}");
        let mac_left_room =
            MIN_INNER.x - theme::MACOS_TRAFFIC_LIGHTS_W - mac_cluster - CAPSULE_GAP;
        assert!(
            mac_left_room >= 200.0,
            "mac 最小窗左胶囊仍应容得下一枚标签（{mac_left_room}）"
        );
    }

    /// 标签宽预算：放得下保持自然宽（名称封顶 `TAB_MAX_W`）；两枚长名在最小窗宽下先压缩
    /// 名称列而不是叠滚动条 / 越界；实在放不下才退回最小宽 + 横向滚动。
    #[test]
    fn tab_widths_shrink_to_fit_before_scrolling() {
        // 最小窗 640 扣掉右胶囊与左右内边距后标签条可用宽约 263。
        let (w, fits) = fit_tab_widths(&[57.0, 57.0], &[140.0, 140.0], 263.0);
        assert!(fits, "两枚长名应压缩名称后放下，不进入滚动");
        let total: f32 = w.iter().sum::<f32>() + TAB_SPACING;
        assert!(total <= 263.0 + 0.01, "总宽 {total} 不得超过可用宽 263");
        assert!(
            w.iter()
                .all(|x| *x >= 57.0 + TAB_MIN_NAME_W - 0.01 && *x <= TAB_MAX_W),
            "标签宽应落在 [最小, 最大] 内：{w:?}"
        );
        // 放得下：原样自然宽，名称封顶 TAB_MAX_W。
        let (natural, fits) = fit_tab_widths(&[57.0, 57.0], &[60.0, 300.0], 600.0);
        assert!(fits);
        assert!((natural[0] - 117.0).abs() < 0.01);
        assert!((natural[1] - TAB_MAX_W).abs() < 0.01);
        // 六枚会话在最小窗宽下：连最小宽都放不下 → 全取最小宽并交回 false（横向滚动）。
        let (mins, fits) = fit_tab_widths(&[57.0; 6], &[120.0; 6], 250.0);
        assert!(!fits);
        assert!(
            mins.iter()
                .all(|x| (*x - (57.0 + TAB_MIN_NAME_W)).abs() < 0.01),
            "放不下时统一取最小宽：{mins:?}"
        );
        assert!(fit_tab_widths(&[], &[], 100.0).1, "空会话列表不 panic");
    }

    /// 多开会话窗口的状态 Id 必须按会话隔离：egui 0.31 的 `data` / 面板状态跨视口共享，
    /// 同名 Id 会让一扇窗的滚动、下拉、动画改到另一扇窗。
    #[test]
    fn session_state_ids_are_namespaced() {
        let a = sid("session-a", "session_control_panel");
        let b = sid("session-b", "session_control_panel");
        assert_ne!(a, b, "不同会话的同名容器 Id 不得相同");
        assert_eq!(
            a,
            sid("session-a", "session_control_panel"),
            "同一会话同标签应稳定（每帧复用来命中缓存）"
        );
        assert_ne!(
            a,
            sid("session-a", "session_top_bar"),
            "同会话不同容器也不能撞 Id"
        );
    }

    /// 面板点外关闭判据：面板内 / 顶栏 / 打开的下拉弹层都算「面板自己的地盘」；画面算外面。
    #[test]
    fn panel_click_inside_ignores_top_bar_but_not_scene() {
        let mut v = RemoteView::new();
        let bar =
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, TOP_BAR_HEIGHT));
        v.tab_strip_rect = Some(bar);
        let panel =
            egui::Rect::from_min_size(egui::pos2(600.0, PANEL_TOP), egui::vec2(PANEL_WIDTH, 300.0));
        assert!(
            panel_click_inside(&v, egui::pos2(700.0, 80.0), panel, None),
            "面板内"
        );
        assert!(
            panel_click_inside(&v, egui::pos2(300.0, 20.0), panel, None),
            "顶栏标签 / 菜单算面板地盘（点菜单切换不应被判为点外）"
        );
        assert!(
            panel_click_inside(
                &v,
                egui::pos2(100.0, 500.0),
                panel,
                Some(egui::Rect::from_min_size(
                    egui::pos2(50.0, 470.0),
                    egui::vec2(120.0, 100.0)
                ))
            ),
            "打开的下拉弹层"
        );
        assert!(
            !panel_click_inside(&v, egui::pos2(300.0, 300.0), panel, None),
            "画面空白处必须算点外 → 关面板"
        );
    }

    /// 垂直居中：按 `mesh_bounds`（墨迹紧致框）居中后，墨迹中心恰在 `cy`。
    #[test]
    fn glyph_ink_is_vertically_centered() {
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1000.0, 700.0),
            )),
            ..egui::RawInput::default()
        };
        let _ = ctx.run(raw, |ctx| {
            let font = theme::font_num();
            let galley = ctx.fonts(|fonts| {
                fonts.layout_no_wrap("18 ms".to_owned(), font.clone(), Color32::WHITE)
            });
            let bounds = galley.mesh_bounds;
            assert!(bounds.height() > 1.0, "测试字体应有墨迹框（{bounds:?}）");
            let cy = 155.5_f32;
            let top = widgets::galley_vcentered_top(&galley, cy);
            assert!(
                (top + bounds.center().y - cy).abs() < 0.01,
                "墨迹中心应落在 cy：{} vs {cy}",
                top + bounds.center().y
            );
            // 空文本回退行盒中心（不 panic、无 NaN）。
            let empty =
                ctx.fonts(|fonts| fonts.layout_no_wrap(String::new(), font, Color32::WHITE));
            assert!(widgets::galley_vcentered_top(&empty, cy).is_finite());
        });
    }

    /// 布局回归：顶栏（54）是布局 chrome → 画面区必须从 54 开始、全宽铺到底；面板顶 = 54
    /// （胶囊底 46 + 8）；全屏分支不建顶栏 → 画面从 0 开始（chrome 全隐）。
    #[test]
    fn top_bar_is_layout_and_scene_starts_below_it() {
        assert!((TOP_BAR_HEIGHT - 54.0).abs() < 1e-3);
        assert!((PANEL_TOP - 54.0).abs() < 1e-3);
        assert!((RECONNECT_TOP - 66.0).abs() < 1e-3);
        assert!(
            (CAPSULE_TOP * 2.0 + CAPSULE_H - TOP_BAR_HEIGHT).abs() < 1e-3,
            "胶囊在顶栏内垂直居中"
        );
        assert!(
            (CAPSULE_PAD * 2.0 + TAB_HEIGHT - CAPSULE_H).abs() < 1e-3,
            "标签正好填满胶囊内高"
        );

        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1000.0, 700.0),
            )),
            ..egui::RawInput::default()
        };
        let mut rects = (Rect::NOTHING, Rect::NOTHING);
        let _ = ctx.run(raw.clone(), |ctx| {
            let top = egui::TopBottomPanel::top("layout_test_top")
                .resizable(false)
                .show_separator_line(false)
                .exact_height(TOP_BAR_HEIGHT)
                .frame(theme::tab_strip_frame(ctx.style().as_ref()))
                .show(ctx, |ui| {
                    ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), TOP_BAR_HEIGHT),
                        Sense::hover(),
                    );
                });
            let scene = egui::CentralPanel::default()
                .frame(theme::scene_frame(ctx.style().as_ref()))
                .show(ctx, |ui| ui.max_rect());
            rects = (top.response.rect, scene.inner);
        });
        let (top, scene) = rects;
        assert!(
            top.top().abs() < 0.01 && (top.height() - TOP_BAR_HEIGHT).abs() < 0.01,
            "顶栏 {top:?}"
        );
        assert!(
            (top.width() - 1000.0).abs() < 0.01,
            "顶栏应撑满窗口宽：{top:?}"
        );
        assert!(
            (scene.top() - TOP_BAR_HEIGHT).abs() < 0.01,
            "画面区应从顶栏之下开始（不被标签/菜单遮挡）：{scene:?}"
        );
        assert!(
            (scene.width() - 1000.0).abs() < 0.01,
            "画面区撑满宽：{scene:?}"
        );
        assert!(
            (scene.bottom() - 700.0).abs() < 0.01,
            "画面区铺到底：{scene:?}"
        );

        // 全屏：不画顶栏 → 画面从 0 开始铺满整窗。
        let ctx2 = egui::Context::default();
        let mut full = Rect::NOTHING;
        let _ = ctx2.run(raw, |ctx| {
            full = egui::CentralPanel::default()
                .frame(theme::scene_frame(ctx.style().as_ref()))
                .show(ctx, |ui| ui.max_rect())
                .inner;
        });
        assert!(
            full.top().abs() < 0.01 && (full.height() - 700.0).abs() < 0.01,
            "全屏 {full:?}"
        );
    }
}
