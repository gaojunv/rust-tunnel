//! 托盘卡片（v6 F3「卡片工作台」）：Windows 任务栏右下角托盘图标右键 / macOS 菜单栏图标
//! 点击弹出的自绘玻璃卡片。
//!
//! # 为什么不是原生菜单
//!
//! v6 F3 的托盘菜单是「托盘卡片」：顶部极光状态卡（已连接 / 延迟 / 3 活跃 / 无人值守）+
//! 三枚快捷瓦片（打开主界面 / 远程控制 / 重连）+ 允许被远程控制（开关）+ 设置 / 无人值守设置
//! → 红字退出。原生 `muda` 菜单放不下状态卡与瓦片，所以这里把它做成一个**独立的 egui
//! viewport**（无边框 + 透明 + 置顶 + 不进任务栏）。
//!
//! # 生命周期（关键：主窗口隐藏时也要能弹出来）
//!
//! 1. 主窗口第一个 `update` 帧调用 [`show_viewport`]，创建出一个**隐藏**的顶层窗口
//!    （标题 = [`TRAY_CARD_TITLE`]）并登记 egui `Context`；
//! 2. 托盘线程收到右键 → [`request_open`] 在全局状态里翻转 `open` / 记下托盘图标矩形，
//!    Windows 上按**进程**枚举找到卡片窗口（`backdrop::show_titled_window`，不能按线程——
//!    窗口属于 UI 线程，托盘线程里 `EnumThreadWindows` 找不到它）、先摆位再原生
//!    `ShowWindow`；窗口一可见就有 WM_PAINT → eframe 对卡片视口调用 [`card_ui`]；
//! 3. **卡片自己不依赖主窗口的 `update`**：主窗口藏在托盘时根视口没有帧循环，App::update
//!    根本不会跑（eframe 对子视口只调它的 viewport 回调）。所以打开态、模型、卡片事件都
//!    放在本模块的全局状态里：`card_ui` 直接读状态、按帧摆位并渲染，点中的动作入事件
//!    队列，由 `tray_worker` 的独立线程取走交给 `tray_worker::handle_action` 执行；
//! 4. 卡片里点了动作 / Esc / 失焦 → 状态置 `open = false`、入队动作、`Visible(false)` 收起。
//!
//! 模型由 `GuiApp::update` 每帧经 [`show_viewport`] 推进全局状态（它只在主窗口可见时跑，
//! 隐藏期间卡片沿用最后一次快照；操作后主窗口被叫回来时下一帧即刷新）。

use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use egui::{Align2, Color32, CornerRadius, Pos2, Rect, Sense, Stroke, Ui, Vec2};

use crate::backdrop;
use crate::tray::{TrayAction, TrayState};
use crate::ui::icons::{self, Icon};
use crate::ui::theme::{self, palette, Palette};

/// 卡片窗口标题（`backdrop` 按此前缀上 DWM 属性 / Windows 原生叫醒按它枚举窗口）。
pub const TRAY_CARD_TITLE: &str = "rust-tunnel 托盘菜单";

/// 卡片本体尺寸（不含四周给投影留的透明边）。
const CARD_W: f32 = 304.0;
/// 卡片本体高（10 + 状态卡 102 + 10 + 瓦片 64 + 8 + 3×36 + 分隔 13 + 36 + 10）。
const CARD_H: f32 = 361.0;
/// 四周给 `shadow_3` 留的透明边。
const SHADOW_PAD: f32 = 14.0;

/// 卡片视口 Id（单一实例）。
#[must_use]
pub fn viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("rust_tunnel_tray_card")
}

/// 喂给卡片渲染的数据快照（每帧由 `GuiApp::update` 组装）。
#[derive(Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "字段一一对应卡片上要显示的三个布尔状态（开关值 / 可拨 / 已配置），合并只会增加换算"
)]
pub struct TrayCardModel {
    /// 连接态（已连接 / 重连中 / 离线 / 服务接管）。
    pub state: TrayState,
    /// 服务器地址（已按空值兜底成「未配置服务器」）。
    pub server: String,
    /// 客户端名（空串不显示）。
    pub client_name: String,
    /// 活跃隧道数。
    pub active_tunnels: usize,
    /// RTT（毫秒）。
    pub rtt_ms: Option<f64>,
    /// 「允许被远程控制」当前开关。
    pub allow_remote: bool,
    /// 开关是否可拨（服务接管时不可拨）。
    pub allow_enabled: bool,
    /// 无人值守状态文案（`service_ui::service_menu_text`）。
    pub service_text: String,
    /// 服务器是否已配置（未配置时「重连」置灰）。
    pub configured: bool,
    /// 是否有待确认的接入请求（有则状态卡标签改为提醒）。
    pub pending_approval: bool,
}

