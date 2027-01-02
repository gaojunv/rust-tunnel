//! v2 组件库：外观规范见 `v2/01-visual-direction.md` §6，交互语义见 `v2/02-ux-spec.md`。
//!
//! # 为什么所有控件都自绘（不把外观交给 egui 默认皮肤）
//!
//! v2 的圆角阶梯（20/16/10/8/6/pill）、中性面分层（`bg/nav/card/surface_2/sunken`）、
//! 焦点环（2px `focus_ring` 外扩 3）与动效时长（100/120/160/180/240ms）在 egui 默认
//! `WidgetVisuals` 里没有对应字段，改 `visuals` 只能"尽量像"、改不彻底（v1 的教训）。
//! 所以这里每个控件都自己 `allocate_exact_size` + `Painter` 画：**颜色令牌只从 [`Palette`] 取**，
//! 不在页面里写任何字面色值或圆角魔数。
//!
//! # 层次约束（不可破）
//!
//! 1. **深色不靠阴影**：卡片在深色零投影（`theme::shadow_1` 深色返回全透明），只有浮层
//!    （下拉弹层、面板、Modal、Toast、Tooltip）用 `shadow_2/3`。
//! 2. **一个强调色**：实底只出现在主按钮、开关开态、段控滑块边与选中圆点上（< 3% 面积）。
//! 3. **不用颜色单独表达状态**：状态色一律 `tone + tone_soft + tone_text` 成套使用。

#![allow(
    clippy::cast_precision_loss,
    reason = "UI 尺寸与采样点在 f32 范围内的精度损失不可感知"
)]

use std::sync::Arc;

use egui::{
    Align, Color32, CornerRadius, FontId, Id, Layout, Pos2, Rect, Response, RichText, Sense,
    Stroke, StrokeKind, Ui, Vec2,
};
use rust_tunnel_common::protocol::RemoteMode;
use rust_tunnel_remote::{RemoteManager, SessionRole, SessionState, SessionSummary};

use super::icons::{self, Icon};
use super::motion::{self, Curve, Ease};
use super::remote::state_label;
use super::session_window::latency_color;
use super::theme::{
    self, palette, shadow_1, shadow_2, shadow_3, Palette, MACOS_TRAFFIC_LIGHTS_W, R_LG, R_MD, R_SM,
    R_XL, R_XS, TITLE_BAR_H,
};
use crate::remote::sessions::SessionViews;

/// 表单标签列的固定宽度（旧布局常量，保留给仍有引用它的页面）。
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "旧页面标签列常量：v2 设置行改为两列弹性布局")
)]
pub const LABEL_WIDTH: f32 = 140.0;

/// 语义色调（与 v2 §2.4 的语义色组一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// 中性（灰）——不表达状态，只做计数 / 标签。
    Neutral,
    /// 强调（品牌强调色）。
    Accent,
    /// 成功 / 已连接。
    Ok,
    /// 警告 / 重连 / 需注意。
    Warn,
    /// 错误 / 危险。
    Err,
}

/// 按钮变体（v2 §6.2 的六行变体表）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    /// 强调色实底（主操作）。
    Primary,
    /// 二级面 + 描边（次操作）。
    Secondary,
    /// 透明底（低权重、行内操作）。
    Ghost,
    /// 透明底 + `err` 文字（行内破坏性操作）。
    Danger,
    /// `err` 实底 + 白字（破坏性确认动作）。
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "破坏性实底按钮留给 3B/3C 的确认弹窗")
    )]
    DangerSolid,
    /// 文字链接（`accent` 文字，hover 加下划线）。
    Link,
}

/// 标题栏窗口控制按钮种类（v2 §6.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptionKind {
    /// 最小化。
    Minimize,
    /// 最大化。
    Maximize,
    /// 还原（已最大化时替换最大化按钮）。
    Restore,
    /// 关闭（唯一使用 `win_close` 红的按钮）。
    Close,
}

/// 标题栏一帧内产生的动作；由调用方（`main.rs`）落到 `ViewportCommand` 或偏好修改。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleBarAction {
    /// 无动作。
    None,
    /// 点主题按钮：切到下一个主题偏好。
    ToggleTheme,
    /// 最小化窗口。
    Minimize,
    /// 最大化 ↔ 还原。
    ToggleMaximize,
    /// 关闭：主窗口隐藏到托盘（不退出进程，见 `intercept_close`）。
    Close,
}

/// 设备卡上的用户动作（由调用方转成引擎 / 偏好操作）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceCardAction {
    /// 以某模式发起连接（进入桌面 / 仅观看 / 文件）。
    Connect(RemoteMode),
    /// 切到已有会话并前置它的远程窗口。
    Switch,
    /// 只断开这一条会话（不影响其它连接）。
    Disconnect,
    /// 收藏 / 取消收藏。
    ToggleFavorite,
}

/// 8 向缩放热区方向（v2 §5.4）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeDir {
    /// 上边。
    North,
    /// 下边。
    South,
    /// 右边。
    East,
    /// 左边。
    West,
    /// 左上角。
    NorthWest,
    /// 右上角。
    NorthEast,
    /// 左下角。
    SouthWest,
    /// 右下角。
    SouthEast,
}

impl ResizeDir {
    /// 映射到 egui/winit 的缩放方向。
    fn egui_dir(self) -> egui::ResizeDirection {
        match self {
            Self::North => egui::ResizeDirection::North,
            Self::South => egui::ResizeDirection::South,
            Self::East => egui::ResizeDirection::East,
            Self::West => egui::ResizeDirection::West,
            Self::NorthWest => egui::ResizeDirection::NorthWest,
            Self::NorthEast => egui::ResizeDirection::NorthEast,
            Self::SouthWest => egui::ResizeDirection::SouthWest,
            Self::SouthEast => egui::ResizeDirection::SouthEast,
        }
    }

    /// 对应方向的双向缩放光标。
    fn cursor(self) -> egui::CursorIcon {
        match self {
            Self::North | Self::South => egui::CursorIcon::ResizeVertical,
            Self::East | Self::West => egui::CursorIcon::ResizeHorizontal,
            Self::NorthWest | Self::SouthEast => egui::CursorIcon::ResizeNwSe,
            Self::NorthEast | Self::SouthWest => egui::CursorIcon::ResizeNeSw,
        }
    }
}

/// 带透明度的同色（令牌表里大量「同色不同 alpha」的写法靠它少写一遍 r/g/b）。
fn with_alpha(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

// ── 语义色（tone） ─────────────────────────────────────────────────────────────

/// 色调的前景色（图标 / 圆点 / 描边根色）。
fn tone_fg(p: &Palette, tone: Tone) -> Color32 {
    match tone {
        Tone::Neutral => p.text_2,
        Tone::Accent => p.info,
        Tone::Ok => p.ok,
        Tone::Warn => p.warn,
        Tone::Err => p.err,
    }
}

/// 色调的染底（徽标 / 提示条 / 选中）。
fn tone_soft(p: &Palette, tone: Tone) -> Color32 {
    match tone {
        Tone::Neutral => p.surface_2,
        Tone::Accent => p.info_soft,
        Tone::Ok => p.ok_soft,
        Tone::Warn => p.warn_soft,
        Tone::Err => p.err_soft,
    }
}

/// 色调染底上的文字色（浅色比主色更深，保证在 soft 底上达标）。
fn tone_text(p: &Palette, tone: Tone) -> Color32 {
    match tone {
        Tone::Neutral => p.text_2,
        Tone::Accent => p.info_text,
        Tone::Ok => p.ok_text,
        Tone::Warn => p.warn_text,
        Tone::Err => p.err_text,
    }
}

/// 色调对应的提示条图标（中性/强调用 Info，成功用 Check，警告/错误用 Warning）。
fn tone_icon(tone: Tone) -> Icon {
    match tone {
        Tone::Neutral | Tone::Accent => Icon::Info,
        Tone::Ok => Icon::Check,
        Tone::Warn | Tone::Err => Icon::Warning,
    }
}

/// 色调对应的（前景, 淡背景）颜色（旧调用点仍以 `pill(ui, text, fg, bg)` 使用它们）。
#[must_use]
pub fn tone_colors(p: &Palette, tone: Tone) -> (Color32, Color32) {
    let fg = tone_fg(p, tone);
    let alpha: u8 = if p.dark { 36 } else { 26 };
    (fg, with_alpha(fg, alpha))
}

// ── 焦点环与动效小工具 ────────────────────────────────────────────────────────

/// 焦点环：2px `focus_ring`、在控件外扩 3 的位置（v2 §4.6）。
///
/// 只在 `response.has_focus()` 时调用；圆角 = 控件圆角 + 3，保证环与控件同心。
pub fn paint_focus_ring(painter: &egui::Painter, rect: Rect, radius: u8, p: &Palette) {
    painter.rect_stroke(
        rect.expand(3.0),
        CornerRadius::same(radius.saturating_add(3)),
        Stroke::new(2.0_f32, p.focus_ring),
        StrokeKind::Outside,
    );
}

/// 键盘焦点时画焦点环（所有可聚焦控件的统一入口）。
fn focus_ring(ui: &Ui, resp: &Response, radius: u8, p: &Palette) {
    if resp.has_focus() {
        paint_focus_ring(ui.painter(), resp.rect, radius, p);
    }
}

/// 推进一个自管插值器并返回当前值（状态存在 `ui.data_mut` 里，按 `id` 分槽）。
///
/// **只在动画未结束时**排下一次重绘（由 [`motion::animate`] 负责），静止时不产生无谓重绘。
fn ease_value(ui: &Ui, id: Id, target: f32, duration: f32, curve: Curve) -> f32 {
    let ctx = ui.ctx().clone();
    let mut ease = ui.data_mut(|d| {
        d.get_temp::<Ease>(id)
            .unwrap_or_else(|| Ease::new(target, curve))
    });
    let value = motion::animate(&ctx, &mut ease, target, duration, curve);
    ui.data_mut(|d| d.insert_temp(id, ease));
    value
}

/// 颜色 / 透明度过渡：`animate_bool_with_time` 线性够用（≤120ms 肉眼不可辨）。
fn hover_amount(ui: &Ui, id: Id, hovered: bool, duration: f32) -> f32 {
    ui.ctx().animate_bool_with_time(id, hovered, duration)
}

/// 按可用宽度截断文本（超出加省略号）。用 galley 实测宽度，不猜字符数。
pub(crate) fn truncate_to_width(
    painter: &egui::Painter,
    text: &str,
    font: &FontId,
    max_width: f32,
) -> String {
    let full = painter.layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE);
    if full.size().x <= max_width {
        return text.to_owned();
    }
    let mut out = String::new();
    for ch in text.chars() {
        let mut candidate = out.clone();
        candidate.push(ch);
        candidate.push('…');
        let galley = painter.layout_no_wrap(candidate, font.clone(), Color32::WHITE);
        if galley.size().x > max_width {
            break;
        }
        out.push(ch);
    }
    out.push('…');
    out
}

// ── 自绘 Tooltip（v2 §6.14：禁用 egui 默认 Tooltip） ───────────────────────────

/// 自绘 Tooltip：hover 后 400ms 出现、指针下方 +14、贴边翻转、120ms fade。
///
/// 时间戳存在 `ui.data_mut`（按 `response.id` 分槽）：hover 结束即清掉，所以每次重新
/// 悬停都重新计延迟；按下或快速移动视为「用户在操作」，重置计时（不让气泡追着指针跑）。
///
/// 调用方只需在控件末尾调用一次；**不要再调用 `Response::on_hover_text`**（它会再画一个
/// egui 默认气泡，与自绘气泡叠成两个）。
pub fn tooltip(ui: &Ui, resp: &Response, text: &str) {
    tooltip_impl(ui, resp, text, resp.hovered());
}

/// 自绘 Tooltip（含禁用态）：可用时按 `hovered()`；禁用时按 `contains_pointer()`（egui 对
/// 禁用控件的 `hovered()` 恒为 `false`，见 `Response::hovered` 文档）并改用 `disabled_tip`
/// 说明为什么不能点（v2 §9：每个禁用控件必配原因）。
pub fn tooltip_or_disabled(ui: &Ui, resp: &Response, enabled: bool, tip: &str, disabled_tip: &str) {
    if enabled {
        tooltip(ui, resp, tip);
    } else {
        tooltip_impl(ui, resp, disabled_tip, resp.contains_pointer());
    }
}

fn tooltip_impl(ui: &Ui, resp: &Response, text: &str, hovered: bool) {
    if text.is_empty() {
        return;
    }
    let ctx = ui.ctx().clone();
    let id = resp.id.with("tooltip_at");
    if !hovered {
        ctx.data_mut(|d| d.remove::<f64>(id));
        return;
    }
    let now = ctx.input(|i| i.time);
    // 按下或指针快速移动：重置计时（用户正在操作，不弹提示）。
    let reset = ctx.input(|i| i.pointer.any_pressed() || i.pointer.velocity().length() > 24.0);
    if reset {
        ctx.data_mut(|d| d.insert_temp(id, now));
        return;
    }
    let start = ctx.data_mut(|d| *d.get_temp_mut_or_insert_with(id, || now));
    let elapsed = now - start;
    let delay = f64::from(ctx.style().interaction.tooltip_delay.max(0.0));
    if elapsed < delay {
        // 到点才需要重绘：排一次「剩余延迟」后的唤醒，而不是每帧轮询。
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(delay - elapsed));
        return;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "fade 进度被夹在 0..=1，转 f32 不会丢有效位"
    )]
    let t = (((elapsed - delay) / f64::from(motion::dur::HOVER)).clamp(0.0, 1.0)) as f32;
    if t < 1.0 {
        ctx.request_repaint_after(std::time::Duration::from_millis(16));
    }
    let p = palette(ui.style());
    let anchor = ctx
        .input(|i| i.pointer.hover_pos())
        .unwrap_or(resp.rect.center());
    // 指针下方 +14（v2 §6.14）；Area 默认 constrain_to 屏幕，贴边会自动翻转。
    let pos = Pos2::new(anchor.x + 12.0, anchor.y + 14.0);
    egui::Area::new(id.with("bubble"))
        .order(egui::Order::Tooltip)
        .fixed_pos(pos)
        .interactable(false)
        .show(&ctx, |ui| {
            ui.multiply_opacity(t);
            egui::Frame::new()
                .fill(p.tooltip_bg)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(CornerRadius::same(R_SM))
                .inner_margin(egui::Margin::symmetric(8, 6))
                .shadow(shadow_2(&p))
                .show(ui, |ui| {
                    ui.set_max_width(280.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(text)
                                .font(theme::font_caption())
                                .color(p.tooltip_text),
                        )
                        .wrap(),
                    );
                });
        });
}

// ── 窗口外壳：标题栏（v2 §5.2/§5.3）与 8 向缩放热区（§5.4） ───────────────────

/// 标题栏高度与 macOS 红绿灯让位宽度（平台分支只在这一个函数里）。
///
/// 返回值：`(标题栏高, macOS 左侧让位宽)`。Windows 让位为 0（没有系统按钮）。
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "平台让位读数只被 theme 的标题栏单测断言（v2 §9.4）"
    )
)]
#[must_use]
pub fn caption_metrics() -> (f32, f32) {
    if cfg!(target_os = "macos") {
        (TITLE_BAR_H, MACOS_TRAFFIC_LIGHTS_W)
    } else {
        (TITLE_BAR_H, 0.0)
    }
}

/// 玻璃胶囊里的 caption 按钮（会话窗口 v5）：尺寸由调用方给定（顶栏胶囊内 28×30）、r10；
/// 图标 12（线宽 1.7）。悬停：普通键叠 `glass_chip`，关闭键 `win_close` 红底 + 白图标
/// （胶囊里唯一用红处）。
pub fn glass_caption_button(ui: &mut Ui, kind: CaptionKind, size: Vec2) -> Response {
    let p = palette(ui.style());
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let is_close = matches!(kind, CaptionKind::Close);
    let t = hover_amount(ui, resp.id.with("bg"), resp.hovered(), motion::dur::FAST);
    if t > 0.001 {
        let base = if is_close { p.win_close } else { p.glass_chip };
        ui.painter()
            .rect_filled(rect, CornerRadius::same(R_MD), motion::lerp_color(Color32::TRANSPARENT, base, t));
    }
    let icon = match kind {
        CaptionKind::Minimize => Icon::Minimize,
        CaptionKind::Maximize => Icon::Maximize,
        CaptionKind::Restore => Icon::Restore,
        CaptionKind::Close => Icon::Close,
    };
    let icon_color = if is_close && resp.hovered() {
        Color32::WHITE
    } else if resp.hovered() {
        p.text_1
    } else {
        p.text_2
    };
    icons::paint(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(12.0)),
        icon,
        icon_color,
        1.7,
    );
    focus_ring(ui, &resp, R_MD, &p);
    resp
}

/// 标题栏内文字的宽度（不换行量一次）。
fn bar_text_width(ui: &Ui, text: &str, font: FontId) -> f32 {
    ui.painter()
        .layout_no_wrap(text.to_owned(), font, Color32::WHITE)
        .size()
        .x
}

/// 标题栏胶囊内的小图标按钮：30×30、r10；hover 叠 `glass_chip`（关闭键 `win_close` 红底 +
/// 白图标）；图标 15、线宽 1.75。
fn capsule_icon_button(ui: &mut Ui, icon: Icon, is_close: bool, tip: &str) -> Response {
    let p = palette(ui.style());
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(theme::TITLE_CAPSULE_BTN), Sense::click());
    let radius = CornerRadius::same(10);
    let t = hover_amount(ui, resp.id.with("bg"), resp.hovered(), motion::dur::FAST);
    if t > 0.001 {
        let base = if is_close { p.win_close } else { p.glass_chip };
        ui.painter()
            .rect_filled(rect, radius, motion::lerp_color(Color32::TRANSPARENT, base, t));
    }
    let color = if is_close && resp.hovered() {
        Color32::WHITE
    } else if resp.hovered() {
        p.text_1
    } else {
        p.text_2
    };
    icons::paint(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(15.0)),
        icon,
        color,
        1.75,
    );
    focus_ring(ui, &resp, 10, &p);
    tooltip(ui, &resp, tip);
    resp
}

/// 标题栏胶囊内的竖分隔线块（宽 13、线高 16、居中）。
fn capsule_separator(ui: &mut Ui) -> Response {
    let p = palette(ui.style());
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(13.0, 16.0), Sense::hover());
    ui.painter().vline(
        rect.center().x,
        (rect.center().y - 8.0)..=(rect.center().y + 8.0),
        Stroke::new(1.0_f32, p.glass_plate_line),
    );
    resp
}

/// Windows 自绘标题栏（v6 F3：54 高、透明底 + 左右两枚 r14 玻璃胶囊）。
///
/// - 左胶囊：品牌 mark 24 + 「rust-tunnel」13.5 Semibold + 1px 竖线 + 当前页 chip
///   （icon 14 + 页名 12.5，`glass_chip` 底 r9）；
/// - 右胶囊：主题按钮 30 + 竖线 + 最小化 / 最大化或还原 / 关闭（各 30×30 r10，关闭 hover 红）；
/// - 整条 54 仍是拖拽区（按钮之后注册，命中优先落按钮）。
pub fn title_bar_windows(
    ui: &mut Ui,
    ctx: &egui::Context,
    maximized: bool,
    theme_icon: Icon,
    theme_tip: &str,
    page_icon: Icon,
    page_label: &str,
) -> TitleBarAction {
    title_bar_impl(
        ui, ctx, false, maximized, theme_icon, theme_tip, page_icon, page_label,
    )
}

