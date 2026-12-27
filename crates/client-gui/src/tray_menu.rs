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
//! 1. 第一个 `update` 帧就以 `open = false` 调用 [`show_viewport`]，创建出一个**隐藏**的
//!    顶层窗口（标题 = [`TRAY_CARD_TITLE`]，`backdrop` 按这个前缀给它上 DWM Acrylic /
//!    圆角 / 深浅色）；
//! 2. 托盘线程收到点击 → [`request_open`] 记下托盘图标矩形并在 Windows 上原生
//!    `ShowWindow` 把这块隐藏窗口叫醒（隐藏的主窗口没有帧循环，只能走 Win32，和
//!    `TrayBridge::show` 是同一招）；窗口一可见就有 WM_PAINT，eframe 的 `update` 随之恢复；
//! 3. `update` 消费打开请求 → 把模型写进 `ctx.data`、发 `Visible(true)` / `Focus` /
//!    `OuterPosition`，随后每帧 [`show_viewport`] 渲染卡片；
//! 4. 卡片里点了动作 / Esc / 失焦 → 回调写 [`CardEvent`] 并 `Visible(false)`，下一帧
//!    `update` 取走事件交给 `tray_worker::handle_action` 执行。
//!
//! 模型与事件都走 `ctx.data` 的临时槽（回调要求 `'static + Send + Sync`，不能捕获局部量）。

use std::sync::Mutex;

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
    /// 卡片是否处于打开状态（关着时回调只画透明空帧，保持 viewport 存活）。
    pub open: bool,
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

/// 卡片回调交给 `update` 的事件（下一帧取走）。
#[derive(Clone, Copy, Default)]
struct CardEvent {
    /// 点中的动作（`None` = 只是关闭）。
    action: Option<TrayAction>,
    /// 需要关闭卡片。
    close: bool,
}

/// 待消费的打开请求：`[x, y, w, h]`（托盘图标的物理像素矩形）。
static OPEN_REQUEST: Mutex<Option<[i32; 4]>> = Mutex::new(None);

fn model_key() -> egui::Id {
    egui::Id::new("rust_tunnel_tray_card_model")
}
fn event_key() -> egui::Id {
    egui::Id::new("rust_tunnel_tray_card_event")
}
fn focused_key() -> egui::Id {
    egui::Id::new("rust_tunnel_tray_card_focused")
}

/// 托盘线程调用：登记一次打开请求（托盘图标矩形 `[x, y, w, h]`，物理像素）。
///
/// Windows 上额外原生 `ShowWindow` 叫醒隐藏的卡片窗口（主窗口藏在托盘时没有帧循环，
/// egui 的 `Visible(true)` 命令发不出去）；其他平台由 `update` 或 `wake` 处理。
pub fn request_open(rect: [i32; 4]) {
    if let Ok(mut slot) = OPEN_REQUEST.lock() {
        *slot = Some(rect);
    }
    backdrop::show_titled_window(TRAY_CARD_TITLE, true);
}

/// `update` 每帧取走打开请求（取走即清）。
#[must_use]
pub fn take_open_request() -> Option<[i32; 4]> {
    OPEN_REQUEST.lock().ok().and_then(|mut slot| slot.take())
}

/// 托盘线程叫醒 egui（先发 `Visible(true)` / `Focus` + request_repaint；Windows 上主要
/// 靠 [`request_open`] 里的原生 ShowWindow，macOS 上这几条命令让卡片窗口浮出来）。
pub fn wake(ctx: &egui::Context) {
    ctx.send_viewport_cmd_to(viewport_id(), egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd_to(viewport_id(), egui::ViewportCommand::Focus);
    ctx.request_repaint();
}

/// 隐藏卡片（`update` 判定关闭后调用）。
pub fn hide(ctx: &egui::Context) {
    ctx.send_viewport_cmd_to(viewport_id(), egui::ViewportCommand::Visible(false));
    ctx.data_mut(|d| d.insert_temp(focused_key(), false));
}

/// 从给定 `ctx` 取走卡片事件（`close`, `action`）。
#[must_use]
pub fn take_event_from(ctx: &egui::Context) -> Option<(bool, Option<TrayAction>)> {
    let ev: Option<CardEvent> = ctx.data_mut(|d| d.remove_temp::<CardEvent>(event_key()));
    ev.map(|e| (e.close, e.action))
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

/// 每帧调用：维护卡片 viewport（常驻，开着时渲染卡片、关着时只画透明空帧）。
///
/// `monitor` 为卡片所在显示器的物理尺寸（`ctx.input(|i| i.viewport().monitor_size)` 拿不到
/// 别的视口时用屏幕矩形兜底，`None` 就不夹）。
pub fn show_viewport(
    ctx: &egui::Context,
    model: &TrayCardModel,
    anchor: [i32; 4],
    monitor: Option<Vec2>,
) {
    ctx.data_mut(|d| d.insert_temp(model_key(), model.clone()));

    let builder = egui::ViewportBuilder::default()
        .with_title(TRAY_CARD_TITLE)
        .with_decorations(false)
        .with_transparent(true)
        .with_resizable(false)
        .with_always_on_top()
        .with_taskbar(false)
        .with_inner_size([CARD_W + SHADOW_PAD * 2.0, CARD_H + SHADOW_PAD * 2.0])
        .with_visible(false);

    if model.open {
        let ppp = ctx.pixels_per_point();
        let pos = card_position(anchor, ppp, monitor);
        ctx.send_viewport_cmd_to(
            viewport_id(),
            egui::ViewportCommand::OuterPosition(egui::pos2(pos[0], pos[1])),
        );
    }

    ctx.show_viewport_deferred(viewport_id(), builder, move |ctx, _class| {
        card_ui(ctx);
    });
}

/// 卡片 viewport 的每帧回调（在 `Context::run` 的 deferred 阶段执行）。
fn card_ui(ctx: &egui::Context) {
    let Some(model) = ctx
        .data(|d| d.get_temp::<TrayCardModel>(model_key()))
        .filter(|m| m.open)
    else {
        return;
    };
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
        ctx.data_mut(|d| {
            d.insert_temp(
                event_key(),
                CardEvent {
                    action,
                    close: true,
                },
            );
        });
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

    /// 打开请求可登记、可取走（取走即清）。
    #[test]
    fn open_request_is_taken_once() {
        request_open([1, 2, 3, 4]);
        assert_eq!(take_open_request(), Some([1, 2, 3, 4]));
        assert_eq!(take_open_request(), None);
    }
}