/// 卡片与托盘线程 / UI 线程共享的状态（不依赖 egui `ctx.data`，主窗口隐藏时同样可读写）。
#[derive(Clone)]
struct CardState {
    /// 卡片是否打开。
    open: bool,
    /// 打开时托盘图标的物理像素矩形 `[x, y, w, h]`（用于把卡片摆到图标上方）。
    anchor: [i32; 4],
    /// 主窗口最近一帧报告的显示器逻辑尺寸（卡片摆位时夹在屏幕内用）。
    monitor: Option<Vec2>,
    /// 最近一帧由 `GuiApp::update` 推送的模型快照；卡片隐藏期间沿用最后一次。
    model: Option<TrayCardModel>,
    /// 上一次发给卡片视口的落点（逻辑点）。`card_ui` 只在落点变化时才重发 `OuterPosition`：
    /// 每帧重发会让 `SetWindowPos` → `Moved` 事件把卡片拖进无意义的重绘循环。
    placed: Option<[f32; 2]>,
}

static STATE: Mutex<CardState> = Mutex::new(CardState {
    open: false,
    anchor: [0; 4],
    monitor: None,
    model: None,
    placed: None,
});

/// 卡片里点中的动作（`card_ui` 入队，`tray_worker` 线程取走执行）。
static ACTIONS: Mutex<Vec<TrayAction>> = Mutex::new(Vec::new());

/// egui 上下文（主窗口首帧 `show_viewport` 时登记；托盘线程靠它发视口命令 / 清焦点标记）。
static CTX: OnceLock<egui::Context> = OnceLock::new();

/// 取全局状态锁（中毒时取回内部值：一次异常不该让卡片永久失灵）。
fn state() -> MutexGuard<'static, CardState> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn actions() -> MutexGuard<'static, Vec<TrayAction>> {
    ACTIONS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn focused_key() -> egui::Id {
    egui::Id::new("rust_tunnel_tray_card_focused")
}

/// 卡片当前是否打开。
#[must_use]
pub fn is_open() -> bool {
    state().open
}

/// 托盘线程调用：右键托盘图标 → 打开 / 收起卡片（再点一次收起）。
///
/// `rect` 为托盘图标矩形 `[x, y, w, h]`（物理像素）。Windows 上这里直接原生
/// `ShowWindow` 把隐藏的卡片窗口叫醒（主窗口藏在托盘时根视口没有帧循环，egui 的
/// `Visible(true)` 命令发不出去）；其它平台靠发给卡片视口的视口命令。
pub fn request_open(rect: [i32; 4]) {
    let opened = {
        let mut st = state();
        if st.open {
            st.open = false;
            false
        } else {
            st.open = true;
            st.anchor = rect;
            // 每次打开都重新下发一次落点（系统可能换了分辨率/DPI）。
            st.placed = None;
            true
        }
    };
    if opened {
        present(rect);
    } else {
        dismiss();
    }
}

/// 把卡片摆到落点并显示（Windows 原生先摆位再 ShowWindow，避免在旧位置闪一帧）。
fn present(anchor: [i32; 4]) {
    let ctx = CTX.get();
    let ppp = ctx.map_or(1.0, egui::Context::pixels_per_point);
    let monitor = state().monitor;
    let pos = card_position(anchor, ppp, monitor);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "落点是屏幕内物理像素（0..约 10000），四舍五入后转 i32 不越界"
    )]
    let place = [
        (pos[0] * ppp).round() as i32,
        (pos[1] * ppp).round() as i32,
    ];
    state().placed = Some(pos);
    // 叫醒隐藏的卡片窗口：窗口一可见就有 WM_PAINT → eframe 对卡片视口调用 card_ui。
    backdrop::show_titled_window(TRAY_CARD_TITLE, true, Some(place));
    if let Some(ctx) = ctx {
        // 上一次打开若没走过「失焦 / Esc」路径（托盘再次点击收起），焦点标记可能还留着 true；
        // 不清掉会在下一帧被误判成「刚失焦」而立刻关掉。
        ctx.data_mut(|d| d.insert_temp(focused_key(), false));
        ctx.send_viewport_cmd_to(viewport_id(), egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd_to(
            viewport_id(),
            egui::ViewportCommand::OuterPosition(egui::pos2(pos[0], pos[1])),
        );
        ctx.send_viewport_cmd_to(viewport_id(), egui::ViewportCommand::Focus);
        ctx.request_repaint_of(viewport_id());
    }
}