/// macOS 自绘标题栏（v6 F3）：左侧给系统红绿灯让位（78 + 6），其余同 Windows；
/// 右侧只有主题按钮（无自绘窗口按钮）。
pub fn title_bar_macos(
    ui: &mut Ui,
    ctx: &egui::Context,
    theme_icon: Icon,
    theme_tip: &str,
    page_icon: Icon,
    page_label: &str,
) -> TitleBarAction {
    title_bar_impl(
        ui, ctx, true, false, theme_icon, theme_tip, page_icon, page_label,
    )
}

#[expect(
    clippy::too_many_lines,
    reason = "顶栏按「左胶囊（品牌+页签）→ 右胶囊（主题+三键）」顺序自绘，拆开只会把几何常量再传一遍"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "参数一一对应标题栏输入：平台 / 最大化态 / 主题图标与提示 / 当前页图标与页名"
)]
fn title_bar_impl(
    ui: &mut Ui,
    ctx: &egui::Context,
    macos: bool,
    maximized: bool,
    theme_icon: Icon,
    theme_tip: &str,
    page_icon: Icon,
    page_label: &str,
) -> TitleBarAction {
    let p = palette(ui.style());
    let bar = Rect::from_min_size(
        ui.max_rect().min,
        Vec2::new(ui.max_rect().width(), TITLE_BAR_H),
    );
    let mut action = TitleBarAction::None;

    // 拖拽区先注册（整条标题栏）；按钮在它之后注册，命中测试优先落到按钮上。
    let drag = ui.interact(bar, ui.id().with("title_drag"), Sense::click_and_drag());
    if drag.dragged() {
        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
    if drag.double_clicked() {
        action = TitleBarAction::ToggleMaximize;
    }

    let cap_top = bar.top() + theme::TITLE_CAPSULE_TOP;
    let cy = bar.center().y;

    // ── 左胶囊：品牌 + 当前页 chip ──────────────────────────────────────────
    let left_x = if macos {
        MACOS_TRAFFIC_LIGHTS_W + 6.0
    } else {
        theme::TITLE_CAPSULE_MARGIN
    };
    let app_w = bar_text_width(ui, "rust-tunnel", icons::heading_font(13.5));
    let label_font = FontId::new(12.5, egui::FontFamily::Proportional);
    let chip_w = 10.0 + 14.0 + 6.0 + bar_text_width(ui, page_label, label_font.clone()) + 10.0;
    let left_w = 7.0 + 24.0 + 9.0 + app_w + 9.0 + 1.0 + 9.0 + chip_w + 12.0;
    let left_rect = Rect::from_min_size(
        Pos2::new(left_x, cap_top),
        Vec2::new(left_w, theme::TITLE_CAPSULE_H),
    );
    theme::paint_glass_capsule(
        ui.painter(),
        left_rect,
        theme::TITLE_CAPSULE_R,
        p.glass_chrome,
        &p,
    );

    let mark_rect = Rect::from_min_size(Pos2::new(left_rect.left() + 7.0, cy - 12.0), Vec2::splat(24.0));
    let mut mark_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(mark_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    icons::app_mark(&mut mark_ui, 24.0);

    let app_x = left_rect.left() + 7.0 + 24.0 + 9.0;
    ui.painter().text(
        Pos2::new(app_x, cy),
        egui::Align2::LEFT_CENTER,
        "rust-tunnel",
        icons::heading_font(13.5),
        p.text_1,
    );
    let sep_x = app_x + app_w + 9.0;
    ui.painter().vline(
        sep_x + 0.5,
        (cy - 8.0)..=(cy + 8.0),
        Stroke::new(1.0_f32, p.glass_plate_line),
    );
    let chip_rect = Rect::from_min_size(
        Pos2::new(sep_x + 1.0 + 9.0, cy - 14.0),
        Vec2::new(chip_w, 28.0),
    );
    ui.painter()
        .rect_filled(chip_rect, CornerRadius::same(9), p.glass_chip);
    let mut chip_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(chip_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    chip_ui.spacing_mut().item_spacing.x = 6.0;
    chip_ui.add_space(10.0);
    icons::icon(&mut chip_ui, page_icon, 14.0, p.text_1);
    chip_ui.label(RichText::new(page_label).font(label_font).color(p.text_1));

    // ── 右胶囊：主题 + 窗口三键 ────────────────────────────────────────────
    let right_btns = if macos { 0.0 } else { 30.0 * 3.0 + 4.0 };
    let right_w = 5.0 + theme::TITLE_CAPSULE_BTN + if macos { 0.0 } else { 13.0 + 1.0 + right_btns } + 5.0;
    let right_rect = Rect::from_min_size(
        Pos2::new(bar.right() - theme::TITLE_CAPSULE_MARGIN - right_w, cap_top),
        Vec2::new(right_w, theme::TITLE_CAPSULE_H),
    );
    theme::paint_glass_capsule(
        ui.painter(),
        right_rect,
        theme::TITLE_CAPSULE_R,
        p.glass_chrome,
        &p,
    );
    let inner_right = Rect::from_min_size(
        Pos2::new(right_rect.left() + 5.0, cy - theme::TITLE_CAPSULE_BTN / 2.0),
        Vec2::new(right_w - 10.0, theme::TITLE_CAPSULE_BTN),
    );
    let mut right_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner_right)
            .layout(Layout::left_to_right(Align::Center)),
    );
    right_ui.spacing_mut().item_spacing.x = 1.0;
    if capsule_icon_button(&mut right_ui, theme_icon, false, theme_tip).clicked() {
        action = TitleBarAction::ToggleTheme;
    }
    if !macos {
        capsule_separator(&mut right_ui);
        if capsule_icon_button(&mut right_ui, Icon::Minimize, false, "最小化").clicked() {
            action = TitleBarAction::Minimize;
        }
        let (max_icon, max_tip) = if maximized {
            (Icon::Restore, "还原")
        } else {
            (Icon::Maximize, "最大化")
        };
        if capsule_icon_button(&mut right_ui, max_icon, false, max_tip).clicked() {
            action = TitleBarAction::ToggleMaximize;
        }
        if capsule_icon_button(&mut right_ui, Icon::Close, true, "关闭").clicked() {
            action = TitleBarAction::Close;
        }
    }
    action
}

/// 缩放热区宽度：边 5px、角 12×12（v2 §5.4）。
const RESIZE_EDGE: f32 = 5.0;
/// 缩放热区：角 12×12。
const RESIZE_CORNER: f32 = 12.0;

/// 命中测试（纯函数，可测）：给定窗口矩形与指针位置返回缩放方向。
///
/// 先判角（12×12）再判边（5px）；最大化 / 全屏 / 指针不在窗口内返回 `None`。
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "纯函数只被本模块缩放热区单测直接调用；运行时经 window_resize_handles 消费"
    )
)]
#[must_use]
pub fn resize_hit(rect: Rect, pos: Pos2, maximized: bool, fullscreen: bool) -> Option<ResizeDir> {
    if maximized || fullscreen || !rect.contains(pos) {
        return None;
    }
    let left = pos.x - rect.left();
    let right = rect.right() - pos.x;
    let top = pos.y - rect.top();
    let bottom = rect.bottom() - pos.y;
    // 先角后边：角的热区（12）比边（5）宽，避免在角上只触发单向缩放。
    if top <= RESIZE_CORNER {
        if left <= RESIZE_CORNER {
            return Some(ResizeDir::NorthWest);
        }
        if right <= RESIZE_CORNER {
            return Some(ResizeDir::NorthEast);
        }
    }
    if bottom <= RESIZE_CORNER {
        if left <= RESIZE_CORNER {
            return Some(ResizeDir::SouthWest);
        }
        if right <= RESIZE_CORNER {
            return Some(ResizeDir::SouthEast);
        }
    }
    if top <= RESIZE_EDGE {
        return Some(ResizeDir::North);
    }
    if bottom <= RESIZE_EDGE {
        return Some(ResizeDir::South);
    }
    if left <= RESIZE_EDGE {
        return Some(ResizeDir::West);
    }
    if right <= RESIZE_EDGE {
        return Some(ResizeDir::East);
    }
    None
}

/// 8 向缩放热区：在窗口四边 / 四角铺 8 个透明 `Area`（`Order::Foreground`）。
///
/// 无边框窗口没有系统缩放边框（v2 §5.4），必须自己把命中区铺出来：hover 设缩放光标，
/// 按下发 `BeginResize`。最大化 / 全屏时直接返回（不允许缩放）。
///
/// 为什么用 Area 而不是读指针位置：Area 参与 egui 的命中测试与光标管理，指针进入时
/// 光标切换与释放都自动正确，不需要每帧手工比坐标。
pub fn window_resize_handles(ctx: &egui::Context) {
    let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
    if maximized || fullscreen {
        return;
    }
    let screen = ctx.screen_rect();
    let (left, right, top, bottom) = (screen.left(), screen.right(), screen.top(), screen.bottom());
    let edge = RESIZE_EDGE;
    let corner = RESIZE_CORNER;
    let handles: [(ResizeDir, Rect); 8] = [
        (
            ResizeDir::NorthWest,
            Rect::from_min_max(Pos2::new(left, top), Pos2::new(left + corner, top + corner)),
        ),
        (
            ResizeDir::NorthEast,
            Rect::from_min_max(
                Pos2::new(right - corner, top),
                Pos2::new(right, top + corner),
            ),
        ),
        (
            ResizeDir::SouthWest,
            Rect::from_min_max(
                Pos2::new(left, bottom - corner),
                Pos2::new(left + corner, bottom),
            ),
        ),
        (
            ResizeDir::SouthEast,
            Rect::from_min_max(
                Pos2::new(right - corner, bottom - corner),
                Pos2::new(right, bottom),
            ),
        ),
        (
            ResizeDir::North,
            Rect::from_min_max(
                Pos2::new(left + corner, top),
                Pos2::new(right - corner, top + edge),
            ),
        ),
        (
            ResizeDir::South,
            Rect::from_min_max(
                Pos2::new(left + corner, bottom - edge),
                Pos2::new(right - corner, bottom),
            ),
        ),
        (
            ResizeDir::West,
            Rect::from_min_max(
                Pos2::new(left, top + corner),
                Pos2::new(left + edge, bottom - corner),
            ),
        ),
        (
            ResizeDir::East,
            Rect::from_min_max(
                Pos2::new(right - edge, top + corner),
                Pos2::new(right, bottom - corner),
            ),
        ),
    ];
    for (dir, rect) in handles {
        egui::Area::new(Id::new((ctx.viewport_id(), "rt_resize_handle", dir as u8)))
            .order(egui::Order::Foreground)
            .fixed_pos(rect.min)
            .constrain(false)
            .show(ctx, |ui| {
                // **必须用 `allocate_exact_size`（相对 Area 左上角）而不是
                // `allocate_rect(屏幕坐标)`**：`Area` 首帧以默认 600×400 作尺寸，
                // 直接把绝对矩形登记成 widget 会让 Area 自身维持默认大小并被挪到屏幕内，
                // 变成一大块透明 Foreground 层盖住半个窗口——所有按钮点击/标题栏拖动都会被它
                // 吞掉（表现为「很卡、按钮没反应、关闭按钮点不到」）。只分配边缘条带自身的
                // 大小，Area 的交互矩形才会和 5px/12px 热区一致。
                let (_, resp) = ui.allocate_exact_size(rect.size(), Sense::click_and_drag());
                let resp = resp.on_hover_cursor(dir.cursor());
                if resp.hovered() || resp.dragged() {
                    ctx.set_cursor_icon(dir.cursor());
                }
                if resp.is_pointer_button_down_on() && ui.input(|i| i.pointer.primary_pressed()) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir.egui_dir()));
                }
            });
    }
}

// ── 页面 / 区块 / 卡片容器（v2 §6.17 / §6.18） ─────────────────────────────────

/// 页面标题行：左标题 26 Semibold + 副标题 13 `text_2`（上 4），右侧动作垂直居中，下 24。
pub fn page_header(ui: &mut Ui, title: &str, subtitle: &str, right: impl FnOnce(&mut Ui)) {
    let p = palette(ui.style());
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        Vec2::new(width, 62.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(
                    RichText::new(title)
                        .font(theme::font_display())
                        .color(p.text_1),
                );
                if !subtitle.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(subtitle)
                            .font(theme::font_body_s())
                            .color(p.text_2),
                    );
                }
            });
            right_row_sized(ui, 44.0, right);
        },
    );
    ui.add_space(24.0);
}

/// 区块标题：18 Semibold，右侧可挂动作（高 28），下 12。
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "无右侧动作的区块标题简写；本批页面都带右侧计数徽标"
    )
)]
pub fn section_title(ui: &mut Ui, title: &str) {
    section_title_with(ui, title, |_ui| {});
}

/// 同 [`section_title`]，右侧挂动作（Link / 次按钮）。
pub fn section_title_with(ui: &mut Ui, title: &str, right: impl FnOnce(&mut Ui)) {
    let p = palette(ui.style());
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        Vec2::new(width, 26.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.label(RichText::new(title).font(theme::font_h2()).color(p.text_1));
            right_row_sized(ui, 28.0, right);
        },
    );
    ui.add_space(12.0);
}

/// 在一行内右对齐一组控件，高度固定为 32。
///
/// **不要用裸 `ui.with_layout(...)` 做右对齐**：`with_layout` 会拿到父级剩余的全部高度，
/// 在卡片/页面的垂直布局里用会把整行撑到几百像素高（后续内容被推到窗口外）。
pub fn right_row<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    right_row_sized(ui, 32.0, add)
}

/// 同 [`right_row`]，可指定行高（页头 44、工具条 32、日志行 18 等）。
pub fn right_row_sized<R>(ui: &mut Ui, height: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width().max(0.0), height),
        Layout::right_to_left(Align::Center),
        add,
    )
    .inner
}

// ── 滚动容器（v2 §6.16） ─────────────────────────────────────────────────────

/// 设置行改用上下堆叠的断点（可用宽 < 520，02 §2.1）。
pub const SETTINGS_ROW_STACK_BREAKPOINT: f32 = 520.0;

/// 设置行是否上下堆叠（纯函数，02 §2.1 / §8.2：`avail < 520`）。
#[must_use]
pub fn settings_rows_stacked(avail: f32) -> bool {
    avail < SETTINGS_ROW_STACK_BREAKPOINT
}

/// 滚动区贴合方式（[`scroll_area`] / [`scroll_area_with`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollFit {
    /// 内容占满可用宽；滚动条借位到内容右缘外 4–12px（容器右侧需已有 ≥12px padding）。
    ///
    /// 内容宽不变，适合**固定卡片宽度不能被挤窄**的滚动区（会话控制面板 158×2 + gap 8）。
    /// 注意：条画在 `outer_rect` 之外时 egui 的 hover 展开不会触发，命中宽度固定为 8px。
    Bleed,
    /// 内容右侧内缩 [`theme::SCROLL_CONTENT_GUTTER`]，条落在容器内右缘 4–16px。
    ///
    /// 默认贴合方式：条与 hover 展开（8→12px）都在 `outer_rect` 内，拖动命中稳定。
    Inset,
}

/// 滚动封装的附加选项（默认：`Inset` 贴合、不封顶、不缩高、不吸底）。
#[derive(Debug, Clone, Copy)]
pub struct ScrollAreaOpts {
    /// 滚动条 / 内容贴合方式。
    pub fit: ScrollFit,
    /// 纵向最大高度；`None` = 用满可用高。
    pub max_height: Option<f32>,
    /// 内容不满一屏时收缩到内容高（默认占满可用高）。
    pub shrink_to_content: bool,
    /// 吸底（日志页自动滚动用）。
    pub stick_to_bottom: bool,
}

impl Default for ScrollAreaOpts {
    fn default() -> Self {
        Self {
            // 默认用 `Inset`（条完全在外框内）：hover 展开与拖动命中走 egui 的 `outer_rect`
            // 路径，比借位到框外的 `Bleed` 稳定；只有会话控制面板那种固定卡片宽度不能被挤窄
            // （158×2 + gap 8）的地方才显式用 `Bleed`。
            fit: ScrollFit::Inset,
            max_height: None,
            shrink_to_content: false,
            stick_to_bottom: false,
        }
    }
}

/// v2 纵向滚动封装：8px 圆角悬浮条（hover 12px，`scroll_thumb`）、透明轨道、恒显、离边 4px 不压卡片圆角。
///
/// 全 crate 的页面滚动都走这里（或同款 `ScrollStyle`）：它把 `spacing.scroll` 显式设成
/// [`theme::scroll_style`]（不依赖调用方当前 Ui 的样式状态），并按 [`ScrollFit`] 把条放到
/// 容器内右侧（默认 `Inset`，右侧留 14px gutter）或借位到容器 padding（`Bleed`）。
/// 默认 `auto_shrink([false, false])`：占满可用高。
pub fn scroll_area<R>(ui: &mut Ui, id: impl std::hash::Hash, add: impl FnOnce(&mut Ui) -> R) -> R {
    scroll_area_with(ui, id, ScrollAreaOpts::default(), add)
}

/// 同 [`scroll_area`]，可指定 [`ScrollAreaOpts`]（封顶高度 / 吸底 / 贴合方式）。
pub fn scroll_area_with<R>(
    ui: &mut Ui,
    id: impl std::hash::Hash,
    opts: ScrollAreaOpts,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    // 局部覆盖（样式按 Ui 克隆，不污染其它 ScrollArea）：
    // egui 的悬浮分支同样使用 `bar_outer_margin`（`cross.max = outer_rect.max - outer_margin`）：
    // - `Bleed`：负 margin 把条借位到外框右侧的容器 padding 里（内容宽不变；条 8px 视觉/命中，
    //   但 egui 的 hover 展开只看 `outer_rect`，所以框外时不会从 8 变 12）；
    // - `Inset`：正 margin + 内容右侧留 `SCROLL_CONTENT_GUTTER`，条完全落在外框内——hover
    //   展开与命中判定都走 egui 的 `outer_rect` 路径（设置页这类需要稳定拖动的滚动区用它）。
    let mut scroll = theme::scroll_style();
    scroll.bar_outer_margin = match opts.fit {
        ScrollFit::Bleed => -(theme::SCROLL_BAR_W + theme::SCROLL_BAR_INSET),
        ScrollFit::Inset => theme::SCROLL_BAR_INSET,
    };
    let content_inset = match opts.fit {
        ScrollFit::Bleed => 0.0,
        ScrollFit::Inset => theme::SCROLL_CONTENT_GUTTER,
    };
    ui.scope(|ui| {
        ui.spacing_mut().scroll = scroll;
        let mut area = egui::ScrollArea::vertical()
            .id_salt(id)
            .auto_shrink([false, opts.shrink_to_content])
            .stick_to_bottom(opts.stick_to_bottom);
        if let Some(max_height) = opts.max_height {
            area = area.max_height(max_height);
        }
        area.show(ui, |ui| {
            if content_inset > 0.0 {
                let w = (ui.available_width() - content_inset).max(1.0);
                ui.set_width(w);
            }
            add(ui)
        })
        .inner
    })
    .inner
}

/// 卡片标题行：可选 28×28 强调染底图标砖 + 标题 14 Semibold（可选副标题 12 `text_2`）。
pub fn card_header_with_icon(ui: &mut Ui, icon: Option<Icon>, title: &str, subtitle: Option<&str>) {
    let p = palette(ui.style());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        if let Some(icon) = icon {
            let (icon_box, _) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::hover());
            ui.painter()
                .rect_filled(icon_box, CornerRadius::same(R_SM), p.accent_soft);
            icons::paint(
                ui.painter(),
                Rect::from_center_size(icon_box.center(), Vec2::splat(16.0)),
                icon,
                p.accent,
                1.6,
            );
        }
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.label(RichText::new(title).font(theme::font_h3()).color(p.text_1));
            if let Some(subtitle) = subtitle {
                ui.add_space(2.0);
                ui.label(
                    RichText::new(subtitle)
                        .font(theme::font_caption())
                        .color(p.text_2),
                );
            }
        });
    });
}

/// 带图标标题的卡片（`card_frame` + 标题行 + 内容）。
///
/// v2 设置页已统一走 [`settings_group_card`]；本入口保留给 3C 会话文件侧栏等非设置容器。
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "v2 设置页改用 settings_group_card；保留给 3C 侧栏容器"
    )
)]
pub fn card_titled_icon<R>(
    ui: &mut Ui,
    icon: Icon,
    title: &str,
    subtitle: Option<&str>,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    theme::card_frame(ui.style())
        .show(ui, |ui| {
            card_header_with_icon(ui, Some(icon), title, subtitle);
            ui.add_space(12.0);
            add(ui)
        })
        .inner
}

/// 1px 分隔线（`divider` 色，全宽）。
pub fn divider(ui: &mut Ui) {
    let p = palette(ui.style());
    let width = ui.available_width().max(1.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 1.0), Sense::hover());
    ui.painter().hline(
        rect.x_range(),
        rect.center().y,
        Stroke::new(1.0_f32, p.divider),
    );
}

/// 1px 分隔线，左右各内缩 `inset`（列表行 / 设置行的行间分隔）。
pub fn divider_inset(ui: &mut Ui, inset: f32) {
    let p = palette(ui.style());
    let width = ui.available_width().max(1.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 1.0), Sense::hover());
    let left = rect.left() + inset;
    let right = (rect.right() - inset).max(left);
    ui.painter().hline(
        left..=right,
        rect.center().y,
        Stroke::new(1.0_f32, p.divider),
    );
}

/// 垂直分隔线：占位宽 11（中间的 1px 线水平居中），常用于工具条内。
#[expect(
    dead_code,
    reason = "控制中心改用自带左右边距的 bar_divider；vdivider 留作通用工具条分隔"
)]
pub fn vdivider(ui: &mut Ui, height: f32) {
    let p = palette(ui.style());
    let (rect, _) = ui.allocate_exact_size(Vec2::new(11.0, height), Sense::hover());
    ui.painter().vline(
        rect.center().x,
        rect.y_range(),
        Stroke::new(1.0_f32, p.divider),
    );
}

/// 键值对一行：左标签 12 `text_2`，右值 13 `text_1`（`mono` 时等宽）。
///
/// v2 设置页的只读项改走 `settings_row` + 右列值（布局断点一致）；本函数保留给紧凑只读块。
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "v2 设置页只读项走 settings_row；保留给 3C 紧凑只读块"
    )
)]
pub fn key_value(ui: &mut Ui, label: &str, value: &str, mono: bool) {
    let p = palette(ui.style());
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(label)
                .font(theme::font_caption())
                .color(p.text_2),
        );
        right_row_sized(ui, 20.0, |ui| {
            let mut text = RichText::new(value)
                .font(theme::font_body_s())
                .color(p.text_1);
            if mono {
                text = text.monospace();
            }
            ui.label(text);
        });
    });
}

/// 空状态（v2 §6.12）：56×56 `surface_2` 圆角方（r16）+ 28 图标 `text_3` →
/// 16 → 标题 14 Semibold → 6 → 说明 13 `text_2`（最大宽 320，居中）。
pub fn empty_state(ui: &mut Ui, icon: Icon, title: &str, hint: &str) {
    let p = palette(ui.style());
    ui.vertical_centered(|ui| {
        ui.add_space(48.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(56.0), Sense::hover());
        ui.painter()
            .rect_filled(rect, CornerRadius::same(R_LG), p.surface_2);
        icons::paint(
            ui.painter(),
            Rect::from_center_size(rect.center(), Vec2::splat(28.0)),
            icon,
            p.text_3,
            1.6,
        );
        ui.add_space(16.0);
        ui.label(RichText::new(title).font(theme::font_h3()).color(p.text_1));
        ui.add_space(6.0);
        let w = ui.available_width().min(320.0);
        ui.allocate_ui_with_layout(Vec2::new(w, 0.0), Layout::top_down(Align::Center), |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(hint)
                        .font(theme::font_body_s())
                        .color(p.text_2),
                )
                .wrap(),
            );
        });
        ui.add_space(48.0);
    });
}

/// Modal 标题行：16 Semibold + 右上 28 图标按钮（Ghost）；返回是否点了关闭。
pub fn modal_title(ui: &mut Ui, title: &str) -> bool {
    let p = palette(ui.style());
    let mut closed = false;
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        Vec2::new(width, 32.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.label(
                RichText::new(title)
                    .font(icons::heading_font(16.0))
                    .color(p.text_1),
            );
            right_row_sized(ui, 28.0, |ui| {
                if icon_button_sized(ui, Icon::Close, 28.0, "关闭").clicked() {
                    closed = true;
                }
            });
        },
    );
    closed
}

// ── 设置分组卡 / 设置行（v2 §6.17 / §6.18） ───────────────────────────────────

/// 设置分组卡：`group_frame`（同 L1 卡但 padding 0）+ 52/64 高标题行 + 满宽分隔线。
///
/// 行自带左右 20 内边距（[`settings_row`] / [`switch_row`]），分隔线才能从卡片左缘画到右缘。
pub fn settings_group_card<R>(
    ui: &mut Ui,
    icon: Option<Icon>,
    title: &str,
    subtitle: Option<&str>,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    let p = palette(ui.style());
    theme::group_frame(ui.style())
        .show(ui, |ui| {
            let width = ui.available_width();
            let left = 20.0;
            // 卡片标题与行标签左对齐（都在 padding 20 的同一竖线上）：不再在标题前放图标砖，
            // 否则标题比行标签右移 38px，设置页读起来是两条错开的左缘。图标只保留给调用方签名，
            // 语义交给标题本身。
            let _ = icon;
            // 卡头标题 +（可选）副标题在 52/64 高的卡头里**垂直居中**：`new_child` + 纵向布局
            // 会把内容压在头顶（52 高只剩上面一行字，下面一片空），这里用 galley 实测高度算
            // 居中起点；副标题按卡内宽换行，换行后卡头随内容长高（底 8px 留白不压分隔线）。
            let text_w = (width - left * 2.0).max(80.0);
            let title_galley =
                ui.painter()
                    .layout_no_wrap(title.to_owned(), theme::font_h3(), p.text_1);
            let sub_galley = subtitle.map(|subtitle| {
                ui.painter()
                    .layout(subtitle.to_owned(), theme::font_caption(), p.text_2, text_w)
            });
            let title_h = title_galley.size().y;
            let (sub_gap, sub_h) = sub_galley
                .as_ref()
                .map_or((0.0, 0.0), |g| (4.0, g.size().y));
            let content_h = title_h + sub_gap + sub_h;
            let base_h: f32 = if subtitle.is_some() { 64.0 } else { 52.0 };
            let header_h = base_h.max(content_h + 24.0);
            let (rect, _) = ui.allocate_exact_size(Vec2::new(width, header_h), Sense::hover());
            let top = rect.center().y - content_h / 2.0;
            ui.painter()
                .galley(Pos2::new(rect.left() + left, top), title_galley, p.text_1);
            if let Some(galley) = sub_galley {
                ui.painter().galley(
                    Pos2::new(rect.left() + left, top + title_h + sub_gap),
                    galley,
                    p.text_2,
                );
            }
            divider(ui);
            add(ui)
        })
        .inner
}

/// 设置行（v2 §6.18 / 02 §2.1）：行宽 ≥ 520 左右两列（左标题 14 Semibold + 说明 12
/// `text_2`（上 4，max 460）；右列控件宽 220 右对齐贴卡 padding 20）；行宽 < 520 时上下
/// 堆叠（标题/说明在上、控件占满卡内宽），行高 56 起、随说明换行自适应。
///
/// 右列使用 `right_to_left` 布局：闭包里**先加的在最右**（与 `slider_row` / `select_row`
/// 的约定一致）。`add` 收到的子 UI 可用宽 = 右列宽（宽列 220 / 堆叠 = 卡内宽）。
pub fn settings_row<R>(
    ui: &mut Ui,
    title: &str,
    subtitle: Option<&str>,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    let p = palette(ui.style());
    let width = ui.available_width().max(120.0);
    let pad_x = 20.0;
    let content_w = (width - pad_x * 2.0).max(60.0);
    if settings_rows_stacked(width) {
        // 堆叠（02 §2.1）：标题/说明在上（最大宽 460），控件在下占满卡内宽；高度自适应。
        return ui
            .allocate_ui_with_layout(Vec2::new(width, 0.0), Layout::top_down(Align::Min), |ui| {
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.add_space(pad_x);
                    ui.vertical(|ui| {
                        ui.set_max_width(content_w.min(460.0));
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.label(RichText::new(title).font(theme::font_h3()).color(p.text_1));
                        if let Some(subtitle) = subtitle {
                            ui.add_space(4.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(subtitle)
                                        .font(theme::font_caption())
                                        .color(p.text_2),
                                )
                                .wrap(),
                            );
                        }
                    });
                });
                ui.add_space(8.0);
                let out = ui.horizontal(|ui| {
                    ui.add_space(pad_x);
                    ui.allocate_ui_with_layout(
                        Vec2::new(content_w, 34.0),
                        Layout::right_to_left(Align::Center),
                        |ui| add(ui),
                    )
                    .inner
                });
                ui.add_space(12.0);
                out.inner
            })
            .inner;
    }
    let ctrl_w = 220.0_f32.min((content_w - 16.0).max(80.0));
    let text_w = (content_w - ctrl_w - 16.0).clamp(80.0, 460.0);
    // 先量后分配：说明在窄列里会换行，固定 56 高会把它裁掉（行高 56 起自适应）。
    let title_font = theme::font_h3();
    let title_galley = ui
        .painter()
        .layout_no_wrap(title.to_owned(), title_font, p.text_1);
    let title_h = title_galley.size().y;
    let sub_galley = subtitle.map(|text| {
        let mut job = egui::text::LayoutJob::default();
        job.wrap.max_width = text_w;
        job.append(
            text,
            0.0,
            egui::TextFormat {
                font_id: theme::font_caption(),
                color: p.text_2,
                ..Default::default()
            },
        );
        ui.painter().layout_job(job)
    });
    let text_h = title_h + sub_galley.as_ref().map_or(0.0, |g| 4.0 + g.size().y);
    let row_h = (text_h + 24.0).max(56.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::hover());
    let text_x = rect.left() + pad_x;
    let top = rect.center().y - text_h / 2.0;
    ui.painter()
        .galley(Pos2::new(text_x, top), title_galley, p.text_1);
    if let Some(galley) = sub_galley {
        ui.painter()
            .galley(Pos2::new(text_x, top + title_h + 4.0), galley, p.text_2);
    }
    let ctrl_rect = Rect::from_min_size(
        Pos2::new(rect.right() - pad_x - ctrl_w, rect.top()),
        Vec2::new(ctrl_w, row_h),
    );
    let mut ctrl_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(ctrl_rect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    add(&mut ctrl_ui)
}

// ── 开关（Switch）与开关行（v2 §6.5） ─────────────────────────────────────────

/// 画一枚开关（轨道 40×24 r12，滑块 ⌀18 白，160ms cubic-in-out 自管滑行）。
fn paint_switch(
    ui: &mut Ui,
    id: Id,
    rect: Rect,
    on: bool,
    hovered: bool,
    enabled: bool,
    p: &Palette,
) {
    let knob_t = ease_value(
        ui,
        id.with("knob"),
        if on { 1.0 } else { 0.0 },
        motion::dur::EXPAND,
        Curve::CubicInOut,
    );
    let hover_t =
        ui.ctx()
            .animate_bool_with_time(id.with("hover"), hovered && enabled, motion::dur::FAST);
    let off = motion::lerp_color(p.toggle_off, p.toggle_off_hover, hover_t);
    let on_color = motion::lerp_color(p.accent_fill, p.accent_fill_hover, hover_t);
    let track = if enabled {
        motion::lerp_color(off, on_color, knob_t)
    } else {
        p.surface_2
    };
    ui.painter()
        .rect_filled(rect, CornerRadius::same(12), track);
    let radius = 9.0;
    let off_x = rect.left() + 3.0 + radius;
    let on_x = rect.right() - 3.0 - radius;
    let knob_x = off_x + (on_x - off_x) * knob_t;
    let knob_color = if enabled {
        Color32::WHITE
    } else {
        with_alpha(Color32::from_rgb(0x9A, 0xA0, 0xAE), 153)
    };
    ui.painter()
        .circle_filled(Pos2::new(knob_x, rect.center().y), radius, knob_color);
}

/// 开关（独立控件，40×24）。
pub fn toggle(ui: &mut Ui, value: &mut bool) -> Response {
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(40.0, 24.0), Sense::click());
    let p = palette(ui.style());
    let enabled = ui.is_enabled();
    if resp.clicked() && enabled {
        *value = !*value;
        resp.mark_changed();
    }
    let hovered = resp.hovered();
    paint_switch(ui, resp.id, rect, *value, hovered, enabled, &p);
    focus_ring(ui, &resp, 12, &p);
    resp
}

/// 开关 + 标题/说明的整行（整行可点）；返回是否变化。
pub fn switch_row(ui: &mut Ui, title: &str, subtitle: Option<&str>, value: &mut bool) -> bool {
    switch_row_inner(ui, title, subtitle, None, value)
}

/// 同 [`switch_row`]，但可以在说明尾部追加一段**警告色**文字（如「环境变量强制关闭」）。
///
/// 说明是单个 `LayoutJob`，警告段跟在说明后面并随换行一起流动，不会自己占一行。
pub fn switch_row_with_note(
    ui: &mut Ui,
    title: &str,
    subtitle: Option<&str>,
    note: Option<&str>,
    value: &mut bool,
) -> bool {
    switch_row_inner(ui, title, subtitle, note, value)
}

/// 说明文字（可带警告色尾注）的换行布局。
fn layout_subtitle(
    ui: &Ui,
    text: &str,
    note: Option<&str>,
    max_width: f32,
    p: &Palette,
) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = max_width;
    let font = theme::font_caption();
    job.append(
        text,
        0.0,
        egui::TextFormat {
            font_id: font.clone(),
            color: p.text_2,
            ..Default::default()
        },
    );
    if let Some(note) = note {
        job.append(
            note,
            0.0,
            egui::TextFormat {
                font_id: font,
                color: p.warn_text,
                ..Default::default()
            },
        );
    }
    ui.painter().layout_job(job)
}

fn switch_row_inner(
    ui: &mut Ui,
    title: &str,
    subtitle: Option<&str>,
    note: Option<&str>,
    value: &mut bool,
) -> bool {
    let p = palette(ui.style());
    let enabled = ui.is_enabled();
    let width = ui.available_width().max(120.0);
    let pad_x = 20.0;
    let text_w = (width - pad_x * 2.0 - 40.0 - 16.0).clamp(60.0, 460.0);
    // 先量后分配：副标题可能换行，固定 56 高会把它裁掉。
    let title_galley = ui
        .painter()
        .layout_no_wrap(title.to_owned(), theme::font_h3(), p.text_1);
    let sub_galley = subtitle.map(|text| layout_subtitle(ui, text, note, text_w, &p));
    let title_h = title_galley.size().y;
    let sub_h = sub_galley.as_ref().map_or(0.0, |g| g.size().y);
    let content_h = title_h + if subtitle.is_some() { 4.0 + sub_h } else { 0.0 };
    let height = (content_h + 24.0).max(56.0);
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let top = rect.top() + (height - content_h) / 2.0;
    let x = rect.left() + pad_x;
    ui.painter()
        .galley(Pos2::new(x, top), title_galley, p.text_1);
    if let Some(galley) = sub_galley {
        ui.painter()
            .galley(Pos2::new(x, top + title_h + 4.0), galley, p.text_2);
    }
    let track = Rect::from_min_size(
        Pos2::new(rect.right() - pad_x - 40.0, rect.center().y - 12.0),
        Vec2::new(40.0, 24.0),
    );
    let hovered = resp.hovered() && enabled;
    paint_switch(ui, resp.id, track, *value, hovered, enabled, &p);
    if resp.has_focus() {
        paint_focus_ring(ui.painter(), track, 12, &p);
    }
    if resp.clicked() && enabled {
        *value = !*value;
        resp.mark_changed();
        return true;
    }
    false
}

// ── 分段控件（v2 §6.6） ───────────────────────────────────────────────────────

/// 分段控件（2–5 项）：容器高 34 r10 `surface_2`；滑块高 28 r8（浅 `card` + shadow_1，
/// 深 `#2A2D36` + 1px `border`）；文字 13 Semibold 同字重绘制（选中不换字重，宽度不抖）。
pub fn segmented<T: Copy + PartialEq>(ui: &mut Ui, current: T, options: &[(T, &str)]) -> Option<T> {
    segmented_impl(ui, current, options, 34.0, 13.0, 44.0, R_MD, R_SM)
}

/// 紧凑分段控件：高 30 r8、文字 12、滑块高 24 r6。
pub fn segmented_compact<T: Copy + PartialEq>(
    ui: &mut Ui,
    current: T,
    options: &[(T, &str)],
) -> Option<T> {
    segmented_impl(ui, current, options, 30.0, 12.0, 40.0, R_SM, R_XS)
}

#[expect(
    clippy::too_many_arguments,
    reason = "段控六个尺寸参数同属一张规格表，收成结构体反而让调用点看不出含义"
)]
fn segmented_impl<T: Copy + PartialEq>(
    ui: &mut Ui,
    current: T,
    options: &[(T, &str)],
    height: f32,
    font_size: f32,
    min_item: f32,
    container_r: u8,
    thumb_r: u8,
) -> Option<T> {
    if options.is_empty() {
        return None;
    }
    let p = palette(ui.style());
    let n = options.len() as f32;
    let avail = ui.available_width().max(min_item * n + 6.0);
    let item_w = ((avail - 6.0) / n).max(min_item);
    let total_w = item_w * n + 6.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, height), Sense::click());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(container_r), p.surface_2);
    let inner = rect.shrink(3.0);
    let selected = options
        .iter()
        .position(|(value, _)| *value == current)
        .unwrap_or(0);
    let target_x = inner.left() + item_w * selected as f32;
    let x = ease_value(ui, resp.id.with("x"), target_x, 0.14, Curve::CubicOut);
    let w = ease_value(ui, resp.id.with("w"), item_w, 0.14, Curve::CubicOut);
    let thumb = Rect::from_min_size(Pos2::new(x, inner.top()), Vec2::new(w, inner.height()));
    let thumb_radius = CornerRadius::same(thumb_r);
    if p.dark {
        ui.painter()
            .rect_filled(thumb, thumb_radius, Color32::from_rgb(0x2A, 0x2D, 0x36));
        ui.painter().rect_stroke(
            thumb,
            thumb_radius,
            Stroke::new(1.0_f32, p.border),
            StrokeKind::Inside,
        );
    } else {
        ui.painter().add(egui::Shape::Rect(
            shadow_1(&p).as_shape(thumb, thumb_radius),
        ));
        ui.painter().rect_filled(thumb, thumb_radius, p.card);
    }
    let font = icons::heading_font(font_size);
    let pointer = ui.ctx().input(|i| i.pointer.interact_pos());
    let mut picked = None;
    for (i, (value, label)) in options.iter().enumerate() {
        let item_rect = Rect::from_min_size(
            Pos2::new(inner.left() + item_w * i as f32, inner.top()),
            Vec2::new(item_w, inner.height()),
        );
        let is_sel = i == selected;
        let hovered = pointer.is_some_and(|pos| item_rect.contains(pos)) && resp.hovered();
        let color = if is_sel || hovered {
            p.text_1
        } else {
            p.text_2
        };
        ui.painter().text(
            item_rect.center(),
            egui::Align2::CENTER_CENTER,
            *label,
            font.clone(),
            color,
        );
        if hovered && !is_sel && resp.clicked() {
            picked = Some(*value);
        }
    }
    focus_ring(ui, &resp, container_r, &p);
    picked
}