/// 收起卡片（托盘再次点击时由托盘线程调用；卡片自关走 `card_ui` 里的同一套状态）。
fn dismiss() {
    backdrop::show_titled_window(TRAY_CARD_TITLE, false, None);
    if let Some(ctx) = CTX.get() {
        ctx.data_mut(|d| d.insert_temp(focused_key(), false));
        ctx.send_viewport_cmd_to(viewport_id(), egui::ViewportCommand::Visible(false));
    }
}

/// 取走卡片里点中的动作（由 `tray_worker` 线程轮询，交给 `handle_action` 执行）。
#[must_use]
pub fn take_actions() -> Vec<TrayAction> {
    std::mem::take(&mut *actions())
}

/// 按托盘图标矩形与 DPI 算卡片左上角（**逻辑点**，egui 的 `OuterPosition` 用的单位）。
///
/// 锚点是物理像素；这里先除以 `ppp` 换成逻辑点再排版：
/// Windows：卡片在任务栏上方（图标顶 − 卡片高 − 2），水平居中于图标；
/// macOS：卡片在菜单栏下方（图标底 + 4），同样居中；左右被显示器右缘夹住（留 8 点）。
#[expect(
    clippy::cast_precision_loss,
    reason = "屏幕物理坐标（0..约 10000）转 f32 精度足够"
)]
fn card_position(anchor: [i32; 4], ppp: f32, monitor: Option<Vec2>) -> [f32; 2] {
    let outer_w = CARD_W + SHADOW_PAD * 2.0;
    let outer_h = CARD_H + SHADOW_PAD * 2.0;
    let ppp = if ppp > 0.0 { ppp } else { 1.0 };
    let [ax, ay, aw, ah] = anchor;
    let ax = ax as f32 / ppp;
    let ay = ay as f32 / ppp;
    let aw = aw as f32 / ppp;
    let ah = ah as f32 / ppp;
    let center_x = ax + aw / 2.0;
    let mut x = center_x - outer_w / 2.0;
    if let Some(m) = monitor {
        let max_x = (m.x - outer_w - 8.0).max(0.0);
        x = x.clamp(0.0, max_x);
    } else {
        x = x.max(0.0);
    }
    #[cfg(target_os = "macos")]
    let y = ay + ah + 4.0;
    #[cfg(not(target_os = "macos"))]
    let y = (ay - outer_h - 2.0).max(0.0);
    let _ = ah;
    [x, y]
}

/// 主窗口 `update` 每帧调用：推进模型快照并维护卡片 viewport（常驻；卡片开着时由
/// `card_ui` 渲染、关着时只画透明空帧）。
///
/// `monitor` 为主窗口所在显示器的逻辑尺寸（卡片摆位时把落点夹在屏幕内用，`None` 就不夹）。
/// 注意本函数只在主窗口**可见**时被调用；卡片本身的显隐 / 摆位 / 交互不依赖它（见模块文档）。
pub fn show_viewport(ctx: &egui::Context, model: &TrayCardModel, monitor: Option<Vec2>) {
    // 登记 egui 上下文：托盘线程靠它发视口命令、清焦点标记。
    let _ = CTX.set(ctx.clone());
    {
        let mut st = state();
        st.model = Some(model.clone());
        if monitor.is_some() {
            st.monitor = monitor;
        }
    }
    declare_viewport(ctx);
}