// ── 顶部 Underline 标签页（v2 §6.9 / 02 §2.1） ───────────────────────────────

/// 顶部 Underline 标签页：行高 38、文字 13.5；未选 `text_2`、选中 `text_1` + 2px `accent`
/// 下划条（宽 = 文字宽 + 16）；hover `text_1`；底部 1px `divider`；溢出横滚（6px 浮条）。
///
/// 用于设置页窄档（可用宽 < 660）的分类切换。返回被点中的新值。
pub fn underline_tabs<T: Copy + PartialEq>(
    ui: &mut Ui,
    id: impl std::hash::Hash,
    current: T,
    options: &[(T, &str)],
) -> Option<T> {
    let p = palette(ui.style());
    let mut picked = None;
    ui.scope(|ui| {
        // 横向浮条同样走 v2 滚动样式（页面上已被全局样式覆盖，这里再保险一次）。
        ui.spacing_mut().scroll = theme::scroll_style();
        egui::ScrollArea::horizontal()
            .id_salt(id)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    // 项间 2px + 每项左右 14px 内边距：文字之间约 30px 留白，扫读时能分开
                    // 「无人值守」这类 4 字项与邻项，又保持单行不换行。
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let font = theme::font_label();
                    for (value, label) in options {
                        let galley = ui.painter().layout_no_wrap(
                            (*label).to_owned(),
                            font.clone(),
                            Color32::WHITE,
                        );
                        let item_w = galley.size().x + 28.0;
                        let (rect, resp) =
                            ui.allocate_exact_size(Vec2::new(item_w, 38.0), Sense::click());
                        let selected = *value == current;
                        let color = if selected || resp.hovered() {
                            p.text_1
                        } else {
                            p.text_2
                        };
                        if resp.hovered() && !selected {
                            // 悬停只铺一层极淡的圆角底，不抢选中态的 2px 下划线。
                            ui.painter().rect_filled(
                                Rect::from_min_max(
                                    Pos2::new(rect.left() + 2.0, rect.top() + 3.0),
                                    Pos2::new(rect.right() - 2.0, rect.bottom() - 4.0),
                                ),
                                CornerRadius::same(R_SM),
                                p.hover,
                            );
                        }
                        ui.painter().text(
                            Pos2::new(rect.center().x, rect.center().y - 1.0),
                            egui::Align2::CENTER_CENTER,
                            *label,
                            font.clone(),
                            color,
                        );
                        if selected {
                            // 下划条 = 文字宽 + 16，居中于项，2px 圆角（02 §2.1）。
                            let bar_w = galley.size().x + 16.0;
                            let bar = Rect::from_min_size(
                                Pos2::new(rect.center().x - bar_w / 2.0, rect.bottom() - 2.0),
                                Vec2::new(bar_w, 2.0),
                            );
                            ui.painter()
                                .rect_filled(bar, CornerRadius::same(1), p.accent);
                        }
                        focus_ring(ui, &resp, 0, &p);
                        if resp.clicked() {
                            picked = Some(*value);
                        }
                    }
                });
            });
    });
    divider(ui);
    picked
}

// ── 下拉选择（v2 §6.4：自绘触发器 + 弹层） ────────────────────────────────────

/// 设置行里的下拉选择：`settings_row` 包一个自绘触发器。
#[expect(
    dead_code,
    reason = "3C 面板改用 panel_select_row（紧凑行）；设置页下拉走 select_trigger 直调"
)]
pub fn select_row<T: Copy + PartialEq>(
    ui: &mut Ui,
    title: &str,
    subtitle: Option<&str>,
    current: T,
    options: &[(T, &str)],
) -> Option<T> {
    let mut picked = None;
    settings_row(ui, title, subtitle, |ui| {
        let (_, chosen) = select_trigger(ui, title, current, options);
        picked = chosen;
    });
    picked
}

/// 自绘下拉触发器 + 弹层。
///
/// 状态（开/关）存在 `ui.data_mut`（按 `id_salt` 分槽）：点触发器切换、点外部或 Esc 关闭；
/// 弹层是 `Order::Foreground` 的 `Area`，宽 = max(触发器宽, 168)，高 ≤ 300 内滚动。
#[expect(
    clippy::too_many_lines,
    reason = "触发器 + 弹层是同一个自管下拉的完整交互（开/关/点外/Esc），拆开只会重复传状态"
)]
fn select_trigger<T: Copy + PartialEq>(
    ui: &mut Ui,
    id_salt: &str,
    current: T,
    options: &[(T, &str)],
) -> (Response, Option<T>) {
    let p = palette(ui.style());
    let base = ui.make_persistent_id(("select", id_salt));
    let open_id = base.with("open");
    let mut open = ui.data_mut(|d| *d.get_temp_mut_or_insert_with(open_id, || false));
    // 占满右侧控件列：宽列 = 220（settings_row 右列）、堆叠/面板 = 卡内可用宽（02 §2.1）。
    let width = ui.available_width().max(90.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 34.0), Sense::click());
    let enabled = ui.is_enabled();
    if resp.clicked() && enabled {
        open = !open;
        ui.data_mut(|d| d.insert_temp(open_id, open));
    }
    let radius = CornerRadius::same(R_MD);
    ui.painter().rect_filled(rect, radius, p.sunken);
    let border = if open {
        p.accent
    } else if resp.hovered() {
        p.border_strong
    } else {
        p.border
    };
    let border_w: f32 = if open { 1.5 } else { 1.0 };
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(border_w, border),
        StrokeKind::Inside,
    );
    if open {
        paint_focus_ring(ui.painter(), rect, R_MD, &p);
    }
    let selected_text = options
        .iter()
        .find(|(value, _)| *value == current)
        .map_or("", |(_, label)| *label);
    let font = theme::font_label();
    let text = truncate_to_width(ui.painter(), selected_text, &font, (width - 36.0).max(20.0));
    ui.painter().text(
        Pos2::new(rect.left() + 12.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        text,
        font,
        if enabled { p.text_1 } else { p.disabled },
    );
    let chevron = if open {
        Icon::ChevronUp
    } else {
        Icon::ChevronDown
    };
    icons::paint(
        ui.painter(),
        Rect::from_center_size(
            Pos2::new(rect.right() - 16.0, rect.center().y),
            Vec2::splat(14.0),
        ),
        chevron,
        p.text_3,
        1.5,
    );
    focus_ring(ui, &resp, R_MD, &p);

    if !open {
        // Id 必须在 `data_mut` **之前**算好：`data_mut` 持有 egui `Context` 的写锁，而
        // `select_popup_rect_id` 里的 `ctx.viewport_id()` 要拿同一把锁的读锁——在闭包里算就是
        // 自锁死（parking_lot RwLock 不可重入），任何带下拉的面板一打开整个 UI 就卡死。
        let popup_rect_id = select_popup_rect_id(ui.ctx());
        ui.ctx().data_mut(|d| d.remove::<Rect>(popup_rect_id));
        return (resp, None);
    }
    let popup_w = width.max(168.0);
    let popup_id = base.with("popup");
    let mut picked = None;
    let mut closed = false;
    let area = egui::Area::new(popup_id)
        .order(egui::Order::Foreground)
        .fixed_pos(Pos2::new(rect.left(), rect.bottom() + 4.0))
        .show(ui.ctx(), |ui| {
            egui::Frame::new()
                .fill(p.card)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(egui::Margin::symmetric(6, 6))
                .shadow(shadow_3(&p))
                .show(ui, |ui| {
                    ui.set_width(popup_w - 12.0);
                    egui::ScrollArea::vertical()
                        .id_salt(popup_id.with("scroll"))
                        .max_height(300.0)
                        .show(ui, |ui| {
                            for (value, label) in options {
                                let selected = *value == current;
                                let (row_rect, row_resp) = ui.allocate_exact_size(
                                    Vec2::new(ui.available_width(), 34.0),
                                    Sense::click(),
                                );
                                if selected {
                                    ui.painter().rect_filled(
                                        row_rect,
                                        CornerRadius::same(R_SM),
                                        p.selected,
                                    );
                                } else if row_resp.hovered() {
                                    ui.painter().rect_filled(
                                        row_rect,
                                        CornerRadius::same(R_SM),
                                        p.hover,
                                    );
                                }
                                let text_color = if selected { p.accent } else { p.text_1 };
                                ui.painter().text(
                                    Pos2::new(row_rect.left() + 10.0, row_rect.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    *label,
                                    theme::font_label(),
                                    text_color,
                                );
                                if selected {
                                    icons::paint(
                                        ui.painter(),
                                        Rect::from_center_size(
                                            Pos2::new(row_rect.right() - 16.0, row_rect.center().y),
                                            Vec2::splat(14.0),
                                        ),
                                        Icon::Check,
                                        p.accent,
                                        1.6,
                                    );
                                }
                                if row_resp.clicked() {
                                    if !selected {
                                        picked = Some(*value);
                                    }
                                    closed = true;
                                }
                            }
                        });
                });
        });
    // 记录弹层实测矩形：外层（控制中心面板）用它判断「点面板外关闭」——点下拉选项的弹层
    // 在面板矩形之外，不登记的话选中一项会被当成点外面，整块面板还没生效就关掉了。
    // Id 在 `data_mut` 之前算（见上方注释：闭包内取 `view_id()` 会自锁死）。
    let popup_rect_id = select_popup_rect_id(ui.ctx());
    ui.ctx()
        .data_mut(|d| d.insert_temp(popup_rect_id, area.response.rect));
    let pointer = ui.ctx().input(|i| i.pointer.interact_pos());
    let pressed = ui.ctx().input(|i| i.pointer.any_pressed());
    if pressed {
        if let Some(pos) = pointer {
            if !area.response.rect.contains(pos) && !rect.contains(pos) {
                closed = true;
            }
        }
    }
    if ui.ctx().input(|i| i.key_pressed(egui::Key::Escape)) {
        closed = true;
    }
    if closed {
        let popup_rect_id = select_popup_rect_id(ui.ctx());
        ui.data_mut(|d| d.insert_temp(open_id, false));
        ui.ctx().data_mut(|d| d.remove::<Rect>(popup_rect_id));
    }
    (resp, picked)
}

/// 自绘下拉弹层上一帧的实测矩形（`ctx.data` 临时槽，供外层浮层判断「点外面」时排除它）。
pub(crate) const SELECT_POPUP_RECT_KEY: &str = "v2_open_select_popup_rect";

/// 下拉弹层矩形临时槽的 Id：按 `viewport` 分开——egui 的 `Context::data` 跨视口共享，
/// 多开会话窗口各自打开下拉时，不分开的话一扇窗选中的弹层矩形会把另一扇窗的面板关掉。
fn select_popup_rect_id(ctx: &egui::Context) -> Id {
    Id::new((ctx.viewport_id(), SELECT_POPUP_RECT_KEY))
}

/// 当前打开的自绘下拉弹层矩形（没有弹层时为 `None`）。
#[must_use]
pub(crate) fn open_select_popup_rect(ctx: &egui::Context) -> Option<Rect> {
    // 同上：`select_popup_rect_id` 会取 `Context` 读锁，必须在 `data_mut`（写锁）之外先算好。
    let popup_rect_id = select_popup_rect_id(ctx);
    ctx.data_mut(|d| d.get_temp::<Rect>(popup_rect_id))
}

// ── 滑块（v2 §6.7） ───────────────────────────────────────────────────────────

/// 画一枚滑块（轨道高 4 r2、已填充 `accent`、手柄 ⌀14 `card` 底 + 2px `accent` 边）。
fn paint_slider(ui: &Ui, id: Id, rect: Rect, t: f32, pressed: bool, enabled: bool, p: &Palette) {
    let hover_t = ui.ctx().animate_bool_with_time(
        id.with("hover"),
        enabled && ui.rect_contains_pointer(rect),
        0.12,
    );
    let track_bg = if p.dark {
        Color32::from_rgb(0x23, 0x26, 0x2E)
    } else {
        Color32::from_rgb(0xE3, 0xE6, 0xEB)
    };
    let cy = rect.center().y;
    let left = rect.left() + 8.0;
    let right = rect.right() - 8.0;
    let span = (right - left).max(1.0);
    let t = t.clamp(0.0, 1.0);
    let track = Rect::from_min_max(Pos2::new(left, cy - 2.0), Pos2::new(right, cy + 2.0));
    ui.painter()
        .rect_filled(track, CornerRadius::same(2), track_bg);
    let fill_to = left + span * t;
    if fill_to > left + 0.5 {
        ui.painter().rect_filled(
            Rect::from_min_max(Pos2::new(left, cy - 2.0), Pos2::new(fill_to, cy + 2.0)),
            CornerRadius::same(2),
            if enabled { p.accent } else { p.disabled },
        );
    }
    let radius = 7.0 + 0.5 * hover_t;
    let border = if !enabled {
        p.disabled
    } else if pressed {
        p.accent_fill_pressed
    } else {
        p.accent
    };
    ui.painter().circle(
        Pos2::new(left + span * t, cy),
        radius,
        p.card,
        Stroke::new(2.0_f32, border),
    );
}

/// 通用滑块（f32 值）：返回值用于 `changed()` 判断。
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "v2 滑块通用入口留待 3B/3C 面板使用；本批仅 slider_row 在用"
    )
)]
pub fn slider(ui: &mut Ui, value: &mut f32, range: std::ops::RangeInclusive<f32>) -> Response {
    let p = palette(ui.style());
    let width = ui.available_width().clamp(120.0, 160.0);
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(width, 34.0), Sense::click_and_drag());
    let lo = *range.start();
    let hi = *range.end();
    let span = (hi - lo).max(f32::EPSILON);
    let mut t = ((*value - lo) / span).clamp(0.0, 1.0);
    let track_left = rect.left() + 8.0;
    let track_span = (rect.width() - 16.0).max(1.0);
    if let Some(pos) = resp.interact_pointer_pos() {
        if resp.dragged() || resp.clicked() {
            t = ((pos.x - track_left) / track_span).clamp(0.0, 1.0);
            let next = lo + t * span;
            if (next - *value).abs() > f32::EPSILON {
                *value = next;
                resp.mark_changed();
            }
        }
    }
    if resp.has_focus() {
        let step = span
            * if ui.input(|i| i.modifiers.shift) {
                0.1
            } else {
                0.01
            };
        if ui.input(|i| i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::ArrowUp)) {
            *value = (*value + step).min(hi);
            resp.mark_changed();
            t = ((*value - lo) / span).clamp(0.0, 1.0);
        }
        if ui.input(|i| i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::ArrowDown))
        {
            *value = (*value - step).max(lo);
            resp.mark_changed();
            t = ((*value - lo) / span).clamp(0.0, 1.0);
        }
    }
    paint_slider(
        ui,
        resp.id,
        rect,
        t,
        resp.is_pointer_button_down_on(),
        ui.is_enabled(),
        &p,
    );
    focus_ring(ui, &resp, R_SM, &p);
    resp
}

/// 设置行里的滑块：左侧标题/说明，右侧固定 52 宽数值（`Num` 12 `text_2` 右对齐）+ 滑块；
/// 返回是否变化。
#[expect(
    dead_code,
    reason = "3C 面板改用 panel_slider_row（紧凑行）；设置页滑块走 slider_row 的调用点已迁走"
)]
pub fn slider_row(
    ui: &mut Ui,
    title: &str,
    subtitle: Option<&str>,
    value: &mut u8,
    range: std::ops::RangeInclusive<u8>,
    suffix: &str,
    tip: &str,
) -> bool {
    let p = palette(ui.style());
    let mut changed = false;
    let lo = f32::from(*range.start());
    let hi = f32::from(*range.end());
    let span = (hi - lo).max(1.0);
    settings_row(ui, title, subtitle, |ui| {
        // right_to_left：先加的在最右 → 先画数值，再放滑块。
        let (val_rect, _) = ui.allocate_exact_size(Vec2::new(52.0, 34.0), Sense::hover());
        ui.painter().text(
            Pos2::new(val_rect.right() - 2.0, val_rect.center().y),
            egui::Align2::RIGHT_CENTER,
            format!("{value}{suffix}"),
            theme::font_num_s(),
            p.text_2,
        );
        let avail = ui.available_width();
        // 滑块宽度由剩余可用宽决定（宽列 220 → 160；堆叠行占满到卡右内缘）。
        let slider_w = avail.max(72.0);
        let (rect, mut resp) =
            ui.allocate_exact_size(Vec2::new(slider_w, 34.0), Sense::click_and_drag());
        let mut t = ((f32::from(*value) - lo) / span).clamp(0.0, 1.0);
        let track_left = rect.left() + 8.0;
        let track_span = (rect.width() - 16.0).max(1.0);
        if let Some(pos) = resp.interact_pointer_pos() {
            if resp.dragged() || resp.clicked() {
                t = ((pos.x - track_left) / track_span).clamp(0.0, 1.0);
                let raw = lo + t * span;
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "raw 落在 u8 的取值区间内（由 range 决定），四舍五入后不会越界"
                )]
                let next = raw.round().clamp(lo, hi) as u8;
                if next != *value {
                    *value = next;
                    resp.mark_changed();
                    changed = true;
                }
            }
        }
        if resp.has_focus() {
            let step: u8 = if ui.input(|i| i.modifiers.shift) {
                10
            } else {
                1
            };
            let key_up = ui.input(|i| {
                i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::ArrowUp)
            });
            let key_down = ui.input(|i| {
                i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::ArrowDown)
            });
            if key_up {
                let next = value.saturating_add(step).min(*range.end());
                if next != *value {
                    *value = next;
                    changed = true;
                }
            } else if key_down {
                let next = value.saturating_sub(step).max(*range.start());
                if next != *value {
                    *value = next;
                    changed = true;
                }
            }
            t = ((f32::from(*value) - lo) / span).clamp(0.0, 1.0);
        }
        paint_slider(
            ui,
            resp.id,
            rect,
            t,
            resp.is_pointer_button_down_on(),
            ui.is_enabled(),
            &p,
        );
        focus_ring(ui, &resp, R_SM, &p);
        tooltip(ui, &resp, tip);
    });
    changed
}

// ── 控制中心面板紧凑行（v2 §4.4 / 01 §6.23） ─────────────────────────────────

/// 面板行内 label 与右列控件的间距。
const PANEL_ROW_CTRL_GAP: f32 = 12.0;

/// 控制中心面板的紧凑行：左 label 13 `text_1` + 可选说明 12 `text_2`（行高 16），
/// 右列控件宽 `ctrl_w` 右对齐；行高 36 起、说明换行时自适应。
///
/// 为什么不用 `settings_row`：设置行的断点是「可用宽 < 520 上下堆叠」，而面板内宽只有 328——
/// 面板需要的是**永远左右两列**的紧凑行（02 §4.4）。
fn panel_row<R>(
    ui: &mut Ui,
    label: &str,
    note: Option<&str>,
    ctrl_w: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    let p = palette(ui.style());
    let width = ui.available_width().max(120.0);
    let text_w = (width - ctrl_w - PANEL_ROW_CTRL_GAP).max(60.0);
    let title_galley =
        ui.painter()
            .layout_no_wrap(label.to_owned(), theme::font_body_s(), p.text_1);
    let title_h = title_galley.size().y;
    let note_galley = note.map(|text| layout_subtitle(ui, text, None, text_w, &p));
    let note_h = note_galley.as_ref().map_or(0.0, |g| g.size().y.max(16.0));
    let content_h = title_h + if note.is_some() { 2.0 + note_h } else { 0.0 };
    let row_h = (content_h + 12.0).max(36.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::hover());
    let top = rect.center().y - content_h / 2.0;
    ui.painter()
        .galley(Pos2::new(rect.left(), top), title_galley, p.text_1);
    if let Some(galley) = note_galley {
        ui.painter().galley(
            Pos2::new(rect.left(), top + title_h + 2.0),
            galley,
            p.text_2,
        );
    }
    let ctrl_rect = Rect::from_min_size(
        Pos2::new(rect.right() - ctrl_w, rect.top()),
        Vec2::new(ctrl_w, row_h),
    );
    let mut ctrl = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(ctrl_rect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    add(&mut ctrl)
}

/// 面板紧凑行（内容自定，如帧率分段控件）。
pub fn panel_custom_row<R>(
    ui: &mut Ui,
    label: &str,
    note: Option<&str>,
    ctrl_w: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    panel_row(ui, label, note, ctrl_w, add)
}

/// 面板开关行：整行可点，右列 40×24 开关；label 13、说明 12。
///
/// 禁用态由外部 `add_enabled_ui` 控制（`ui.is_enabled()` 为假时画禁用轨/滑块且不响应点击）。
pub fn panel_switch_row(ui: &mut Ui, label: &str, note: Option<&str>, value: &mut bool) -> bool {
    let p = palette(ui.style());
    let enabled = ui.is_enabled();
    let width = ui.available_width().max(120.0);
    let text_w = width;
    let title_galley =
        ui.painter()
            .layout_no_wrap(label.to_owned(), theme::font_body_s(), p.text_1);
    let title_h = title_galley.size().y;
    let note_galley = note.map(|text| layout_subtitle(ui, text, None, text_w, &p));
    let note_h = note_galley.as_ref().map_or(0.0, |g| g.size().y.max(16.0));
    let content_h = title_h + if note.is_some() { 2.0 + note_h } else { 0.0 };
    let row_h = (content_h + 12.0).max(36.0);
    let (rect, mut resp) = ui.allocate_exact_size(
        Vec2::new(width, row_h),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    if enabled && resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(R_SM), p.hover);
    }
    let top = rect.center().y - content_h / 2.0;
    ui.painter()
        .galley(Pos2::new(rect.left(), top), title_galley, p.text_1);
    if let Some(galley) = note_galley {
        ui.painter().galley(
            Pos2::new(rect.left(), top + title_h + 2.0),
            galley,
            p.text_2,
        );
    }
    // 开关与标题首行垂直居中（而不是整行居中）：说明文字可以占满整行宽度，不被 40px 控件列挤窄。
    let track = Rect::from_min_size(
        Pos2::new(rect.right() - 40.0, top + title_h * 0.5 - 12.0),
        Vec2::new(40.0, 24.0),
    );
    paint_switch(
        ui,
        resp.id,
        track,
        *value,
        resp.hovered() && enabled,
        enabled,
        &p,
    );
    if resp.has_focus() {
        paint_focus_ring(ui.painter(), track, 12, &p);
    }
    if resp.clicked() && enabled {
        *value = !*value;
        resp.mark_changed();
        return true;
    }
    false
}

/// 面板下拉行：左 label/说明 + 右列自绘下拉（宽 `ctrl_w`）；禁用时用 `disabled_tip` 说明。
#[expect(
    clippy::too_many_arguments,
    reason = "面板下拉行要带 label / 说明 / 当前值 / 选项 / 列宽 / 禁用态与两段 tooltip；收结构体反而让调用点更长"
)]
pub fn panel_select_row<T: Copy + PartialEq>(
    ui: &mut Ui,
    label: &str,
    note: Option<&str>,
    current: T,
    options: &[(T, &str)],
    ctrl_w: f32,
    enabled: bool,
    tip: &str,
    disabled_tip: &str,
) -> Option<T> {
    let (resp, picked) = panel_row(ui, label, note, ctrl_w, |ui| {
        ui.add_enabled_ui(enabled, |ui| select_trigger(ui, label, current, options))
            .inner
    });
    tooltip_or_disabled(ui, &resp, enabled, tip, disabled_tip);
    picked
}

/// 面板滑杆行：左 label/说明 + 右列固定 52 宽数值（`NumS` 12）+ 滑杆（占满 200 列剩余宽）；
/// 禁用时保留数值但不响应，并用 `disabled_tip` 说明。返回是否变化。
#[expect(
    clippy::too_many_arguments,
    reason = "面板滑杆行与 `panel_select_row` 同构（label / 说明 / 范围 / 后缀 / 禁用原因）；收结构体反而让调用点更长"
)]
pub fn panel_slider_row(
    ui: &mut Ui,
    label: &str,
    note: Option<&str>,
    value: &mut u8,
    range: std::ops::RangeInclusive<u8>,
    suffix: &str,
    enabled: bool,
    tip: &str,
    disabled_tip: &str,
) -> bool {
    let p = palette(ui.style());
    let lo = f32::from(*range.start());
    let hi = f32::from(*range.end());
    let span = (hi - lo).max(1.0);
    let (resp, changed) = panel_row(ui, label, note, 200.0, |ui| {
        // right_to_left：先加的在最右 → 先画数值，再放滑块。
        let (val_rect, _) = ui.allocate_exact_size(Vec2::new(52.0, 34.0), Sense::hover());
        ui.painter().text(
            Pos2::new(val_rect.right() - 2.0, val_rect.center().y),
            egui::Align2::RIGHT_CENTER,
            format!("{value}{suffix}"),
            theme::font_num_s(),
            if enabled { p.text_2 } else { p.disabled },
        );
        let avail = ui.available_width();
        let slider_w = avail.max(72.0);
        let sense = if enabled {
            Sense::click_and_drag()
        } else {
            Sense::hover()
        };
        let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(slider_w, 34.0), sense);
        let mut t = ((f32::from(*value) - lo) / span).clamp(0.0, 1.0);
        let track_left = rect.left() + 8.0;
        let track_span = (rect.width() - 16.0).max(1.0);
        let mut changed = false;
        if enabled {
            if let Some(pos) = resp.interact_pointer_pos() {
                if resp.dragged() || resp.clicked() {
                    t = ((pos.x - track_left) / track_span).clamp(0.0, 1.0);
                    let raw = lo + t * span;
                    #[expect(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "raw 落在 u8 的取值区间内（由 range 决定），四舍五入后不会越界"
                    )]
                    let next = raw.round().clamp(lo, hi) as u8;
                    if next != *value {
                        *value = next;
                        resp.mark_changed();
                        changed = true;
                    }
                }
            }
            if resp.has_focus() {
                let step: u8 = if ui.input(|i| i.modifiers.shift) {
                    10
                } else {
                    1
                };
                let key_up = ui.input(|i| {
                    i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::ArrowUp)
                });
                let key_down = ui.input(|i| {
                    i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::ArrowDown)
                });
                if key_up {
                    let next = value.saturating_add(step).min(*range.end());
                    if next != *value {
                        *value = next;
                        changed = true;
                    }
                } else if key_down {
                    let next = value.saturating_sub(step).max(*range.start());
                    if next != *value {
                        *value = next;
                        changed = true;
                    }
                }
                t = ((f32::from(*value) - lo) / span).clamp(0.0, 1.0);
            }
        }
        paint_slider(
            ui,
            resp.id,
            rect,
            t,
            enabled && resp.is_pointer_button_down_on(),
            enabled,
            &p,
        );
        if resp.has_focus() {
            focus_ring(ui, &resp, R_SM, &p);
        }
        (resp, changed)
    });
    tooltip_or_disabled(ui, &resp, enabled, tip, disabled_tip);
    changed
}

// ── 输入框（v2 §6.3） ─────────────────────────────────────────────────────────

/// 输入框外观（背景 + 边）：`sunken` + 1px `border`；hover 边 → `border_strong`；
/// 聚焦边 1.5px `accent` + 2px `focus_ring`（由调用方追加）。
fn paint_input_bg(
    painter: &egui::Painter,
    idx: egui::layers::ShapeIdx,
    rect: Rect,
    focused: bool,
    hovered: bool,
    enabled: bool,
    p: &Palette,
) {
    let border = if !enabled {
        p.divider
    } else if focused {
        p.accent
    } else if hovered {
        p.border_strong
    } else {
        p.border
    };
    let stroke_w: f32 = if focused { 1.5 } else { 1.0 };
    let shape = egui::Shape::Rect(egui::epaint::RectShape::new(
        rect,
        CornerRadius::same(R_MD),
        p.sunken,
        Stroke::new(stroke_w, border),
        StrokeKind::Inside,
    ));
    painter.set(idx, shape);
}

/// 单行输入框（高 34，r10，padding x 12，文字 14 `text_1`，placeholder `text_3`）。
pub fn text_field(ui: &mut Ui, value: &mut String, hint: &str, width: f32) -> Response {
    text_field_impl(ui, value, hint, width, false)
}

/// 密码 / Token 输入框；`masked` 为真时显示为圆点。
pub fn password_field(
    ui: &mut Ui,
    value: &mut String,
    hint: &str,
    width: f32,
    masked: bool,
) -> Response {
    text_field_impl(ui, value, hint, width, masked)
}

fn text_field_impl(
    ui: &mut Ui,
    value: &mut String,
    hint: &str,
    width: f32,
    masked: bool,
) -> Response {
    let p = palette(ui.style());
    let enabled = ui.is_enabled();
    let w = width.min(ui.available_width()).max(48.0);
    let (rect, container) = ui.allocate_exact_size(Vec2::new(w, 34.0), Sense::hover());
    // 先占一个占位形状，等 TextEdit 给出聚焦态后回填底色/描边（保证画在文字之下）。
    let bg_idx = ui.painter().add(egui::Shape::Noop);
    let inner = rect.shrink2(Vec2::new(12.0, 7.0));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::left_to_right(Align::Center)),
    );
    let color = if enabled { p.text_1 } else { p.disabled };
    let resp = child.add(
        egui::TextEdit::singleline(value)
            .frame(false)
            .password(masked)
            .text_color(color)
            .hint_text(RichText::new(hint).font(theme::font_body()).color(p.text_3))
            .desired_width(f32::INFINITY),
    );
    let focused = resp.has_focus();
    let hovered = container.hovered() || resp.hovered();
    paint_input_bg(ui.painter(), bg_idx, rect, focused, hovered, enabled, &p);
    if focused {
        paint_focus_ring(ui.painter(), rect, R_MD, &p);
    }
    resp
}

/// 搜索框：高 34，左图标 Search 16（x=12），文字左 padding 36，右侧清除按钮 20×20
/// （有内容且 hover / 聚焦时出现），底 `sunken`，r10。
pub fn search_field(ui: &mut Ui, text: &mut String, hint: &str) -> Response {
    let p = palette(ui.style());
    let w = ui.available_width().max(140.0);
    let (rect, container) = ui.allocate_exact_size(Vec2::new(w, 34.0), Sense::hover());
    let bg_idx = ui.painter().add(egui::Shape::Noop);
    icons::paint(
        ui.painter(),
        Rect::from_center_size(
            Pos2::new(rect.left() + 20.0, rect.center().y),
            Vec2::splat(16.0),
        ),
        Icon::Search,
        p.text_3,
        1.6,
    );
    let inner = Rect::from_min_max(
        Pos2::new(rect.left() + 36.0, rect.top() + 7.0),
        Pos2::new(rect.right() - 28.0, rect.bottom() - 7.0),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::left_to_right(Align::Center)),
    );
    let resp = child.add(
        egui::TextEdit::singleline(text)
            .frame(false)
            .text_color(p.text_1)
            .hint_text(RichText::new(hint).font(theme::font_body()).color(p.text_3))
            .desired_width(f32::INFINITY),
    );
    let focused = resp.has_focus();
    let hovered = container.hovered() || resp.hovered();
    paint_input_bg(
        ui.painter(),
        bg_idx,
        rect,
        focused,
        hovered,
        ui.is_enabled(),
        &p,
    );
    if focused {
        paint_focus_ring(ui.painter(), rect, R_MD, &p);
    }
    // 清除按钮：只在有内容且（容器 hover 或聚焦）时显示。
    if !text.is_empty() && (hovered || focused) {
        let clear_rect = Rect::from_center_size(
            Pos2::new(rect.right() - 16.0, rect.center().y),
            Vec2::splat(20.0),
        );
        let clear_id = container.id.with("clear");
        let clear = ui.interact(clear_rect, clear_id, Sense::click());
        if clear.hovered() {
            ui.painter()
                .rect_filled(clear_rect, CornerRadius::same(R_XS), p.hover);
        }
        icons::paint(
            ui.painter(),
            Rect::from_center_size(clear_rect.center(), Vec2::splat(12.0)),
            Icon::Close,
            if clear.hovered() { p.text_1 } else { p.text_2 },
            1.6,
        );
        if clear.clicked() {
            text.clear();
        }
    }
    resp
}

// ── 按钮（v2 §6.2） ───────────────────────────────────────────────────────────

/// 由高度决定（圆角, 水平内边距, 图标尺寸）：Lg 44→12/20/18、Md 34→10/14/16、Sm 28→8/10/14。
fn button_metrics(height: f32) -> (u8, f32, f32) {
    if height >= 40.0 {
        (12, 20.0, 18.0)
    } else if height >= 31.0 {
        (10, 14.0, 16.0)
    } else {
        (8, 10.0, 14.0)
    }
}

/// 按钮（Md 34，主/次用 14 Semibold，幽灵/危险/链接用 13.5 Regular）。
pub fn button(ui: &mut Ui, label: &str, icon: Option<Icon>, kind: ButtonKind) -> Response {
    let font_size = match kind {
        ButtonKind::Primary | ButtonKind::Secondary | ButtonKind::DangerSolid => 14.0,
        ButtonKind::Ghost | ButtonKind::Danger | ButtonKind::Link => 13.5,
    };
    button_sized(ui, label, icon, kind, 34.0, font_size)
}