/// 主窗口收进托盘的那一帧调用：不换模型，只把卡片视口重新声明一次。
///
/// egui 每个根视口 pass 都会回收「这一趟没声明过」的子视口——回收即销毁隐藏的卡片窗口，
/// 之后主窗口藏在托盘（根视口没有帧循环）时右键托盘就再也弹不出卡片了。
pub fn keep_alive(ctx: &egui::Context, monitor: Option<Vec2>) {
    let _ = CTX.set(ctx.clone());
    if monitor.is_some() {
        state().monitor = monitor;
    }
    declare_viewport(ctx);
}

/// 声明（或续期）隐藏的卡片视口。
fn declare_viewport(ctx: &egui::Context) {
    let builder = egui::ViewportBuilder::default()
        .with_title(TRAY_CARD_TITLE)
        .with_decorations(false)
        .with_transparent(true)
        .with_resizable(false)
        .with_always_on_top()
        .with_taskbar(false)
        .with_inner_size([CARD_W + SHADOW_PAD * 2.0, CARD_H + SHADOW_PAD * 2.0])
        .with_visible(false);

    ctx.show_viewport_deferred(viewport_id(), builder, move |ctx, _class| {
        card_ui(ctx);
    });
}

/// 卡片 viewport 的每帧回调（由卡片窗口自己的重绘驱动，主窗口隐藏时同样会跑）。
///
/// 打开态 / 锚点 / 模型都从全局状态读——不能读 `ctx.data` 里由 `App::update` 写入的快照：
/// 主窗口藏在托盘时根视口没有帧循环，`App::update` 不会跑（eframe 对子视口只调本回调）。
fn card_ui(ctx: &egui::Context) {
    let (open, anchor, monitor, model) = {
        let st = state();
        (st.open, st.anchor, st.monitor, st.model.clone())
    };
    if !open {
        return;
    }
    let Some(model) = model else {
        return;
    };

    // 随锚点摆放：落点变了才重发 `OuterPosition`（锚点换了 / DPI 或显示器变了能自动纠正；
    // 每帧重发会因 `Moved` 事件把卡片拖进重绘循环）。
    let ppp = ctx.pixels_per_point();
    let monitor = monitor.or_else(|| ctx.input(|i| i.viewport().monitor_size));
    let pos = card_position(anchor, ppp, monitor);
    let moved = {
        let mut st = state();
        let moved = st.placed != Some(pos);
        if moved {
            st.placed = Some(pos);
        }
        moved
    };
    if moved {
        ctx.send_viewport_cmd_to(
            viewport_id(),
            egui::ViewportCommand::OuterPosition(egui::pos2(pos[0], pos[1])),
        );
    }

    let mut close = false;
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        close = true;
    }
    let focused = ctx.input(|i| i.viewport().focused);
    let was_focused = ctx.data(|d| d.get_temp::<bool>(focused_key()).unwrap_or(false));
    if focused == Some(true) {
        ctx.data_mut(|d| d.insert_temp(focused_key(), true));
    } else if was_focused && focused == Some(false) {
        close = true;
    }

    let mut action: Option<TrayAction> = None;
    let style = ctx.style();
    let p = palette(&style);
    egui::CentralPanel::default()
        .frame(egui::Frame::new().fill(Color32::TRANSPARENT))
        .show(ctx, |ui| {
            action = paint_card(ui, &model, &p);
        });

    if action.is_some() || close {
        if let Some(a) = action {
            actions().push(a);
        }
        state().open = false;
        ctx.send_viewport_cmd_to(viewport_id(), egui::ViewportCommand::Visible(false));
        ctx.data_mut(|d| d.insert_temp(focused_key(), false));
    }
}