/// 可指定高度与字号的按钮（Lg 44 / Md 34 / Sm 28）。
///
/// 主/次/危险实底用 Semibold（`heading_font`），其余用正文字重；**不带投影与渐变**
/// （v2 §6.2 结论：渐变只保留在 app mark 与托盘图标）。
#[expect(
    clippy::too_many_lines,
    reason = "六种按钮变体共用同一套量宽/内容居中/焦点环；拆成六个函数会让变体表与形状对不上"
)]
pub fn button_sized(
    ui: &mut Ui,
    label: &str,
    icon: Option<Icon>,
    kind: ButtonKind,
    height: f32,
    font_size: f32,
) -> Response {
    let p = palette(ui.style());
    let enabled = ui.is_enabled();
    let (radius, pad_x, icon_size) = button_metrics(height);
    let strong = matches!(
        kind,
        ButtonKind::Primary | ButtonKind::Secondary | ButtonKind::DangerSolid
    );
    let font = if strong {
        icons::heading_font(font_size)
    } else {
        FontId::new(font_size, egui::FontFamily::Proportional)
    };
    let text_w = if label.is_empty() {
        0.0
    } else {
        ui.painter()
            .layout_no_wrap(label.to_owned(), font.clone(), Color32::WHITE)
            .size()
            .x
    };
    let has_icon = icon.is_some();
    let gap = if has_icon && !label.is_empty() {
        6.0
    } else {
        0.0
    };
    let icon_w = if has_icon { icon_size } else { 0.0 };
    let width = if label.is_empty() && has_icon {
        height
    } else {
        (pad_x * 2.0 + icon_w + gap + text_w).max(height.min(28.0))
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let corner = CornerRadius::same(radius);
    let hover_t = ui.ctx().animate_bool_with_time(
        resp.id.with("hover"),
        resp.hovered() && enabled,
        motion::dur::FAST,
    );
    let pressed = resp.is_pointer_button_down_on() && enabled;
    let (text_color, icon_color) = match kind {
        ButtonKind::Primary => {
            let fill = if !enabled {
                p.surface_2
            } else if pressed {
                p.accent_fill_pressed
            } else {
                motion::lerp_color(p.accent_fill, p.accent_fill_hover, hover_t)
            };
            ui.painter().rect_filled(rect, corner, fill);
            let fg = if enabled { p.on_accent } else { p.disabled };
            (fg, fg)
        }
        ButtonKind::Secondary => {
            let fill = if enabled { p.surface_2 } else { p.sunken };
            ui.painter().rect_filled(rect, corner, fill);
            if pressed {
                ui.painter().rect_filled(rect, corner, p.pressed);
            } else if hover_t > 0.001 {
                ui.painter().rect_filled(
                    rect,
                    corner,
                    motion::lerp_color(Color32::TRANSPARENT, p.hover, hover_t),
                );
            }
            let border = if enabled { p.border_strong } else { p.border };
            ui.painter().rect_stroke(
                rect,
                corner,
                Stroke::new(1.0_f32, border),
                StrokeKind::Inside,
            );
            let fg = if enabled { p.text_1 } else { p.disabled };
            (fg, fg)
        }
        ButtonKind::Ghost => {
            if pressed {
                ui.painter().rect_filled(rect, corner, p.pressed);
            } else if hover_t > 0.001 {
                ui.painter().rect_filled(
                    rect,
                    corner,
                    motion::lerp_color(Color32::TRANSPARENT, p.hover, hover_t),
                );
            }
            let fg = if !enabled {
                p.disabled
            } else if resp.hovered() {
                p.text_1
            } else {
                p.text_2
            };
            (fg, fg)
        }
        ButtonKind::Danger => {
            if pressed {
                ui.painter().rect_filled(rect, corner, p.err_soft);
                ui.painter().rect_filled(rect, corner, p.pressed);
            } else if hover_t > 0.001 {
                ui.painter().rect_filled(
                    rect,
                    corner,
                    motion::lerp_color(Color32::TRANSPARENT, p.err_soft, hover_t),
                );
            }
            let fg = if enabled { p.err } else { p.disabled };
            (fg, fg)
        }
        ButtonKind::DangerSolid => {
            let fill = if !enabled {
                p.surface_2
            } else if pressed {
                motion::lerp_color(p.err, Color32::BLACK, 0.12)
            } else {
                motion::lerp_color(p.err, Color32::WHITE, 0.08 * hover_t)
            };
            ui.painter().rect_filled(rect, corner, fill);
            let fg = if enabled { Color32::WHITE } else { p.disabled };
            (fg, fg)
        }
        ButtonKind::Link => {
            let fg = if !enabled {
                p.disabled
            } else if pressed {
                p.accent_fill_pressed
            } else {
                p.accent
            };
            (fg, fg)
        }
    };
    // 内容整体居中：icon（可选）+ gap + 文字。
    let content_w = icon_w + gap + text_w;
    let start_x = rect.center().x - content_w / 2.0;
    if let Some(icon) = icon {
        let icon_rect = Rect::from_center_size(
            Pos2::new(start_x + icon_size / 2.0, rect.center().y),
            Vec2::splat(icon_size),
        );
        icons::paint(ui.painter(), icon_rect, icon, icon_color, 1.6);
    }
    let text_x = start_x + icon_w + gap;
    let text_rect = if label.is_empty() {
        Rect::from_min_size(Pos2::new(text_x, rect.center().y), Vec2::ZERO)
    } else {
        ui.painter().text(
            Pos2::new(text_x, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            font,
            text_color,
        )
    };
    if matches!(kind, ButtonKind::Link) && enabled && (resp.hovered() || pressed) {
        ui.painter().hline(
            text_rect.x_range(),
            text_rect.bottom() + 2.0,
            Stroke::new(1.0_f32, text_color),
        );
    }
    focus_ring(ui, &resp, radius, &p);
    if resp.hovered() {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// 主按钮（34 高，`accent_fill` 实底）。
pub fn primary_button(ui: &mut Ui, label: &str) -> Response {
    button(ui, label, None, ButtonKind::Primary)
}

/// 次按钮（34 高，`surface_2` + 1px `border_strong`）。
pub fn secondary_button(ui: &mut Ui, label: &str) -> Response {
    button(ui, label, None, ButtonKind::Secondary)
}

/// 图标按钮（Md 34×34，r8，图标 18）；tooltip 必配。
pub fn icon_button(ui: &mut Ui, icon: Icon, tip: &str) -> Response {
    icon_button_sized_impl(ui, icon, 34.0, None, tip)
}

/// 带强调色的图标按钮（如删除用 `err`、收藏用 `warn`）。
pub fn icon_button_colored(ui: &mut Ui, icon: Icon, tip: &str, color: Option<Color32>) -> Response {
    icon_button_sized_impl(ui, icon, 34.0, color, tip)
}

/// 可指定尺寸的图标按钮（Sm 28 / Md 34 / Xs 24）。
pub fn icon_button_sized(ui: &mut Ui, icon: Icon, size: f32, tip: &str) -> Response {
    icon_button_sized_impl(ui, icon, size, None, tip)
}

/// 可指定尺寸与颜色的图标按钮。
pub fn icon_button_sized_colored(
    ui: &mut Ui,
    icon: Icon,
    size: f32,
    color: Option<Color32>,
    tip: &str,
) -> Response {
    icon_button_sized_impl(ui, icon, size, color, tip)
}

fn icon_button_sized_impl(
    ui: &mut Ui,
    icon: Icon,
    size: f32,
    color: Option<Color32>,
    tip: &str,
) -> Response {
    let p = palette(ui.style());
    let enabled = ui.is_enabled();
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let radius = if size >= 30.0 { R_SM } else { R_XS };
    let corner = CornerRadius::same(radius);
    let hover_t = ui.ctx().animate_bool_with_time(
        resp.id.with("hover"),
        resp.hovered() && enabled,
        motion::dur::FAST,
    );
    if resp.is_pointer_button_down_on() && enabled {
        ui.painter().rect_filled(rect, corner, p.pressed);
    } else if hover_t > 0.001 {
        ui.painter().rect_filled(
            rect,
            corner,
            motion::lerp_color(Color32::TRANSPARENT, p.hover, hover_t),
        );
    }
    let icon_size = if size >= 30.0 {
        18.0
    } else if size >= 26.0 {
        16.0
    } else {
        14.0
    };
    let resolved = color.unwrap_or(if resp.hovered() { p.text_1 } else { p.text_2 });
    let icon_color = if enabled { resolved } else { p.disabled };
    icons::paint(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(icon_size)),
        icon,
        icon_color,
        1.6,
    );
    focus_ring(ui, &resp, radius, &p);
    tooltip(ui, &resp, tip);
    if resp.hovered() {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// 工具条开关（会话窗口 v5 玻璃胶囊用）：边长由调用方给定（顶栏 30×30）、r10。
///
/// 激活 = 靛→紫渐变实底 + `accent_glow` 光晕 + 白色图标（方案 A「选中即发光」）；未激活
/// hover 叠 `glass_chip`。与普通图标按钮的区别只在激活态。
pub fn toolbar_toggle(ui: &mut Ui, icon: Icon, active: bool, tip: &str, size: f32) -> Response {
    let p = palette(ui.style());
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let corner = CornerRadius::same(R_MD);
    if active {
        ui.painter()
            .add(egui::Shape::Rect(theme::accent_shadow(&p).as_shape(rect, corner)));
        theme::brand_fill(
            ui.painter(),
            rect,
            f32::from(R_MD),
            p.accent_fill,
            p.accent_to,
            None,
        );
    } else {
        let hover_t = ui.ctx().animate_bool_with_time(
            resp.id.with("hover"),
            resp.hovered(),
            motion::dur::FAST,
        );
        if hover_t > 0.001 {
            ui.painter().rect_filled(
                rect,
                corner,
                motion::lerp_color(Color32::TRANSPARENT, p.glass_chip, hover_t),
            );
        }
    }
    let icon_color = if active {
        p.on_accent
    } else if resp.hovered() {
        p.text_1
    } else {
        p.text_2
    };
    icons::paint(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(18.0)),
        icon,
        icon_color,
        1.75,
    );
    focus_ring(ui, &resp, R_MD, &p);
    tooltip(ui, &resp, tip);
    resp
}

// ── 徽标 / 胶囊 / 状态点 / kbd（v2 §6.10） ────────────────────────────────────

/// 徽标：高 22、r6、padding x 6、`tone_soft` 底、`tone_text` 文字 12；可选前置图标 12。
pub fn badge(ui: &mut Ui, text: &str, tone: Tone, icon: Option<Icon>) -> Response {
    let p = palette(ui.style());
    let font = theme::font_caption();
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font.clone(), tone_text(&p, tone));
    let icon_w = if icon.is_some() { 12.0 + 4.0 } else { 0.0 };
    let width = galley.size().x + icon_w + 12.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(R_XS), tone_soft(&p, tone));
    let fg = tone_text(&p, tone);
    let mut x = rect.left() + 6.0;
    if let Some(icon) = icon {
        icons::paint(
            ui.painter(),
            Rect::from_center_size(Pos2::new(x + 6.0, rect.center().y), Vec2::splat(12.0)),
            icon,
            fg,
            1.5,
        );
        x += 12.0 + 4.0;
    }
    ui.painter().galley(
        Pos2::new(x, rect.center().y - galley.size().y / 2.0),
        galley,
        fg,
    );
    resp
}


/// 数字胶囊：高 24、r12、padding x 8、`surface_2` 底、`Num` 12 `text_2`。
///
/// `fg` / `bg` 由调用方给定（`tone_colors(&p, Tone::Neutral)` 即中性色）；返回 `Response`
/// 供挂 `tooltip`（如会话计数 Pill 的快捷键提示）。
pub fn pill(ui: &mut Ui, text: &str, fg: Color32, bg: Color32) -> Response {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), theme::font_num_s(), fg);
    let width = galley.size().x + 16.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 24.0), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(12), bg);
    ui.painter().galley(
        Pos2::new(rect.left() + 8.0, rect.center().y - galley.size().y / 2.0),
        galley,
        fg,
    );
    resp
}

/// 键盘快捷键：高 20、最小宽 20、padding x 5、r6、`surface_2` 底 + 1px `border`、
/// 12 Mono `text_2`。
#[cfg_attr(not(test), expect(dead_code, reason = "命令面板 P1 预留（v2 §6.10）"))]
pub fn kbd(ui: &mut Ui, text: &str) -> Response {
    let p = palette(ui.style());
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), theme::font_num_s(), p.text_2);
    let width = (galley.size().x + 10.0).max(20.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(R_XS), p.surface_2);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(R_XS),
        Stroke::new(1.0_f32, p.border),
        StrokeKind::Inside,
    );
    ui.painter().galley(
        Pos2::new(
            rect.center().x - galley.size().x / 2.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        p.text_2,
    );
    resp
}

/// 状态圆点：直径 `size`（8 / 6 / 10），纯色来自 tone。
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "3B/3C 状态点统一入口（呼吸动效随 3C）")
)]
pub fn status_dot(ui: &mut Ui, tone: Tone, size: f32) -> Response {
    let p = palette(ui.style());
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), size / 2.0, tone_fg(&p, tone));
    resp
}

// ── 提示条（v2 §6.11：**没有左侧色条**） ──────────────────────────────────────

/// 信息 / 提示条：全宽、padding 12/10、r12、`tone_soft` 底 + 1px `tone`@18% 边；
/// 左 icon 16 `tone` + gap 8 + 文本（有 title：13 Semibold `text_1` 上、12 `text_2` 下；
/// 无 title：单行 13 `text_1`）。
pub fn info_bar(ui: &mut Ui, tone: Tone, title: Option<&str>, body: &str) {
    let p = palette(ui.style());
    let soft = tone_soft(&p, tone);
    let fg = tone_fg(&p, tone);
    let line = with_alpha(fg, 46);
    egui::Frame::new()
        .fill(soft)
        .stroke(Stroke::new(1.0_f32, line))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                icons::paint(ui.painter(), icon_rect, tone_icon(tone), fg, 1.6);
                ui.add_space(8.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    if let Some(title) = title {
                        ui.label(
                            RichText::new(title)
                                .font(icons::heading_font(13.0))
                                .color(p.text_1),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(body)
                                    .font(theme::font_caption())
                                    .color(p.text_2),
                            )
                            .wrap(),
                        );
                    } else {
                        ui.add(
                            egui::Label::new(
                                RichText::new(body)
                                    .font(theme::font_body_s())
                                    .color(p.text_1),
                            )
                            .wrap(),
                        );
                    }
                });
            });
        });
}

/// 自定义内容的信息条（同 [`info_bar`] 的底板，内容由调用方排）。
pub fn info_bar_custom(ui: &mut Ui, tone: Tone, add: impl FnOnce(&mut Ui)) {
    let p = palette(ui.style());
    let soft = tone_soft(&p, tone);
    let fg = tone_fg(&p, tone);
    let line = with_alpha(fg, 46);
    egui::Frame::new()
        .fill(soft)
        .stroke(Stroke::new(1.0_f32, line))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
}

// ── Toast / Modal 脚手架（v2 §6.13 / §6.15） ─────────────────────────────────

/// Toast：底部居中、距底 24、高 40、r12、`card`（深 `#1D1F26`）+ 1px `border` +
/// shadow_2；icon 16 `tone` + 文字 13 `text_1`（宽度自适应，max 420）。
///
/// 自动消失 2.4s 与 hover 暂停由调用方驱动（本函数只负责画这一帧）。
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "3B/3C 动作反馈预留（命令面板 / 托盘动作）")
)]
pub fn toast(ctx: &egui::Context, text: &str, tone: Tone) {
    let p = palette(ctx.style().as_ref());
    let fg = if tone == Tone::Neutral {
        p.text_2
    } else {
        tone_fg(&p, tone)
    };
    let fill = if p.dark {
        Color32::from_rgb(0x1D, 0x1F, 0x26)
    } else {
        p.card
    };
    egui::Area::new(Id::new("rt_toast"))
        .order(egui::Order::Tooltip)
        .anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, -24.0))
        .interactable(false)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(fill)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(egui::Margin::symmetric(12, 8))
                .shadow(shadow_2(&p))
                .show(ui, |ui| {
                    ui.set_max_width(420.0);
                    ui.horizontal(|ui| {
                        let (icon_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                        icons::paint(ui.painter(), icon_rect, tone_icon(tone), fg, 1.6);
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(text)
                                .font(theme::font_body_s())
                                .color(p.text_1),
                        );
                    });
                });
        });
}

/// Modal 脚手架（v2 §6.15）：scrim（`scrim` 色，随入场 fade）+ 居中卡片（r20、padding 24、
/// `card`、1px `border`、shadow_3 浮层），180ms 入场（自下 6px 上移 + fade）。返回
/// `(内容返回值, 是否应关闭)`。
///
/// `should_close` 为真 = 点了遮罩或按 Esc（由 `egui::Modal` 统一判定；调用方可不理会它
/// 以做「必须显式选择」的安全弹窗，如远程接入确认）。
pub fn modal_scaffold<R>(
    ctx: &egui::Context,
    id: Id,
    width: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> (R, bool) {
    let p = palette(ctx.style().as_ref());
    let t = ctx.animate_bool_with_time(id.with("fade"), true, motion::dur::MODAL);
    let dy = motion::lerp(6.0, 0.0, t);
    let scrim = motion::lerp_color(Color32::TRANSPARENT, p.scrim, t);
    let frame = egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(CornerRadius::same(R_XL))
        .inner_margin(egui::Margin::same(24))
        .shadow(shadow_3(&p));
    let area =
        egui::Modal::default_area(id).anchor(egui::Align2::CENTER_CENTER, Vec2::new(0.0, dy));
    let resp = egui::Modal::new(id)
        .area(area)
        .backdrop_color(scrim)
        .frame(frame)
        .show(ctx, |ui| {
            ui.set_width(width);
            ui.multiply_opacity(t);
            add(ui)
        });
    let close = resp.should_close();
    (resp.inner, close)
}

// ── 侧栏导航（v2 §5.5） ───────────────────────────────────────────────────────

/// 侧栏分组标签（v6 F3）：11 Caption、字距 +0.4、左内 8；深色 `text_3`、浅色 `text_2`；
/// 首组上 6 / 其余 10，下 6。
pub fn nav_group_label(ui: &mut Ui, text: &str, first: bool) {
    let p = palette(ui.style());
    ui.add_space(if first { 6.0 } else { 10.0 });
    let width = ui.available_width().max(1.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 18.0), Sense::hover());
    let color = if p.dark { p.text_3 } else { p.text_2 };
    let mut job = egui::text::LayoutJob::default();
    job.append(
        text,
        0.0,
        egui::TextFormat {
            font_id: theme::font_caption(),
            color,
            extra_letter_spacing: 0.4,
            ..Default::default()
        },
    );
    let galley = ui.painter().layout_job(job);
    ui.painter().galley(
        Pos2::new(rect.left() + 8.0, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
    ui.add_space(6.0);
}

/// 侧栏导航项（v6 F3 活动栏）：40 高、r12；左 28×28 图标砖（r9）+ 10 间距 + 标签 13。
///
/// 选中：整项 `glass_chip` 底 + 图标砖改靛紫渐变（`paint_accent_tile` 光晕）+ 白图标 +
/// 白色 Semibold 文字；未选中：图标砖 `glass_plate` + 1px `glass_plate_line` + `text_2`；
/// hover：`hover` 叠加 + `text_1`。
pub fn nav_item(ui: &mut Ui, icon: Icon, label: &str, selected: bool) -> Response {
    let p = palette(ui.style());
    let width = ui.available_width().max(80.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, theme::NAV_ITEM_H), Sense::click());
    let corner = CornerRadius::same(12);
    if selected {
        ui.painter().rect_filled(rect, corner, p.glass_chip);
        let edge = if p.dark {
            Color32::from_rgba_unmultiplied(255, 255, 255, 20)
        } else {
            Color32::from_rgba_unmultiplied(20, 24, 50, 16)
        };
        ui.painter().rect_stroke(
            rect,
            corner,
            Stroke::new(1.0_f32, edge),
            StrokeKind::Inside,
        );
    } else if resp.hovered() {
        ui.painter().rect_filled(rect, corner, p.hover);
    }
    let tile = Rect::from_center_size(
        Pos2::new(rect.left() + 8.0 + theme::NAV_TILE / 2.0, rect.center().y),
        Vec2::splat(theme::NAV_TILE),
    );
    if selected {
        theme::paint_accent_tile(ui.painter(), tile, 9, &p);
        icons::paint(
            ui.painter(),
            Rect::from_center_size(tile.center(), Vec2::splat(16.0)),
            icon,
            p.on_accent,
            1.75,
        );
    } else {
        ui.painter().rect_filled(tile, CornerRadius::same(9), p.glass_plate);
        ui.painter().rect_stroke(
            tile,
            CornerRadius::same(9),
            Stroke::new(1.0_f32, p.glass_plate_line),
            StrokeKind::Inside,
        );
        let icon_color = if resp.hovered() { p.text_1 } else { p.text_2 };
        icons::paint(
            ui.painter(),
            Rect::from_center_size(tile.center(), Vec2::splat(16.0)),
            icon,
            icon_color,
            1.75,
        );
    }
    let text_color = if selected || resp.hovered() {
        p.text_1
    } else {
        p.text_2
    };
    let font = if selected {
        icons::heading_font(theme::FONT_BODY_S)
    } else {
        theme::font_label()
    };
    ui.painter().text(
        Pos2::new(tile.right() + 10.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        font,
        text_color,
    );
    focus_ring(ui, &resp, R_MD, &p);
    if resp.hovered() {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// 侧栏底部连接状态迷你卡（v6 F3：高 72、r16、`glass_plate` 底 + 1px `glass_plate_line`）；
/// 整卡可点 → 状态页。
///
/// 三行：状态点 8 + 状态文案 12.5 Semibold / 服务器地址（Num 12，截断）+ 延迟（右对齐）/
/// 活跃数等细节 11.5 `text_3`。
pub fn nav_status_card(
    ui: &mut Ui,
    dot: Color32,
    label: &str,
    rtt: Option<u32>,
    server: &str,
    detail: &str,
) -> Response {
    let p = palette(ui.style());
    let width = ui.available_width().max(80.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 72.0), Sense::click());
    let corner = CornerRadius::same(16);
    ui.painter().rect_filled(rect, corner, p.glass_plate);
    ui.painter().rect_stroke(
        rect,
        corner,
        Stroke::new(
            1.0_f32,
            if resp.hovered() {
                p.accent
            } else {
                p.glass_plate_line
            },
        ),
        StrokeKind::Inside,
    );
    let x = rect.left() + 11.0;
    let top = rect.top();
    // ① 状态点 8 + 状态文案 12.5 Semibold
    ui.painter()
        .circle_filled(Pos2::new(x + 4.0, top + 16.0), 4.0, dot);
    ui.painter().text(
        Pos2::new(x + 16.0, top + 16.0),
        egui::Align2::LEFT_CENTER,
        label,
        icons::heading_font(12.5),
        p.text_1,
    );
    // ② 服务器地址（Num 12，按剩余宽度截断）+ 延迟右对齐
    let rtt_text = match rtt {
        Some(ms) => format!("{ms} ms"),
        None => "—".to_owned(),
    };
    let rtt_font = theme::font_num_s();
    let rtt_w = ui
        .painter()
        .layout_no_wrap(rtt_text.clone(), rtt_font.clone(), p.text_2)
        .size()
        .x;
    let server_font = theme::font_num_s();
    let server_text = truncate_to_width(
        ui.painter(),
        server,
        &server_font,
        (width - 22.0 - rtt_w - 8.0).max(20.0),
    );
    ui.painter().text(
        Pos2::new(x, top + 37.0),
        egui::Align2::LEFT_CENTER,
        server_text,
        server_font,
        p.text_2,
    );
    ui.painter().text(
        Pos2::new(rect.right() - 11.0, top + 37.0),
        egui::Align2::RIGHT_CENTER,
        rtt_text,
        rtt_font,
        p.text_2,
    );
    // ③ 细节行
    ui.painter().text(
        Pos2::new(x, top + 56.0),
        egui::Align2::LEFT_CENTER,
        detail,
        theme::font_caption(),
        p.text_3,
    );
    focus_ring(ui, &resp, R_MD, &p);
    if resp.hovered() {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

// ── 状态页专用：统计块 / 趋势线（v2 §6.24） ───────────────────────────────────

/// 统计块（v6 F3）：高 102、r20、`glass_plate` 底 + 1px `glass_plate_line`（无投影）；
/// 上排 = 15 图标 + 12 `text_2` 标签，下排 = 22 Semibold 值 + 12 `text_2` 单位。
pub fn stat_tile(ui: &mut Ui, width: f32, icon: Icon, label: &str, value: &str, unit: &str) {
    let p = palette(ui.style());
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 102.0), Sense::hover());
    let radius = CornerRadius::same(20);
    ui.painter().rect_filled(rect, radius, p.glass_plate);
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(1.0_f32, p.glass_plate_line),
        StrokeKind::Inside,
    );
    let x = rect.left() + 18.0;
    let top = rect.top() + 16.0;
    icons::paint(
        ui.painter(),
        Rect::from_min_size(Pos2::new(x, top), Vec2::splat(15.0)),
        icon,
        p.text_2,
        1.6,
    );
    ui.painter().text(
        Pos2::new(x + 15.0 + 8.0, top + 7.5),
        egui::Align2::LEFT_CENTER,
        label,
        theme::font_caption(),
        p.text_2,
    );
    let galley = ui
        .painter()
        .layout_no_wrap(value.to_owned(), icons::heading_font(23.0), p.text_1);
    let val_pos = Pos2::new(x, rect.bottom() - 15.0 - galley.size().y);
    let val_w = galley.size().x;
    let val_bottom = val_pos.y + galley.size().y;
    ui.painter().galley(val_pos, galley, p.text_1);
    if !unit.is_empty() {
        ui.painter().text(
            Pos2::new(x + val_w + 5.0, val_bottom - 4.0),
            egui::Align2::LEFT_BOTTOM,
            unit,
            theme::font_caption(),
            p.text_2,
        );
    }
}

/// 趋势线（分配 `size` 并绘制）：无两个以上有效点时不画（无数据不画）。
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "状态页直接按矩形调 paint_sparkline；分配空间版留给 3B/3C"
    )
)]
pub fn sparkline(ui: &mut Ui, values: &[Option<f32>], size: Vec2, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    paint_sparkline(ui.painter(), rect, values, color);
}

/// 在给定矩形里画趋势线（不分配空间）：折线 1.5px `accent`（α0.9）、面积渐变
/// `accent` α36 → 0、末端 3px 圆点。**无网格、无坐标、无占位基线**——没有两个有效点时
/// 直接不画（v2 §6.24）。
pub fn paint_sparkline(
    painter: &egui::Painter,
    rect: Rect,
    values: &[Option<f32>],
    color: Color32,
) {
    let finite: Vec<f32> = values.iter().flatten().copied().collect();
    if finite.len() < 2 || rect.width() <= 1.0 || rect.height() <= 1.0 {
        return;
    }
    let min = finite.iter().copied().fold(f32::INFINITY, f32::min);
    let max = finite.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let spread = max - min;
    let last = (values.len() - 1) as f32;
    let x_at = |i: usize| rect.left() + rect.width() * (i as f32) / last.max(1.0);
    let pad = rect.height() * 0.12;
    let mid = rect.center().y;
    let y_at = |v: f32| {
        if spread.abs() < 1e-3 {
            mid
        } else {
            rect.bottom() - pad - (v - min) / spread * (rect.height() - pad * 2.0)
        }
    };
    let top_color = with_alpha(color, 36);
    let bottom_color = with_alpha(color, 0);
    // 全程平直（如只有 2 个相同采样）时不画面积渐变：从折线到矩形底的填充会变成一整条色带。
    let flat = spread.abs() < 1e-3;
    let mut mesh = egui::epaint::Mesh::default();
    if !flat {
        for i in 0..values.len() - 1 {
        let (Some(a), Some(b)) = (values[i], values[i + 1]) else {
            continue;
        };
        let (x0, x1) = (x_at(i), x_at(i + 1));
        let (y0, y1) = (y_at(a), y_at(b));
        let Ok(base) = u32::try_from(mesh.vertices.len()) else {
            break;
        };
        for (pos, vertex_color) in [
            (Pos2::new(x0, y0), top_color),
            (Pos2::new(x1, y1), top_color),
            (Pos2::new(x1, rect.bottom()), bottom_color),
            (Pos2::new(x0, rect.bottom()), bottom_color),
        ] {
            mesh.vertices.push(egui::epaint::Vertex {
                pos,
                uv: egui::epaint::WHITE_UV,
                color: vertex_color,
            });
        }
        mesh.add_triangle(base, base + 1, base + 2);
        mesh.add_triangle(base, base + 2, base + 3);
        }
    }
    if !mesh.vertices.is_empty() {
        painter.add(egui::Shape::mesh(mesh));
    }
    let line = with_alpha(color, 230);
    for i in 0..values.len() - 1 {
        let (Some(a), Some(b)) = (values[i], values[i + 1]) else {
            continue;
        };
        painter.line_segment(
            [Pos2::new(x_at(i), y_at(a)), Pos2::new(x_at(i + 1), y_at(b))],
            Stroke::new(1.5_f32, line),
        );
    }
    if let Some(last_value) = values.last().copied().flatten() {
        painter.circle_filled(
            Pos2::new((rect.right() - 2.0).max(rect.left()), y_at(last_value)),
            1.5,
            color,
        );
    }
}

// ── 远程页：活动会话 chip / 设备卡（v2 §6.20 / §6.21） ────────────────────────

/// 会话状态点颜色：活跃会话按延迟上色（与工具条同源），协商 / 建立中用警告色。
///
/// 主窗口会话 chip 与**会话标签条**共用这一份（02 §5.2 明确要求不要复制第三份同逻辑函数）。
pub(crate) fn session_dot_color(summary: &SessionSummary, p: &Palette) -> Color32 {
    match summary.state {
        SessionState::Active => summary.latency_ms.map_or(p.ok, latency_color),
        SessionState::Negotiating | SessionState::Connecting => p.warn,
        SessionState::Ended => p.disabled,
    }
}

/// 会话标签条里的 ✕：视觉 18×18，**命中区放大到 28×28**（02 §8 的最小命中区要求）。
///
/// 会话标签条与主窗口的会话 chip 共用形体；返回的响应用于触发断开。
#[expect(
    dead_code,
    reason = "会话标签条自绘 ✕（命中 28）；chip_close_button 留作会话 chip 的旧入口"
)]
pub(crate) fn chip_close_button(ui: &mut Ui, p: &Palette, tip: &str) -> Response {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
    // 先取 id 再跳过：`allocate_exact_size` 已经消费了它的自动 id，这里再取一个新的。
    let id = ui.next_auto_id();
    ui.skip_ahead_auto_ids(1);
    let resp = ui.interact(rect.expand(5.0), id, Sense::click());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(R_XS), p.hover);
    }
    let color = if resp.hovered() { p.text_1 } else { p.text_2 };
    icons::paint(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(11.0)),
        Icon::Close,
        color,
        1.6,
    );
    focus_ring(ui, &resp, R_XS, p);
    tooltip(ui, &resp, tip);
    resp
}

/// 单个会话 chip（活动会话条内，v2 §6.21 / 02 §3.3）：高 36、r10、padding x 8 / 右 4、
/// `surface_2` 底；左 8 状态点 + 8 gap + 名称 13 `text_1`（max 140 截断）+
/// （被控）`Badge`「被控中」+ 尾部 24×24 断开按钮（命中 28×28，hover `err`）。
///
/// 焦点会话（引擎焦点）= `selected` 叠加 + 1px `accent`@40% 边（不是"选中"）；
/// 整 chip 可点 → [`SessionViews::activate`]；✕ → 只断开这一条会话（`abort_session`）。
pub fn session_chip(
    ui: &mut Ui,
    sessions: &Arc<SessionViews>,
    manager: &Arc<RemoteManager>,
    summary: &SessionSummary,
) {
    let p = palette(ui.style());
    let focused = summary.focused;
    let name_font = FontId::new(13.0, egui::FontFamily::Proportional);
    let name_text = truncate_to_width(ui.painter(), summary.peer_name.as_str(), &name_font, 140.0);
    let name_w = ui
        .painter()
        .layout_no_wrap(name_text.clone(), name_font.clone(), Color32::WHITE)
        .size()
        .x;
    let controlled = summary.role == SessionRole::Controlled;
    // 「被控中」Badge：12px 字 ×3 + padding x 6×2 ≈ 48。
    let badge_w = 48.0;
    let tag_w = if controlled { 4.0 + badge_w } else { 0.0 };
    let width = 8.0 + 8.0 + 8.0 + name_w + tag_w + 4.0 + 24.0 + 4.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 36.0), Sense::click());
    let corner = CornerRadius::same(R_MD);
    ui.painter().rect_filled(rect, corner, p.surface_2);
    if focused {
        ui.painter().rect_filled(rect, corner, p.selected);
        ui.painter().rect_stroke(
            rect,
            corner,
            Stroke::new(1.0_f32, with_alpha(p.accent, 102)),
            StrokeKind::Inside,
        );
    } else if resp.hovered() {
        ui.painter().rect_filled(rect, corner, p.hover);
    }
    let cy = rect.center().y;
    let mut x = rect.left() + 8.0;
    ui.painter()
        .circle_filled(Pos2::new(x + 4.0, cy), 4.0, session_dot_color(summary, &p));
    x += 8.0 + 8.0;
    ui.painter().text(
        Pos2::new(x, cy),
        egui::Align2::LEFT_CENTER,
        name_text,
        name_font,
        p.text_1,
    );
    x += name_w;
    if controlled {
        x += 4.0;
        let badge_rect = Rect::from_min_size(Pos2::new(x, cy - 11.0), Vec2::new(badge_w, 22.0));
        ui.painter()
            .rect_filled(badge_rect, CornerRadius::same(R_XS), p.warn_soft);
        ui.painter().text(
            badge_rect.center(),
            egui::Align2::CENTER_CENTER,
            "被控中",
            theme::font_caption(),
            p.warn_text,
        );
        x += badge_w;
    }
    x += 4.0;
    let close_rect = Rect::from_min_size(Pos2::new(x, cy - 12.0), Vec2::splat(24.0));
    // 24×24 视觉，命中区扩到 28×28（02 §9 最小命中区）。
    let close = ui.interact(
        close_rect.expand(2.0),
        resp.id.with("close"),
        Sense::click(),
    );
    if close.hovered() {
        ui.painter()
            .rect_filled(close_rect, CornerRadius::same(R_XS), p.err_soft);
    }
    icons::paint(
        ui.painter(),
        Rect::from_center_size(close_rect.center(), Vec2::splat(12.0)),
        Icon::Close,
        if close.hovered() { p.err } else { p.text_2 },
        1.6,
    );
    tooltip(ui, &close, "断开此会话（不影响其它会话）");
    if close.clicked() {
        manager.abort_session(&summary.session_id);
        return;
    }
    focus_ring(ui, &resp, R_MD, &p);
    if resp.clicked() {
        sessions.activate(
            ui.ctx(),
            &|id| manager.focus_session(id),
            &summary.session_id,
            summary.role,
        );
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
}

/// 会话状态 → 徽标色调（活动会话 ok、协商/建立 warn、结束中性）。
fn session_state_tone(state: SessionState) -> Tone {
    match state {
        SessionState::Active => Tone::Ok,
        SessionState::Negotiating | SessionState::Connecting => Tone::Warn,
        SessionState::Ended => Tone::Neutral,
    }
}

/// 在线设备行（v2 §6.20 / 02 §3.4：列表行，不是网格）：全宽 72 高、r16、`card` + 1px
/// `border`（浅色 shadow_1）；hover 边 → `border_strong` + `hover` 叠加（不抬升、不变形）。
///
/// 左 36×36 头像（`surface_2` r10 + 首字母 + 右下 `ok` 在线点）；中列名称 14 Semibold +
/// 状态 Badge（有会话时）+ 副行 12 `text_3`（超宽截断，tooltip 补全）；右列按会话状态分
/// 三套：未连接（★ / Eye / Folder / 进入桌面）、协商中（等待对方确认… + 切换 + 断开）、
/// 已连接（状态点 + 状态文案 + 切换 + 断开）。动作写进 `out`，卡片本身不碰引擎。
#[expect(
    clippy::too_many_lines,
    reason = "一张设备行有头像、文本列与三种会话状态的动作区；拆开只会把 6 个参数再传一遍"
)]
pub fn device_card(
    ui: &mut Ui,
    name: &str,
    meta: &str,
    existing: Option<&SessionSummary>,
    is_favorite: bool,
    out: &mut Option<DeviceCardAction>,
) {
    let p = palette(ui.style());
    let width = ui.available_width().max(260.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 72.0), Sense::hover());
    let radius = CornerRadius::same(R_LG);
    ui.painter()
        .add(egui::Shape::Rect(shadow_1(&p).as_shape(rect, radius)));
    ui.painter().rect_filled(rect, radius, p.card);
    let hover_t =
        ui.ctx()
            .animate_bool_with_time(resp.id.with("hover"), resp.hovered(), motion::dur::HOVER);
    if hover_t > 0.001 {
        ui.painter().rect_filled(
            rect,
            radius,
            motion::lerp_color(Color32::TRANSPARENT, p.hover, hover_t),
        );
    }
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(
            1.0_f32,
            if resp.hovered() {
                p.border_strong
            } else {
                p.border
            },
        ),
        StrokeKind::Inside,
    );

    let inner = rect.shrink2(Vec2::new(16.0, 12.0));
    // 头像：36×36 r10、首字母 14 Semibold `text_2`；在线点 8 带 2px `card` 缺口。
    let avatar = Rect::from_min_size(
        Pos2::new(inner.left(), rect.center().y - 18.0),
        Vec2::splat(36.0),
    );
    ui.painter()
        .rect_filled(avatar, CornerRadius::same(R_MD), p.surface_2);
    let initial = name
        .chars()
        .next()
        .map_or_else(|| "?".to_owned(), |c| c.to_uppercase().collect::<String>());
    ui.painter().text(
        avatar.center(),
        egui::Align2::CENTER_CENTER,
        initial,
        icons::heading_font(14.0),
        p.text_2,
    );
    let dot_pos = Pos2::new(avatar.right() - 4.0, avatar.bottom() - 4.0);
    ui.painter().circle_filled(dot_pos, 6.0, p.card);
    ui.painter().circle_filled(dot_pos, 4.0, p.ok);

    // 右列动作（right_to_left：先加的在最右），按会话状态三套。
    let reserved = if existing.is_some() { 236.0 } else { 220.0 };
    let mut actions = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::right_to_left(Align::Center)),
    );
    actions.spacing_mut().item_spacing.x = 4.0;
    match existing {
        None => {
            if button_sized(
                &mut actions,
                "进入桌面",
                None,
                ButtonKind::Primary,
                34.0,
                14.0,
            )
            .clicked()
            {
                *out = Some(DeviceCardAction::Connect(RemoteMode::Control));
            }
            actions.add_space(4.0);
            if icon_button_sized(&mut actions, Icon::Folder, 32.0, "仅传输文件，不传输画面")
                .clicked()
            {
                *out = Some(DeviceCardAction::Connect(RemoteMode::FileTransfer));
            }
            if icon_button_sized(&mut actions, Icon::Eye, 32.0, "仅观看").clicked() {
                *out = Some(DeviceCardAction::Connect(RemoteMode::ViewOnly));
            }
            let star_color = Some(if is_favorite { p.warn } else { p.text_3 });
            let star_tip = if is_favorite {
                "取消收藏"
            } else {
                "收藏"
            };
            if icon_button_sized_colored(&mut actions, Icon::Star, 32.0, star_color, star_tip)
                .clicked()
            {
                *out = Some(DeviceCardAction::ToggleFavorite);
            }
        }
        Some(session) if session.state == SessionState::Negotiating => {
            // 协商中：「等待对方确认…」+ 切换 + 断开（三个连接按钮消失，防重复发起）。
            if button_sized(&mut actions, "切换", None, ButtonKind::Primary, 34.0, 14.0)
                .on_hover_text("切到该会话并前置它的远程窗口")
                .clicked()
            {
                *out = Some(DeviceCardAction::Switch);
            }
            actions.add_space(2.0);
            if button_sized(
                &mut actions,
                "断开",
                None,
                ButtonKind::Secondary,
                34.0,
                13.0,
            )
            .on_hover_text("只结束这条会话，不影响其它连接")
            .clicked()
            {
                *out = Some(DeviceCardAction::Disconnect);
            }
            actions.add_space(6.0);
            actions.label(
                RichText::new("等待对方确认…")
                    .font(theme::font_caption())
                    .color(p.warn),
            );
        }
        Some(session) => {
            // 已连接（含建立连接中）：切换 + 断开 + 状态点 + state_label。
            if button_sized(&mut actions, "切换", None, ButtonKind::Primary, 34.0, 14.0)
                .on_hover_text("切到该会话并前置它的远程窗口")
                .clicked()
            {
                *out = Some(DeviceCardAction::Switch);
            }
            actions.add_space(2.0);
            if button_sized(
                &mut actions,
                "断开",
                None,
                ButtonKind::Secondary,
                34.0,
                13.0,
            )
            .on_hover_text("只结束这条会话，不影响其它连接")
            .clicked()
            {
                *out = Some(DeviceCardAction::Disconnect);
            }
            actions.add_space(6.0);
            actions.label(
                RichText::new(state_label(session.state))
                    .font(theme::font_caption())
                    .color(p.text_2),
            );
            let (dot_rect, _) = actions.allocate_exact_size(Vec2::new(8.0, 20.0), Sense::hover());
            actions
                .painter()
                .circle_filled(dot_rect.center(), 4.0, session_dot_color(session, &p));
        }
    }

    // 中列：名称 14 Semibold +（有会话）状态 Badge；副行 12 `text_3`（截断 + tooltip 补全）。
    let text_w = (inner.width() - 36.0 - 12.0 - reserved - 8.0).max(60.0);
    let text_x = avatar.right() + 12.0;
    let name_font = theme::font_h3();
    // Badge 宽（12px 字宽 + padding x 6×2 + 名称后 6px gap）。
    let badge = existing.map(|s| (state_label(s.state), session_state_tone(s.state)));
    let badge_w = badge.map_or(0.0, |(label, _)| {
        let w = ui
            .painter()
            .layout_no_wrap(label.to_owned(), theme::font_caption(), Color32::WHITE)
            .size()
            .x;
        w + 12.0 + 6.0
    });
    let name_text = truncate_to_width(ui.painter(), name, &name_font, (text_w - badge_w).max(40.0));
    let name_px = ui
        .painter()
        .layout_no_wrap(name_text.clone(), name_font.clone(), Color32::WHITE)
        .size()
        .x;
    ui.painter().text(
        Pos2::new(text_x, rect.center().y - 9.0),
        egui::Align2::LEFT_CENTER,
        name_text,
        name_font,
        p.text_1,
    );
    if let Some((label, tone)) = badge {
        let galley =
            ui.painter()
                .layout_no_wrap(label.to_owned(), theme::font_caption(), Color32::WHITE);
        let bw = galley.size().x + 12.0;
        let badge_rect = Rect::from_min_size(
            Pos2::new(text_x + name_px + 6.0, rect.center().y - 20.0),
            Vec2::new(bw, 22.0),
        );
        ui.painter()
            .rect_filled(badge_rect, CornerRadius::same(R_XS), tone_soft(&p, tone));
        ui.painter().galley(
            Pos2::new(
                badge_rect.left() + 6.0,
                badge_rect.center().y - galley.size().y / 2.0,
            ),
            galley,
            tone_text(&p, tone),
        );
    }
    let meta_font = theme::font_caption();
    let meta_text = truncate_to_width(ui.painter(), meta, &meta_font, text_w);
    let truncated = meta_text != meta;
    ui.painter().text(
        Pos2::new(text_x, rect.center().y + 11.0),
        egui::Align2::LEFT_CENTER,
        meta_text,
        meta_font,
        p.text_3,
    );
    if truncated {
        tooltip(ui, &resp, meta);
    }
}