/// 画整张卡片并处理点击；返回本帧点中的动作。
#[expect(
    clippy::too_many_lines,
    reason = "托盘卡片从上到下依次是状态卡 / 三枚瓦片 / 动作行 / 退出，按视觉顺序直写最易对照设计稿"
)]
#[expect(
    clippy::cast_precision_loss,
    reason = "瓦片下标 0..2、活跃隧道数（远小于 2^24）转 f32 无精度问题"
)]
fn paint_card(ui: &mut Ui, m: &TrayCardModel, p: &Palette) -> Option<TrayAction> {
    let mut action: Option<TrayAction> = None;
    let outer = Vec2::new(CARD_W + SHADOW_PAD * 2.0, CARD_H + SHADOW_PAD * 2.0);
    let (full, _) = ui.allocate_exact_size(outer, Sense::hover());
    let card = Rect::from_min_size(
        full.min + Vec2::splat(SHADOW_PAD),
        Vec2::new(CARD_W, CARD_H),
    );
    ui.painter()
        .rect_filled(full, CornerRadius::ZERO, Color32::TRANSPARENT);
    // 玻璃卡底（r22）：shadow_2 + glass_panel + 1px 玻璃边 + 顶缘高光（不用 shadow_3——
    // 那层大投影在 14px 透明边里会被窗口裁出硬边光晕；透明边也不套 DWM Acrylic，避免黑框）。
    let card_corner = CornerRadius::same(22);
    ui.painter()
        .add(egui::Shape::Rect(theme::shadow_2(p).as_shape(card, card_corner)));
    ui.painter()
        .rect_filled(card, card_corner, p.glass_panel);
    ui.painter().rect_stroke(
        card,
        card_corner,
        Stroke::new(1.0_f32, p.glass_stroke),
        egui::StrokeKind::Inside,
    );
    ui.painter().hline(
        (card.left() + 23.0)..=(card.right() - 23.0),
        card.top() + 1.5,
        Stroke::new(1.0_f32, theme::glass_rim(p)),
    );

    let inner = card.shrink(10.0);
    let mut y = inner.top();

    // ── ① 极光状态卡（r16） ────────────────────────────────────────────────
    let hero_rect = Rect::from_min_size(Pos2::new(inner.left(), y), Vec2::new(inner.width(), 102.0));
    let hero_base = Color32::from_rgb(0x1E, 0x22, 0x54);
    let hero_corner = CornerRadius::same(16);
    ui.painter().rect_filled(hero_rect, hero_corner, hero_base);
    ui.painter().rect_stroke(
        hero_rect,
        hero_corner,
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 40)),
        egui::StrokeKind::Inside,
    );
    // 右上角细环（整圆在卡内）。
    let ring_c = Pos2::new(hero_rect.right() - 74.0, hero_rect.top() + 46.0);
    ui.painter().circle_stroke(
        ring_c,
        38.0,
        Stroke::new(1.0_f32, theme::mix_color(hero_base, Color32::from_rgb(0xA7, 0x8B, 0xFA), 0.32)),
    );
    let (dot_color, pill_text, pill_ink) = match m.state {
        TrayState::Connected => (
            Color32::from_rgb(0x3D, 0xDC, 0x97),
            if m.pending_approval { "有接入请求待确认" } else { "控制通道在线" },
            Color32::from_rgb(0x5C, 0xE3, 0xAC),
        ),
        TrayState::Reconnecting => (
            Color32::from_rgb(0xF5, 0xB5, 0x44),
            "正在重连",
            Color32::from_rgb(0xF5, 0xB5, 0x44),
        ),
        TrayState::Offline => (
            Color32::from_rgb(0x8A, 0x91, 0xA6),
            "未连接",
            Color32::from_rgb(0x9A, 0xA3, 0xBC),
        ),
        TrayState::ServiceOwned => (
            Color32::from_rgb(0x2E, 0xD0, 0xD4),
            "服务接管中",
            Color32::from_rgb(0x2E, 0xD0, 0xD4),
        ),
    };
    let state_text = match m.state {
        TrayState::Connected => "已连接",
        TrayState::Reconnecting => "重连中",
        TrayState::Offline => "离线",
        TrayState::ServiceOwned => "服务接管",
    };
    let hx = hero_rect.left() + 14.0;
    let row1_y = hero_rect.top() + 22.0;
    ui.painter().circle_filled(Pos2::new(hx + 4.0, row1_y), 4.5, dot_color);
    let title_galley = ui.painter().layout_no_wrap(
        state_text.to_owned(),
        icons::heading_font(15.0),
        Color32::WHITE,
    );
    let title_w = title_galley.size().x;
    ui.painter()
        .galley(Pos2::new(hx + 15.0, row1_y - title_galley.size().y / 2.0), title_galley, Color32::WHITE);
    // 状态 pill
    let pill_galley = ui.painter().layout_no_wrap(
        pill_text.to_owned(),
        theme::font_caption(),
        Color32::WHITE,
    );
    let pill_rect = Rect::from_min_size(
        Pos2::new(hx + 15.0 + title_w + 10.0, row1_y - 10.0),
        Vec2::new(pill_galley.size().x + 14.0, 20.0),
    );
    ui.painter().rect_filled(
        pill_rect,
        CornerRadius::same(6),
        theme::mix_color(hero_base, pill_ink, 0.20),
    );
    ui.painter().galley(
        Pos2::new(pill_rect.left() + 7.0, pill_rect.center().y - pill_galley.size().y / 2.0),
        pill_galley,
        pill_ink,
    );
    // 延迟（右上）
    let rtt_text = match m.rtt_ms {
        Some(ms) if m.state == TrayState::Connected => format!("{ms:.0} ms"),
        _ => "—".to_owned(),
    };
    ui.painter().text(
        Pos2::new(hero_rect.right() - 14.0, row1_y),
        Align2::RIGHT_CENTER,
        rtt_text,
        theme::font_num_s(),
        Color32::from_rgb(0xC6, 0xCB, 0xE4),
    );
    // 服务器行
    ui.painter().text(
        Pos2::new(hx, hero_rect.top() + 48.0),
        Align2::LEFT_CENTER,
        &m.server,
        theme::font_num_s(),
        Color32::from_rgb(0xB6, 0xBD, 0xD8),
    );
    // 身份标签行
    let mut tag_x = hx;
    let tag_y = hero_rect.bottom() - 28.0;
    let tag_max_x = hero_rect.right() - 10.0;
    let tag_w = |painter: &egui::Painter, text: &str| -> f32 {
        painter
            .layout_no_wrap(text.to_owned(), theme::font_caption(), Color32::WHITE)
            .size()
            .x
            + 14.0
    };
    // 先排必留标签（活跃数 + 无人值守），再按剩余宽决定是否放 client_name；
    // 无人值守文案太长时截短带省略号，保证三枚标签不出状态卡。
    let active_tag = format!("{} 活跃", m.active_tunnels);
    let mut service_tag = m.service_text.clone();
    let used = tag_w(ui.painter(), &active_tag);
    let avail = tag_max_x - hx;
    let mut remaining = avail - used - 6.0;
    if !m.client_name.is_empty() {
        let cw = tag_w(ui.painter(), &m.client_name);
        if remaining - cw - 6.0 >= tag_w(ui.painter(), &service_tag).min(120.0) {
            remaining -= cw + 6.0;
        }
    }
    let max_service_w = (remaining - 6.0).max(60.0);
    let mut out = String::new();
    for ch in service_tag.chars() {
        let mut trial = out.clone();
        trial.push(ch);
        if tag_w(ui.painter(), &trial) > max_service_w {
            out.push('…');
            break;
        }
        out = trial;
    }
    service_tag = out;
    let draw_tag = |painter: &egui::Painter, text: String, tag_x: &mut f32| {
        if *tag_x + tag_w(painter, &text) > tag_max_x + 0.5 {
            return;
        }
        let galley = painter.layout_no_wrap(text, theme::font_caption(), Color32::WHITE);
        let rect = Rect::from_min_size(
            Pos2::new(*tag_x, tag_y),
            Vec2::new(galley.size().x + 14.0, 20.0),
        );
        painter.rect_filled(
            rect,
            CornerRadius::same(6),
            theme::mix_color(hero_base, Color32::WHITE, 0.10),
        );
        painter.galley(
            Pos2::new(rect.left() + 7.0, rect.center().y - galley.size().y / 2.0),
            galley,
            Color32::from_rgb(0xC7, 0xCD, 0xE6),
        );
        *tag_x = rect.right() + 6.0;
    };
    draw_tag(ui.painter(), active_tag, &mut tag_x);
    if !m.client_name.is_empty() {
        draw_tag(ui.painter(), m.client_name.clone(), &mut tag_x);
    }
    draw_tag(ui.painter(), service_tag, &mut tag_x);
    // 延迟单位说明小字（无则不画）
    y = hero_rect.bottom() + 10.0;

    // ── ② 三枚快捷瓦片 ────────────────────────────────────────────────────
    let tile_gap = 8.0;
    let tile_w = (inner.width() - tile_gap * 2.0) / 3.0;
    let tile_h = 64.0;
    let tiles: [(Icon, &str, Option<TrayAction>, bool); 3] = [
        (Icon::Monitor, "打开主界面", Some(TrayAction::Show), true),
        (Icon::Monitor, "远程控制", Some(TrayAction::Remote), true),
        (Icon::Refresh, "重连", Some(TrayAction::Reconnect), m.configured),
    ];
    for (idx, (icon, label, act, enabled)) in tiles.iter().enumerate() {
        let rect = Rect::from_min_size(
            Pos2::new(inner.left() + (tile_w + tile_gap) * idx as f32, y),
            Vec2::new(tile_w, tile_h),
        );
        let resp = ui.interact(rect, ui.id().with(("tray_tile", idx)), Sense::click());
        let primary = idx == 0;
        if primary {
            theme::paint_accent_tile(ui.painter(), rect, 14, p);
        } else {
            let fill = if resp.hovered() && *enabled {
                p.glass_plate_hover
            } else {
                p.glass_plate
            };
            ui.painter().rect_filled(rect, CornerRadius::same(14), fill);
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(14),
                Stroke::new(1.0_f32, p.glass_plate_line),
                egui::StrokeKind::Inside,
            );
        }
        let fg = if primary {
            Color32::WHITE
        } else if *enabled {
            if resp.hovered() { p.text_1 } else { p.text_2 }
        } else {
            p.disabled
        };
        icons::paint(
            ui.painter(),
            Rect::from_center_size(Pos2::new(rect.center().x, rect.center().y - 11.0), Vec2::splat(18.0)),
            *icon,
            fg,
            1.75,
        );
        ui.painter().text(
            Pos2::new(rect.center().x, rect.center().y + 14.0),
            Align2::CENTER_CENTER,
            *label,
            if primary { icons::heading_font(12.0) } else { theme::font_caption() },
            fg,
        );
        if *enabled && resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if resp.clicked() && *enabled {
            action = *act;
        }
    }
    y += tile_h + 8.0;

    // ── ③ 动作行 ──────────────────────────────────────────────────────────
    let row_h = 36.0;
    // 允许被远程控制（开关行）
    let allow_rect = Rect::from_min_size(Pos2::new(inner.left(), y), Vec2::new(inner.width(), row_h));
    let allow_resp = ui.interact(allow_rect, ui.id().with("tray_allow"), Sense::click());
    if allow_resp.hovered() && m.allow_enabled {
        ui.painter()
            .rect_filled(allow_rect, CornerRadius::same(10), p.glass_chip);
    }
    let allow_fg = if m.allow_enabled { p.text_1 } else { p.disabled };
    paint_row_icon(ui.painter(), allow_rect, Icon::Eye, if m.allow_enabled { p.text_2 } else { p.disabled });
    ui.painter().text(
        Pos2::new(allow_rect.left() + 34.0, allow_rect.center().y),
        Align2::LEFT_CENTER,
        "允许被远程控制",
        theme::font_label(),
        allow_fg,
    );
    // 开关 30×18：开 = 强调渐变 + 白钮；关 = glass_chip + 灰钮；不可拨整体压暗。
    let sw_rect = Rect::from_min_size(
        Pos2::new(allow_rect.right() - 9.0 - 30.0, allow_rect.center().y - 9.0),
        Vec2::new(30.0, 18.0),
    );
    if m.allow_remote && m.allow_enabled {
        theme::brand_fill(ui.painter(), sw_rect, 9.0, p.accent_fill, p.accent_to, None);
    } else {
        ui.painter()
            .rect_filled(sw_rect, CornerRadius::same(9), p.glass_chip);
    }
    let knob_x = if m.allow_remote {
        sw_rect.right() - 9.0
    } else {
        sw_rect.left() + 9.0
    };
    let knob_color = if m.allow_enabled { Color32::WHITE } else { p.disabled };
    ui.painter()
        .circle_filled(Pos2::new(knob_x, sw_rect.center().y), 7.0, knob_color);
    if m.allow_enabled && allow_resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if allow_resp.clicked() && m.allow_enabled {
        action = Some(TrayAction::ToggleAllowRemote);
    }
    y += row_h;

    for (idx, (icon, label, act)) in [
        (Icon::Settings, "设置…", TrayAction::Settings),
        (Icon::Server, "无人值守设置…", TrayAction::Service),
    ]
    .into_iter()
    .enumerate()
    {
        let rect = Rect::from_min_size(Pos2::new(inner.left(), y), Vec2::new(inner.width(), row_h));
        let resp = ui.interact(rect, ui.id().with(("tray_row", idx)), Sense::click());
        if resp.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(10), p.glass_chip);
        }
        paint_row_icon(ui.painter(), rect, icon, p.text_2);
        ui.painter().text(
            Pos2::new(rect.left() + 34.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            theme::font_label(),
            if resp.hovered() { p.text_1 } else { p.text_2 },
        );
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if resp.clicked() {
            action = Some(act);
        }
        y += row_h;
    }

    // ── ④ 分隔线 + 退出（红） ─────────────────────────────────────────────
    y += 6.0;
    ui.painter().hline(
        (inner.left() + 8.0)..=(inner.right() - 8.0),
        y,
        Stroke::new(1.0_f32, p.glass_plate_line),
    );
    y += 7.0;
    let quit_rect = Rect::from_min_size(Pos2::new(inner.left(), y), Vec2::new(inner.width(), row_h));
    let quit_resp = ui.interact(quit_rect, ui.id().with("tray_quit"), Sense::click());
    if quit_resp.hovered() {
        ui.painter()
            .rect_filled(quit_rect, CornerRadius::same(10), p.err_soft);
    }
    let danger = Color32::from_rgb(0xF7, 0x69, 0x5E);
    paint_row_icon(ui.painter(), quit_rect, Icon::Logout, danger);
    ui.painter().text(
        Pos2::new(quit_rect.left() + 34.0, quit_rect.center().y),
        Align2::LEFT_CENTER,
        "退出 rust-tunnel",
        theme::font_label(),
        danger,
    );
    if quit_resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if quit_resp.clicked() {
        action = Some(TrayAction::Quit);
    }
    action
}