// ── 文字墨迹垂直居中（Consolas 行盒上下留白不对称，按墨迹框居中） ──────────

/// 把 `galley` 的**墨迹紧致框**（`mesh_bounds`）垂直中心对到 `cy` 时，galley 布局原点的 y。
///
/// 为什么不用 `Align2::LEFT_CENTER`：它居中的是行盒（`galley.size()`），Consolas 的墨迹在行盒里
/// 偏上约 2.25 逻辑像素——真机实测 `18 ms` 的墨迹 bbox 中心 y=151 而胶囊中心 y≈155.5（@200%）。
/// `mesh_bounds` 是 epaint 0.31 给出的字形实际墨迹外包框，按它居中才是视觉居中。
///
/// 空文本 / 纯空白没有墨迹框（宽高为 0 或负），退回行盒中心。
#[must_use]
pub fn galley_vcentered_top(galley: &std::sync::Arc<egui::Galley>, cy: f32) -> f32 {
    let bounds = galley.mesh_bounds;
    if bounds.width() > 0.0 && bounds.height() > 0.0 {
        cy - bounds.center().y
    } else {
        cy - galley.rect.center().y
    }
}

/// 以 `x` 为**布局左缘**、`cy` 为**墨迹垂直中心**画一段文字（见 [`galley_vcentered_top`]）。
///
/// 水平保持调用方给的 `x`：不要按 `mesh_bounds` 左缘对齐——不同首位数字（`1` 比 `9` 窄）会
/// 让读数左右跳。
pub fn paint_text_vcentered(
    painter: &egui::Painter,
    x: f32,
    cy: f32,
    text: &str,
    font: FontId,
    color: Color32,
) {
    let galley = painter.layout_no_wrap(text.to_owned(), font, color);
    let top = galley_vcentered_top(&galley, cy);
    painter.galley(Pos2::new(x, top), galley, color);
}

/// 旧侧栏主题按钮形态（整行 34 高、图标 16 + 标签 13）；v2 已把主题按钮移到标题栏，
/// 这个入口保留给 3B/3C 或外部仍引用的调用点。
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "v2 主题按钮已移到标题栏；旧入口仅保留函数名兼容")
)]
pub fn nav_theme_button(ui: &mut Ui, icon: Icon, label: &str, tip: &str) -> Response {
    let p = palette(ui.style());
    let width = ui.available_width().max(80.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 34.0), Sense::click());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(R_SM), p.hover);
    }
    icons::paint(
        ui.painter(),
        Rect::from_min_size(
            Pos2::new(rect.left() + 16.0, rect.center().y - 8.0),
            Vec2::splat(16.0),
        ),
        icon,
        p.text_2,
        1.6,
    );
    ui.painter().text(
        Pos2::new(rect.left() + 40.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        theme::font_body_s(),
        p.text_2,
    );
    focus_ring(ui, &resp, R_SM, &p);
    tooltip(ui, &resp, tip);
    resp
}

#[cfg(test)]
mod tests {
    use egui::{pos2, vec2, Pos2, Rect, Vec2};

    use super::{resize_hit, ResizeDir};

    fn window() -> Rect {
        Rect::from_min_size(pos2(0.0, 0.0), vec2(1200.0, 780.0))
    }

    /// 四角优先于四边：角热区 12×12 内返回对角方向，而不是单边方向。
    #[test]
    fn resize_hit_prefers_corners_then_edges() {
        let rect = window();
        assert_eq!(
            resize_hit(rect, pos2(1.0, 1.0), false, false),
            Some(ResizeDir::NorthWest)
        );
        assert_eq!(
            resize_hit(rect, pos2(1199.0, 1.0), false, false),
            Some(ResizeDir::NorthEast)
        );
        assert_eq!(
            resize_hit(rect, pos2(1.0, 779.0), false, false),
            Some(ResizeDir::SouthWest)
        );
        assert_eq!(
            resize_hit(rect, pos2(1199.0, 779.0), false, false),
            Some(ResizeDir::SouthEast)
        );
        // 角内但不在边带（x=8 > 5）：仍是角方向（12×12 角热区）。
        assert_eq!(
            resize_hit(rect, pos2(8.0, 3.0), false, false),
            Some(ResizeDir::NorthWest)
        );
        // 边带 5px：上边中点、左边中点、右边中点、下边中点。
        assert_eq!(
            resize_hit(rect, pos2(600.0, 2.0), false, false),
            Some(ResizeDir::North)
        );
        assert_eq!(
            resize_hit(rect, pos2(600.0, 778.0), false, false),
            Some(ResizeDir::South)
        );
        assert_eq!(
            resize_hit(rect, pos2(2.0, 400.0), false, false),
            Some(ResizeDir::West)
        );
        assert_eq!(
            resize_hit(rect, pos2(1198.0, 400.0), false, false),
            Some(ResizeDir::East)
        );
        // 内部与带外：不触发缩放。
        assert_eq!(resize_hit(rect, pos2(600.0, 400.0), false, false), None);
        assert_eq!(resize_hit(rect, pos2(6.0, 400.0), false, false), None);
        // 窗口外也不算。
        assert_eq!(resize_hit(rect, pos2(-1.0, 400.0), false, false), None);
    }

    /// 最大化 / 全屏时任何位置都不触发缩放（窗口已铺满，拖边只会造成无效手势）。
    #[test]
    fn resize_hit_disabled_when_maximized_or_fullscreen() {
        let rect = window();
        for pos in [pos2(0.0, 0.0), pos2(600.0, 0.0), pos2(1200.0, 780.0)] {
            assert_eq!(resize_hit(rect, pos, true, false), None, "最大化：{pos:?}");
            assert_eq!(resize_hit(rect, pos, false, true), None, "全屏：{pos:?}");
        }
    }

    /// v2 控件库的预留 API（3B/3C 接入）：在无头 egui 上下文里跑一帧，触达所有尚未被本批
    /// 页面使用的控件。既是冒烟（全程不 panic），也让 `#[expect(dead_code)]` 在测试构建里
    /// 有对应使用点（否则 `unfulfilled_lint_expectations` 会响）。
    #[test]
    fn reserved_widget_api_paints_one_frame() {
        use super::{super::icons::Icon, super::theme};
        use super::{
            button, card_titled_icon, kbd, key_value, modal_scaffold, nav_theme_button, palette,
            section_title, slider, sparkline, status_dot, toast, ButtonKind, Tone, LABEL_WIDTH,
        };
        use egui::{vec2, Id, Vec2};

        let ctx = egui::Context::default();
        let mut probe = 0.5_f32;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let p = palette(ui.style());
                let _ = LABEL_WIDTH;
                let _ = theme::font_label_strong();
                section_title(ui, "预留 API");
                slider(ui, &mut probe, 0.0..=1.0);
                kbd(ui, "Ctrl+K");
                status_dot(ui, Tone::Ok, 8.0);
                sparkline(ui, &[Some(1.0), Some(2.0)], vec2(120.0, 36.0), p.accent);
                let _ = button(ui, "solid", None, ButtonKind::DangerSolid);
                let _ = button(ui, "link", None, ButtonKind::Link);
                let _ = nav_theme_button(ui, Icon::Sun, "浅色", "切换主题");
                card_titled_icon(ui, Icon::Info, "预留卡", None, |ui| {
                    key_value(ui, "键", "值", true);
                });
            });
            let _ = modal_scaffold(ctx, Id::new("reserved_api_modal"), 420.0, |ui| {
                ui.label("modal body");
            });
            toast(ctx, "已保存", Tone::Ok);
        });
        // 无头运行也必须能拿到非空的一帧输出（形状数 > 0 即证明确实画了东西）。
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                status_dot(ui, Tone::Ok, 8.0);
            });
        });
        assert!(!output.shapes.is_empty(), "预留控件必须真的产出绘制形状");
        let _ = Vec2::ZERO;
    }

    /// 回归：8 个缩放热区是**透明 Foreground 层**，曾经因为把屏幕坐标矩形直接
    /// `allocate_rect` 进 `Area`，使 Area 保持默认 600×400 大小并盖住大半个窗口——
    /// 所有按钮点击、标题栏拖动与关闭按钮都被吞掉（「程序很卡/按钮没反应」）。
    /// 修复后：只有边缘 5px / 角 12px 被热区占用，窗口内部与标题栏按钮必须可点。
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "回归测试把热区布局、关闭按钮与标题栏拖动三个断言按同一场景顺序铺开"
    )]
    fn resize_handles_only_cover_window_edges_and_do_not_block_titlebar_buttons() {
        use super::{title_bar_windows, window_resize_handles, TitleBarAction};
        use egui::{pos2, vec2, LayerId, Order, Pos2, Rect};

        let ctx = egui::Context::default();
        // 热区 Area Id 按 viewport 命名空间隔离（多窗口各自一套，互不共享 `ctx.data`）。
        let vp = ctx.viewport_id();
        let resize_layer =
            |dir: u8| LayerId::new(Order::Foreground, egui::Id::new((vp, "rt_resize_handle", dir)));
        let is_resize_layer =
            |layer: Option<LayerId>| (0..8u8).any(|dir| layer == Some(resize_layer(dir)));

        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 780.0));
        let mut action = TitleBarAction::None;
        // 两帧：第一帧让 Area 完成 sizing pass，第二帧再命中。
        for _ in 0..2 {
            let mut input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            input.events = vec![egui::Event::PointerMoved(pos2(600.0, 390.0))];
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |_ui| {});
                egui::TopBottomPanel::top("tmp_title")
                    .exact_height(super::TITLE_BAR_H)
                    .frame(egui::Frame::new())
                    .show(ctx, |ui| {
                        action = title_bar_windows(
                            ui,
                            ctx,
                            false,
                            super::super::icons::Icon::Sun,
                            "tip",
                            super::super::icons::Icon::Pulse,
                            "状态",
                        );
                    });
                window_resize_handles(ctx);
            });
        }

        // 窗口内部：不能被任何一个缩放热区的 Foreground 层覆盖。
        for pos in [
            pos2(600.0, 390.0),
            pos2(200.0, 50.0),
            pos2(1178.0, 22.0),
            pos2(10.0, 390.0),
            pos2(600.0, 770.0),
        ] {
            assert!(
                !is_resize_layer(ctx.layer_id_at(pos)),
                "缩放热区不该覆盖内部点 {pos:?}：{:?}",
                ctx.layer_id_at(pos)
            );
        }
        // 边缘条带仍要命中对应的热区：上边（North=0）、右边（East=2）、右下角（SouthEast=7）。
        assert_eq!(ctx.layer_id_at(pos2(600.0, 2.0)), Some(resize_layer(0)));
        assert_eq!(ctx.layer_id_at(pos2(1198.0, 390.0)), Some(resize_layer(2)));
        assert_eq!(ctx.layer_id_at(pos2(1192.0, 772.0)), Some(resize_layer(7)));

        // 标题栏关闭按钮仍可点：点击后必须返回 Close。
        // v6 F3：关闭键在右胶囊内（距右 16 + 胶囊内边 5 + 半键 15 = 36，中心高 27）。
        let close_pos = pos2(1200.0 - 36.0, 27.0);
        let press = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::PointerMoved(close_pos),
                egui::Event::PointerButton {
                    pos: close_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            ..Default::default()
        };
        let _ = ctx.run(press, |ctx| {
            egui::TopBottomPanel::top("tmp_title")
                .exact_height(super::TITLE_BAR_H)
                .frame(egui::Frame::new())
                .show(ctx, |ui| {
                    action =
                        title_bar_windows(ui, ctx, false, super::super::icons::Icon::Sun, "tip", super::super::icons::Icon::Pulse, "状态");
                });
            window_resize_handles(ctx);
        });
        let release = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerButton {
                pos: close_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
            ..Default::default()
        };
        let _ = ctx.run(release, |ctx| {
            egui::TopBottomPanel::top("tmp_title")
                .exact_height(super::TITLE_BAR_H)
                .frame(egui::Frame::new())
                .show(ctx, |ui| {
                    action =
                        title_bar_windows(ui, ctx, false, super::super::icons::Icon::Sun, "tip", super::super::icons::Icon::Pulse, "状态");
                });
            window_resize_handles(ctx);
        });
        assert_eq!(action, TitleBarAction::Close, "关闭按钮必须可点击");

        // 标题栏中段拖动：按下后移动必须发出 StartDrag（窗口可拖动）。
        let bar_pos = pos2(600.0, 22.0);
        let title_ui = |ctx: &egui::Context, action: &mut TitleBarAction| {
            egui::TopBottomPanel::top("tmp_title")
                .exact_height(super::TITLE_BAR_H)
                .frame(egui::Frame::new())
                .show(ctx, |ui| {
                    *action =
                        title_bar_windows(ui, ctx, false, super::super::icons::Icon::Sun, "tip", super::super::icons::Icon::Pulse, "状态");
                });
            window_resize_handles(ctx);
        };
        let press = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![
                egui::Event::PointerMoved(bar_pos),
                egui::Event::PointerButton {
                    pos: bar_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            ..Default::default()
        };
        let mut drag_action = TitleBarAction::None;
        let _ = ctx.run(press, |ctx| title_ui(ctx, &mut drag_action));
        let drag = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerMoved(pos2(650.0, 40.0))],
            ..Default::default()
        };
        let output = ctx.run(drag, |ctx| title_ui(ctx, &mut drag_action));
        let started_drag = output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .is_some_and(|vo| {
                vo.commands
                    .iter()
                    .any(|cmd| matches!(cmd, egui::ViewportCommand::StartDrag))
            });
        assert!(started_drag, "标题栏拖动必须发出 StartDrag");
    }
    /// 回归：`Inset` 滚动条（设置页/默认滚动区使用）必须真的能拖动滚动内容。
    /// 旧 `Bleed` 把 6px 条画在 `outer_rect` 外，hover 不展开、命中细，表现为「经常拖不动」。
    #[test]
    fn inset_scrollbar_is_draggable() {
        use egui::{pos2, vec2, Pos2, Rect};
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0));
        let top_y = std::cell::Cell::new(0.0_f32);
        let frame = |ctx: &egui::Context, events: Vec<egui::Event>| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::new().inner_margin(egui::Margin::same(32)))
                        .show(ctx, |ui| {
                            super::scroll_area_with(
                                ui,
                                "tmp_scroll",
                                super::ScrollAreaOpts {
                                    fit: super::ScrollFit::Inset,
                                    max_height: Some(400.0),
                                    shrink_to_content: false,
                                    stick_to_bottom: false,
                                },
                                |ui| {
                                    top_y.set(ui.max_rect().min.y);
                                    for i in 0..80 {
                                        ui.label(format!("row {i}"));
                                    }
                                },
                            );
                        });
                },
            );
        };
        for _ in 0..2 {
            frame(&ctx, vec![]);
        }
        let before = top_y.get();
        let bar = pos2(800.0 - 32.0 - 4.0 - 4.0, 60.0); // x = outer.right - 4 - width/2
        frame(
            &ctx,
            vec![
                egui::Event::PointerMoved(bar),
                egui::Event::PointerButton {
                    pos: bar,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
        frame(&ctx, vec![egui::Event::PointerMoved(pos2(bar.x, 260.0))]);
        frame(
            &ctx,
            vec![egui::Event::PointerButton {
                pos: pos2(bar.x, 260.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
        );
        let after = top_y.get();
        println!("scroll content top before={before} after={after}");
        assert!(
            after < before - 10.0,
            "drag scrollbar should scroll: before={before} after={after}"
        );
    }

    /// 回归（v0.39：会话窗口菜单一点就卡死）：`select_trigger` 在 `data_mut`（`Context` 写锁）
    /// 闭包里调 `select_popup_rect_id` → `ctx.viewport_id()` 要再取同一把 `RwLock` 的读锁，
    /// 自锁死；任何带下拉的面板（窗口 / 显示 / 声音等）一打开整个 UI 就无响应。
    /// 修复：Id 在 `data_mut` 之外先算好。这里在独立线程跑两轮（无弹层 + 打开弹层再点外关闭），
    /// 5 秒不回即视为死锁回归——直接在主测试线程跑会挂死测试进程。
    #[test]
    fn select_trigger_and_popup_rect_helpers_do_not_reenter_context_lock() {
        let ctx = egui::Context::default();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0))),
                ..Default::default()
            };
            let options = [(0_u8, "自适应"), (1_u8, "1280×720")];
            let click = |pos: Pos2| {
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::default(),
                    },
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::default(),
                    },
                ]
            };
            let mut state = 0_u8;
            let mut opened = None;
            for round in 0..5 {
                let mut input = raw.clone();
                match round {
                    // 1：点触发器 → open = true（下一帧起画弹层）。
                    1 => input.events = click(Pos2::new(320.0, 25.0)),
                    // 3：点面板外 → 关闭弹层（`data_mut` 里移除弹层矩形）。
                    3 => input.events = click(Pos2::new(20.0, 400.0)),
                    _ => {}
                }
                let _ = ctx.run(input, |ctx| {
                    // 面板外层每帧都会查弹层矩形（`control_panel` 的同一调用）。
                    opened = super::open_select_popup_rect(ctx);
                    egui::CentralPanel::default().show(ctx, |ui| {
                        if let Some(picked) =
                            super::select_trigger(ui, "尺寸", state, &options).1
                        {
                            state = picked;
                        }
                    });
                });
                if round == 2 {
                    assert!(opened.is_some(), "弹层打开的那一帧应能查到弹层矩形");
                }
            }
            let _ = tx.send((state, opened.is_some()));
        });
        let (state, still_open) = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("select_trigger / open_select_popup_rect 在 Context 锁闭包内重入读锁会自锁死");
        assert_eq!(state, 0, "未点选项不应改值");
        assert!(!still_open, "点面板外后弹层应关闭（弹层矩形已移除）");
    }
}