/// 动作行左侧图标（15px、线宽 1.7，位置：行左 10 起）。
fn paint_row_icon(painter: &egui::Painter, row: Rect, icon: Icon, color: Color32) {
    icons::paint(
        painter,
        Rect::from_min_size(
            Pos2::new(row.left() + 10.0, row.center().y - 7.5),
            Vec2::splat(15.0),
        ),
        icon,
        color,
        1.7,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 卡片定位：Windows 在托盘图标上方、macOS 在菜单栏下方；左右被屏幕夹住。
    #[test]
    fn card_position_places_above_tray_on_windows_and_below_menu_bar_on_macos() {
        let anchor = [1900, 2070, 24, 24];
        let pos = card_position(anchor, 2.0, Some(Vec2::new(3840.0, 2160.0)));
        assert!(pos[0] >= 0.0);
        assert!(pos[0] + (CARD_W * 2.0) <= 3840.0, "卡片不能超出屏幕右边");
        if cfg!(target_os = "macos") {
            assert!(pos[1] > anchor[1] as f32, "macOS 卡片应在菜单栏下方");
        } else {
            assert!(pos[1] + (CARD_H + SHADOW_PAD) * 2.0 < anchor[1] as f32, "Windows 卡片应在任务栏上方");
        }
    }

    /// 右键托盘图标：第一次打开（记账锚点）、再点一次收起；卡片动作入队后可被托盘线程取走。
    #[test]
    fn open_request_toggles_and_actions_are_drained_once() {
        // 复位全局状态（唯一碰 STATE / ACTIONS 的测试，串行无竞争）。
        {
            let mut st = state();
            st.open = false;
            st.anchor = [0; 4];
            let _ = take_actions();
        }
        assert!(!is_open());

        request_open([1, 2, 3, 4]);
        assert!(is_open(), "第一次右键应打开卡片");
        assert_eq!(state().anchor, [1, 2, 3, 4]);

        request_open([5, 6, 7, 8]);
        assert!(!is_open(), "再次右键应收起卡片");

        actions().push(TrayAction::Quit);
        actions().push(TrayAction::Show);
        assert_eq!(take_actions(), vec![TrayAction::Quit, TrayAction::Show]);
        assert!(take_actions().is_empty(), "取走后必须清空");
    }
}
