//! 主题感知的小部件库：导航项、卡片、开关、按钮、徽标、趋势线等。
//!
//! 所有组件都只读 `ui.style()/ui.visuals()`（经 [`palette`]），不持有状态，也不依赖具体页面。
//!
//! 尺寸与状态规范来自 `01-visual-direction.md`：圆角阶梯见 §3.1，间距见 §3.2，组件视觉见 §4.2。
//! 这里只做一件事——把「同一套语言」固化成函数，页面不再各自手写颜色与圆角。

#![allow(
    clippy::cast_precision_loss,
    reason = "UI 尺寸与采样点在 f32 范围内的精度损失不可感知"
)]

use std::sync::Arc;

use egui::{
    Align, Color32, CornerRadius, FontFamily, FontId, Layout, Pos2, Rect, Response, RichText,
    Sense, Stroke, StrokeKind, Ui, Vec2,
};
use rust_tunnel_common::protocol::RemoteMode;
use rust_tunnel_remote::{RemoteManager, SessionRole, SessionState, SessionSummary};

use super::icons::{self, Icon};
use super::remote::state_label;
use super::session_window::{latency_color, mode_short};
use super::theme::{card_frame, palette, shadow_2, Palette};
use crate::remote::sessions::SessionViews;

/// 表单标签列的固定宽度。
pub const LABEL_WIDTH: f32 = 96.0;

/// 语义色调。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// 中性（灰）。
    Neutral,
    /// 强调（品牌强调色）。
    Accent,
    /// 成功。
    Ok,
    /// 警告。
    Warn,
    /// 错误。
    Err,
}

/// 带透明度的同色（令牌表里大量「同色不同 alpha」的写法靠它少写一遍 r/g/b）。
fn with_alpha(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

/// 色调对应的（前景, 淡背景）颜色。淡背景按徽标口径（浅 10% / 深 14%）。
#[must_use]
pub fn tone_colors(p: &Palette, tone: Tone) -> (Color32, Color32) {
    let fg = match tone {
        Tone::Neutral => p.text_weak,
        Tone::Accent => p.accent,
        Tone::Ok => p.ok,
        Tone::Warn => p.warn,
        Tone::Err => p.err,
    };
    (fg, with_alpha(fg, if p.dark { 36 } else { 26 }))
}

/// 信息条 / 提示条的淡背景（浅 8% / 深 12%）：比徽标更淡，因为它面积更大。
fn tone_surface(p: &Palette, fg: Color32) -> Color32 {
    with_alpha(fg, if p.dark { 31 } else { 20 })
}

/// 焦点环：2px 外圈（egui 没有原生 focus ring）。
///
/// 只在 `response.has_focus()` 时调用；画在 `rect.expand(2)` 上，圆角同样 +2。
pub fn paint_focus_ring(painter: &egui::Painter, rect: Rect, radius: u8, p: &Palette) {
    painter.rect_stroke(
        rect.expand(2.0),
        CornerRadius::same(radius.saturating_add(2)),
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

/// 页面标题行：左侧标题 + 副标题，右侧动作区（有副标题 60 高 / 无副标题 40 高，底部留白 16）。
pub fn page_header(ui: &mut Ui, title: &str, subtitle: &str, right: impl FnOnce(&mut Ui)) {
    let p = palette(ui.style());
    // **必须给这一行固定高度**：`with_layout`/`allocate_new_ui` 会拿到父级剩余的全部高度，
    // 在垂直布局里直接用会把页头撑满整页（后续内容被推到窗口外）。这里先分配一条横向带，
    // 左右两侧都在这条带内排布。
    let height = if subtitle.is_empty() { 40.0 } else { 60.0 };
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        Vec2::new(width, height),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.vertical(|ui| {
                ui.label(
                    RichText::new(title)
                        .font(icons::heading_font(24.0))
                        .color(p.text),
                );
                if !subtitle.is_empty() {
                    ui.add_space(2.0);
                    ui.label(RichText::new(subtitle).size(13.0).color(p.text_weak));
                }
            });
            right_row_sized(ui, 34.0, right);
        },
    );
    ui.add_space(16.0);
}

/// 在一行内右对齐一组控件，高度固定为 32。
///
/// **不要用裸 `ui.with_layout(...)` 做右对齐**：`with_layout` 会拿到父级剩余的全部高度，
/// 在卡片/页面的垂直布局里用会把整行撑到几百像素高（后续内容被推到窗口外）。
pub fn right_row<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    right_row_sized(ui, 32.0, add)
}

/// 同 [`right_row`]，可指定行高（页头 34、工具条 32、日志行 18 等）。
pub fn right_row_sized<R>(ui: &mut Ui, height: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width().max(0.0), height),
        Layout::right_to_left(Align::Center),
        add,
    )
    .inner
}

/// 卡片容器。
pub fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    card_frame(ui.style()).show(ui, add).inner
}

/// 带标题 + 图标砖的卡片（设置分组等「一张卡就是一个主题」的场景）。
pub fn card_titled_icon<R>(
    ui: &mut Ui,
    icon: Icon,
    title: &str,
    subtitle: Option<&str>,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    card_titled_icon_opt(ui, Some(icon), title, subtitle, add)
}

fn card_titled_icon_opt<R>(
    ui: &mut Ui,
    icon: Option<Icon>,
    title: &str,
    subtitle: Option<&str>,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    card(ui, |ui| {
        card_header_with_icon(ui, icon, title, subtitle);
        ui.add_space(10.0);
        add(ui)
    })
}

/// 行内卡片标题：图标砖 + 标题，供需要自定义右侧动作的标题行（`ui.horizontal(...)`）调用。
pub fn inline_title(ui: &mut Ui, icon: Icon, title: &str) {
    let p = palette(ui.style());
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(8), p.accent_dim);
    icons::paint(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(15.0)),
        icon,
        p.accent,
        1.6,
    );
    ui.add_space(2.0);
    ui.label(
        RichText::new(title)
            .font(icons::heading_font(15.0))
            .color(p.text),
    );
}

/// 卡片标题行（可带左侧图标砖）。
pub fn card_header_with_icon(ui: &mut Ui, icon: Option<Icon>, title: &str, subtitle: Option<&str>) {
    let p = palette(ui.style());
    let Some(icon) = icon else {
        ui.label(
            RichText::new(title)
                .font(icons::heading_font(15.0))
                .color(p.text),
        );
        if let Some(subtitle) = subtitle {
            ui.add_space(2.0);
            ui.label(RichText::new(subtitle).size(12.0).color(p.text_weak));
        }
        return;
    };
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::hover());
        ui.painter()
            .rect_filled(rect, CornerRadius::same(8), p.accent_dim);
        icons::paint(
            ui.painter(),
            Rect::from_center_size(rect.center(), Vec2::splat(15.0)),
            icon,
            p.accent,
            1.6,
        );
        ui.add_space(2.0);
        ui.vertical(|ui| {
            ui.label(
                RichText::new(title)
                    .font(icons::heading_font(15.0))
                    .color(p.text),
            );
            if let Some(subtitle) = subtitle {
                ui.add_space(1.0);
                ui.label(RichText::new(subtitle).size(12.0).color(p.text_weak));
            }
        });
    });
}

/// 左侧导航的分组标签：高 24、11px `text_disabled`、左内边距 12。
///
/// `first` 为真时用更大的上外边距（首组 16，其余 14），让「第一组」与品牌区之间留出呼吸。
pub fn nav_group_label(ui: &mut Ui, text: &str, first: bool) {
    let p = palette(ui.style());
    ui.add_space(if first { 16.0 } else { 14.0 });
    let width = ui.available_width().max(1.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 24.0), Sense::hover());
    ui.painter().text(
        Pos2::new(rect.left() + 12.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        text,
        FontId::new(11.0, FontFamily::Proportional),
        p.text_disabled,
    );
}

/// 左侧导航项（图标 + 文字）；返回点击响应。
///
/// 高 44、圆角 10、图标 18（x=16 起）、文字 14（x=44 起）；选中态 = `accent_dim` 底 +
/// 左缘 3×24 竖条（品牌渐变）+ 强调色图标 + 加粗文字（01 §4.1.1）。
pub fn nav_item(ui: &mut Ui, icon: Icon, label: &str, selected: bool) -> Response {
    let p = palette(ui.style());
    let width = ui.available_width().max(80.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 44.0), Sense::click());
    let row = rect.shrink2(Vec2::new(0.0, 1.0));
    let radius = CornerRadius::same(10);
    let pressed = resp.is_pointer_button_down_on();
    if selected {
        ui.painter().rect_filled(row, radius, p.accent_dim);
        // 左缘 3×24 竖条（x=0..3、y=10..34）：渐变是 3 处允许渐变之一，退化成实色也成立。
        let bar = Rect::from_min_size(
            Pos2::new(row.left(), row.top() + 10.0),
            Vec2::new(3.0, 24.0),
        );
        super::theme::brand_fill(ui.painter(), bar, 1.5, p.brand_from, p.brand_to);
    } else if pressed {
        // 按下：选中底再压一档（alpha +6%）。
        ui.painter().rect_filled(
            row,
            radius,
            with_alpha(p.accent, p.accent_dim.a().saturating_add(15)),
        );
    } else if resp.hovered() {
        ui.painter().rect_filled(row, radius, p.surface_alt);
    }
    let icon_color = if selected {
        p.accent
    } else if resp.hovered() || pressed {
        p.text
    } else {
        p.text_weak
    };
    let icon_rect = Rect::from_min_size(
        Pos2::new(rect.left() + 16.0, rect.center().y - 9.0),
        Vec2::splat(18.0),
    );
    icons::paint(ui.painter(), icon_rect, icon, icon_color, 1.6);
    let text_color = if selected || resp.hovered() || pressed {
        p.text
    } else {
        p.text_weak
    };
    // 选中用 semibold（`heading_font` 有半粗字重时用它），未选中用正文字重。
    let font = if selected {
        icons::heading_font(14.0)
    } else {
        FontId::new(14.0, FontFamily::Proportional)
    };
    ui.painter().text(
        Pos2::new(rect.left() + 44.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        font,
        text_color,
    );
    focus_ring(ui, &resp, 10, &p);
    if resp.hovered() {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// 导航底部的连接状态迷你卡（高 76、圆角 12、`surface_raised` 底 + 描边；整卡可点 → 状态页）。
///
/// 三行：状态点 + 状态文案 / 服务器地址（等宽、截断） / `12 ms · 2 活跃`。
pub fn nav_status_card(
    ui: &mut Ui,
    dot: Color32,
    label: &str,
    server: &str,
    detail: &str,
) -> Response {
    let p = palette(ui.style());
    let width = ui.available_width().max(80.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 76.0), Sense::click());
    let radius = CornerRadius::same(12);
    ui.painter().rect_filled(rect, radius, p.surface_raised);
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(
            1.0_f32,
            if resp.hovered() {
                p.stroke_strong
            } else {
                p.stroke
            },
        ),
        StrokeKind::Inside,
    );
    let x = rect.left() + 12.0;
    let top = rect.top() + 10.0;
    // ① 状态点 8 + 状态文案 13 strong
    ui.painter()
        .circle_filled(Pos2::new(x + 4.0, top + 8.0), 4.0, dot);
    ui.painter().text(
        Pos2::new(x + 16.0, top + 8.0),
        egui::Align2::LEFT_CENTER,
        label,
        icons::heading_font(13.0),
        p.text,
    );
    // ② 服务器地址（等宽 11.5，按卡片宽度截断）
    let mono = FontId::new(11.5, FontFamily::Monospace);
    let server_text = truncate_to_width(ui.painter(), server, &mono, width - 24.0);
    ui.painter().text(
        Pos2::new(x, top + 28.0),
        egui::Align2::LEFT_CENTER,
        server_text,
        mono,
        p.text_weak,
    );
    // ③ `12 ms · 2 活跃`
    ui.painter().text(
        Pos2::new(x, top + 48.0),
        egui::Align2::LEFT_CENTER,
        detail,
        FontId::new(11.5, FontFamily::Proportional),
        p.text_weak,
    );
    focus_ring(ui, &resp, 12, &p);
    if resp.hovered() {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("查看连接状态")
    } else {
        resp
    }
}

/// 统计块：图标 + 标签 + 大数字 + 可选趋势线。
pub fn stat_tile(
    ui: &mut Ui,
    width: f32,
    icon: Icon,
    label: &str,
    value: &str,
    unit: &str,
    spark: Option<&[Option<f32>]>,
) {
    let p = palette(ui.style());
    // 卡片外框的总宽 = 内容 + 左右内边距(32) + 左右描边(1×2)。统计块要求「总宽正好等于
    // 传进来的 width」，所以内容宽度必须把这 34px 扣掉；否则每个卡片会比列宽多 2px，
    // 带趋势线的第一行与第二行就会互相挤开、左右边缘对不齐。
    let content_w = (width - 34.0).max(48.0);
    ui.allocate_ui_with_layout(
        Vec2::new(width, 118.0),
        Layout::top_down(Align::Min),
        |ui| {
            card_frame(ui.style()).show(ui, |ui| {
                ui.set_width(content_w);
                // 标题行：强调色浅底图标砖 + 弱色标签，比裸图标更有层次。
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::hover());
                    ui.painter()
                        .rect_filled(rect, CornerRadius::same(8), p.accent_dim);
                    icons::paint(
                        ui.painter(),
                        Rect::from_center_size(rect.center(), Vec2::splat(15.0)),
                        icon,
                        p.accent,
                        1.6,
                    );
                    ui.add_space(2.0);
                    ui.label(RichText::new(label).size(12.0).color(p.text_weak));
                });
                ui.add_space(3.0);
                ui.horizontal(|ui| {
                    // 窄卡片用小一号数字，避免 `2h 14m` 把卡片撑出可视区。
                    let value_size = if width < 170.0 { 22.0 } else { 26.0 };
                    ui.label(
                        RichText::new(value)
                            .font(icons::heading_font(value_size))
                            .color(p.text),
                    );
                    if !unit.is_empty() {
                        ui.label(RichText::new(unit).size(12.0).color(p.text_weak));
                    }
                });
                ui.add_space(2.0);
                match spark {
                    Some(values) => {
                        // 趋势线固定在卡片内容宽度内，不按 `available_width()` 取宽：
                        // 后者在窄列里可能比内容宽度大，越界后会把相邻统计块挤开。
                        sparkline(ui, values, Vec2::new(content_w, 22.0), p.accent);
                    }
                    None => {
                        // 与 sparkline 内部分配同样大小（含布局步进），保证并排卡片的底边齐平。
                        let _ = ui.allocate_exact_size(Vec2::new(content_w, 22.0), Sense::hover());
                    }
                }
            });
        },
    );
}

/// 迷你趋势线：只画数值序列（`None` 表示断点），折线 + 渐隐面色填充。
///
/// - 只有一个采样点时画一条居中的弱占位基线（不把单点画成贴底直线，避免被误读成进度条）；
/// - 数值恒定时整条线放在垂直中央（不再贴底）；
/// - 面色从线色向下渐隐到全透明，末端带圆点标出「当前值」。
pub fn sparkline(ui: &mut Ui, values: &[Option<f32>], size: Vec2, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    paint_sparkline(ui.painter(), rect, values, color);
}

/// 在给定矩形里画趋势线（不分配空间；状态页主卡自己排版时直接调用）。
pub fn paint_sparkline(
    painter: &egui::Painter,
    rect: Rect,
    values: &[Option<f32>],
    color: Color32,
) {
    let alpha = |a: u8| with_alpha(color, a);
    let finite: Vec<f32> = values.iter().flatten().copied().collect();
    if finite.len() < 2 {
        // 尚无趋势可画：一条居中的弱占位线，说明「这里会有曲线」而不制造数据假象。
        let y = rect.center().y;
        painter.line_segment(
            [Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)],
            Stroke::new(1.0_f32, alpha(40)),
        );
        return;
    }
    let min = finite.iter().copied().fold(f32::INFINITY, f32::min);
    let max = finite.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let spread = max - min;
    let last = (values.len() - 1) as f32;
    let x_at = |i: usize| rect.left() + rect.width() * (i as f32) / last;
    // 上下各留一点余量，避免极值贴边；恒定序列画在垂直中央。
    let pad = if rect.height() > 16.0 {
        rect.height() * 0.14
    } else {
        0.0
    };
    let mid = rect.center().y;
    let y_at = |v: f32| {
        if spread.abs() < 1e-3 {
            mid
        } else {
            rect.bottom() - pad - (v - min) / spread * (rect.height() - pad * 2.0)
        }
    };
    let bottom = rect.bottom();
    let top_alpha: u8 = if rect.height() > 40.0 { 56 } else { 44 };

    let mut mesh = egui::epaint::Mesh::default();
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
            (Pos2::new(x0, y0), alpha(top_alpha)),
            (Pos2::new(x1, y1), alpha(top_alpha)),
            (Pos2::new(x1, bottom), alpha(0)),
            (Pos2::new(x0, bottom), alpha(0)),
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
    if !mesh.vertices.is_empty() {
        painter.add(egui::Shape::mesh(mesh));
    }
    for i in 0..values.len() - 1 {
        let (Some(a), Some(b)) = (values[i], values[i + 1]) else {
            continue;
        };
        painter.line_segment(
            [Pos2::new(x_at(i), y_at(a)), Pos2::new(x_at(i + 1), y_at(b))],
            Stroke::new(1.6_f32, color),
        );
    }
    // 末端圆点：给「当前值」一个视觉落点。
    if let Some(last_value) = values.last().copied().flatten() {
        painter.circle_filled(Pos2::new(rect.right() - 2.0, y_at(last_value)), 2.6, color);
    }
}

/// 开关的交互相位（默认 / 悬停 / 按下）。禁用态由 `enabled` 单独表达。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TogglePhase {
    /// 默认。
    Idle,
    /// 悬停。
    Hover,
    /// 按下。
    Pressed,
}

/// 开关外观：40×24 轨道（圆角 12）、直径 18 的滑块，`t` 是 0..=1 的滑块位置（0.10s 插值）。
fn paint_toggle(
    painter: &egui::Painter,
    rect: Rect,
    on: bool,
    phase: TogglePhase,
    enabled: bool,
    t: f32,
    p: &Palette,
) {
    let track = if !enabled {
        if on {
            with_alpha(p.accent, 102)
        } else {
            with_alpha(p.toggle_off, 128)
        }
    } else if on {
        match phase {
            TogglePhase::Pressed => p.accent_pressed,
            TogglePhase::Hover => p.accent_hover,
            TogglePhase::Idle => p.accent,
        }
    } else if matches!(phase, TogglePhase::Hover | TogglePhase::Pressed) {
        p.toggle_off_hover
    } else {
        p.toggle_off
    };
    painter.rect_filled(rect, CornerRadius::same(12), track);
    // 滑块直径 18，左右内缩 3：关 = left+3+9，开 = right-3-9。
    let knob_r = 9.0;
    let off_x = rect.left() + 3.0 + knob_r;
    let on_x = rect.right() - 3.0 - knob_r;
    let knob_x = off_x + (on_x - off_x) * t.clamp(0.0, 1.0);
    let knob = if enabled {
        Color32::WHITE
    } else {
        with_alpha(Color32::WHITE, 178)
    };
    painter.circle_filled(Pos2::new(knob_x, rect.center().y), knob_r, knob);
}

/// 开关（独立控件）。
pub fn toggle(ui: &mut Ui, value: &mut bool) -> Response {
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(40.0, 24.0), Sense::click());
    let enabled = ui.is_enabled();
    if resp.clicked() {
        *value = !*value;
        resp.mark_changed();
    }
    let p = palette(ui.style());
    let phase = if resp.is_pointer_button_down_on() {
        TogglePhase::Pressed
    } else if resp.hovered() {
        TogglePhase::Hover
    } else {
        TogglePhase::Idle
    };
    let t = ui.ctx().animate_bool(resp.id, *value);
    paint_toggle(ui.painter(), rect, *value, phase, enabled, t, &p);
    focus_ring(ui, &resp, 12, &p);
    resp
}

/// 开关 + 标题/说明的整行（整行可点）。
///
/// 行高下限 48（01 §3.2），水平内边距 16；**先量后分配**——副标题必须换行（远程页的
/// 「自动锁屏」说明有两行），固定行高会把它裁掉。
pub fn switch_row(ui: &mut Ui, title: &str, subtitle: Option<&str>, value: &mut bool) -> bool {
    switch_row_inner(ui, title, subtitle, None, value)
}

/// 同 [`switch_row`]，但可以在说明尾部追加一段**警告色**文字（如「环境变量强制关闭」）。
///
/// 说明是单个 galley，换行宽度仍按整行算；警告段用 `LayoutJob` 追加在末尾，所以它跟着
/// 换行一起流动，不会自己占一行。
pub fn switch_row_with_note(
    ui: &mut Ui,
    title: &str,
    subtitle: Option<&str>,
    note: Option<&str>,
    value: &mut bool,
) -> bool {
    switch_row_inner(ui, title, subtitle, note, value)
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
    let pad_x = 16.0;
    let text_width = (width - pad_x * 2.0 - 56.0).max(60.0);
    // 先量后分配：副标题必须换行（远程页的「自动锁屏」说明有两行），固定行高会把它裁掉。
    let (title_galley, sub_galley) = {
        let painter = ui.painter();
        let title_font = FontId::new(13.5, FontFamily::Proportional);
        let title_galley = painter.layout_no_wrap(title.to_owned(), title_font, p.text);
        let sub_galley = subtitle.map(|text| layout_subtitle(painter, text, note, text_width, &p));
        (title_galley, sub_galley)
    };
    let title_h = title_galley.size().y;
    let sub_h = sub_galley.as_ref().map_or(0.0, |galley| galley.size().y);
    let content_h = title_h + if subtitle.is_some() { 3.0 + sub_h } else { 0.0 };
    let height = (content_h + 20.0).max(48.0);
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    // 悬停：整行浅底（圆角 10）。行本身就是满宽（卡片内容区无水平内边距），所以「整行」=
    // 卡片宽——不需要再向外出血（出血会被卡片边界裁掉，反而盖住描边）。
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(10), p.surface_alt);
    }
    let text_x = rect.left() + pad_x;
    let top = rect.top() + (height - content_h) / 2.0;
    ui.painter()
        .galley(Pos2::new(text_x, top), title_galley, p.text);
    if let Some(galley) = sub_galley {
        ui.painter()
            .galley(Pos2::new(text_x, top + title_h + 3.0), galley, p.text_weak);
    }
    let track = Rect::from_min_size(
        Pos2::new(rect.right() - pad_x - 40.0, rect.center().y - 12.0),
        Vec2::new(40.0, 24.0),
    );
    let phase = if resp.is_pointer_button_down_on() {
        TogglePhase::Pressed
    } else if resp.hovered() {
        TogglePhase::Hover
    } else {
        TogglePhase::Idle
    };
    let t = ui.ctx().animate_bool(resp.id.with("toggle"), *value);
    paint_toggle(ui.painter(), track, *value, phase, enabled, t, &p);
    focus_ring(ui, &resp, 10, &p);
    if resp.clicked() {
        *value = !*value;
        resp.mark_changed();
    }
    resp.changed()
}

/// 说明文本的排版：`note` 非空时以警告色追加在末尾（跟着换行流动）。
fn layout_subtitle(
    painter: &egui::Painter,
    text: &str,
    note: Option<&str>,
    width: f32,
    p: &Palette,
) -> std::sync::Arc<egui::Galley> {
    let font = FontId::new(11.5, FontFamily::Proportional);
    let Some(note) = note else {
        return painter.layout(text.to_owned(), font, p.text_weak, width);
    };
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = width;
    job.append(
        text,
        0.0,
        egui::text::TextFormat {
            font_id: font.clone(),
            color: p.text_weak,
            ..Default::default()
        },
    );
    job.append(
        note,
        0.0,
        egui::text::TextFormat {
            font_id: font,
            color: p.warn,
            ..Default::default()
        },
    );
    painter.layout_job(job)
}

/// 按钮种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    /// 强调色填充（主操作）。
    Primary,
    /// 描边（次操作）。
    Secondary,
    /// 无底（低权重）。
    Subtle,
    /// 破坏性操作用错误色。
    Danger,
}

/// 通用按钮：可选前置图标，悬停/按下态由自己绘制（高 32、圆角 10）。
pub fn button(ui: &mut Ui, label: &str, icon: Option<Icon>, kind: ButtonKind) -> Response {
    button_sized(ui, label, icon, kind, 32.0, 14.0)
}

/// 指定高度与字号的按钮（会话工具条、活动会话条用更紧凑的一档）。
///
/// 禁用态仍由调用方用 `add_enabled_ui + set_opacity(0.45)` 表达（沿用既有约定）：
/// 按钮本身不判断禁用，只按 `ui.is_enabled()` 关掉悬停/按下反馈。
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
    let font = FontId::new(font_size, FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, p.text);
    let icon_w = if icon.is_some() { 16.0 + 8.0 } else { 0.0 };
    // 内边距：主/次按钮 14，幽灵/危险 12，紧凑档（<=26）10。
    let pad = if height <= 26.0 {
        10.0
    } else if matches!(kind, ButtonKind::Subtle | ButtonKind::Danger) {
        12.0
    } else {
        14.0
    };
    let size = Vec2::new(galley.size().x + icon_w + pad * 2.0, height);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hovered = resp.hovered() && enabled;
    let pressed = resp.is_pointer_button_down_on() && enabled;
    let (bg, stroke, fg) = match kind {
        ButtonKind::Primary => (
            if pressed {
                p.accent_pressed
            } else if hovered {
                p.accent_hover
            } else {
                p.accent
            },
            Stroke::NONE,
            p.on_accent,
        ),
        ButtonKind::Secondary => (
            if hovered || pressed {
                p.surface_alt
            } else {
                p.surface_raised
            },
            Stroke::new(
                1.0_f32,
                if pressed {
                    p.accent
                } else if hovered {
                    p.stroke_strong
                } else {
                    p.stroke
                },
            ),
            p.text,
        ),
        ButtonKind::Subtle => (
            if hovered || pressed {
                p.surface_alt
            } else {
                Color32::TRANSPARENT
            },
            Stroke::NONE,
            if pressed { p.text_weak } else { p.text },
        ),
        ButtonKind::Danger => (
            if pressed {
                with_alpha(p.err, 51)
            } else if hovered {
                with_alpha(p.err, 31)
            } else {
                Color32::TRANSPARENT
            },
            Stroke::NONE,
            p.err,
        ),
    };
    let radius = CornerRadius::same(10);
    if bg != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, radius, bg);
    }
    if stroke != Stroke::NONE {
        ui.painter()
            .rect_stroke(rect, radius, stroke, StrokeKind::Inside);
    }
    let content_w = galley.size().x + icon_w;
    let mut x = rect.center().x - content_w / 2.0;
    if let Some(icon) = icon {
        let icon_rect = Rect::from_min_size(Pos2::new(x, rect.center().y - 8.0), Vec2::splat(16.0));
        icons::paint(ui.painter(), icon_rect, icon, fg, 1.6);
        x += 24.0;
    }
    ui.painter().galley(
        Pos2::new(x, rect.center().y - galley.size().y / 2.0),
        galley,
        fg,
    );
    focus_ring(ui, &resp, 10, &p);
    resp
}

/// 主操作按钮。
pub fn primary_button(ui: &mut Ui, label: &str) -> Response {
    button(ui, label, None, ButtonKind::Primary)
}

/// 次操作按钮。
pub fn secondary_button(ui: &mut Ui, label: &str) -> Response {
    button(ui, label, None, ButtonKind::Secondary)
}

/// 图标按钮（32×32，圆角 8，图标 18；悬停出提示）。
pub fn icon_button(ui: &mut Ui, icon: Icon, tip: &str) -> Response {
    icon_button_colored(ui, icon, tip, None)
}

/// 可指定颜色的图标按钮（危险操作用错误色）。
pub fn icon_button_colored(ui: &mut Ui, icon: Icon, tip: &str, color: Option<Color32>) -> Response {
    let p = palette(ui.style());
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
    let radius = CornerRadius::same(8);
    if resp.hovered() {
        ui.painter().rect_filled(rect, radius, p.surface_alt);
    }
    let icon_rect = Rect::from_center_size(rect.center(), Vec2::splat(18.0));
    icons::paint(
        ui.painter(),
        icon_rect,
        icon,
        color.unwrap_or(if resp.hovered() { p.text } else { p.text_weak }),
        1.6,
    );
    focus_ring(ui, &resp, 8, &p);
    resp.on_hover_text(tip)
}

/// 工具条切换按钮（文件 / 全屏这类开关）。
pub fn toolbar_toggle(ui: &mut Ui, icon: Icon, active: bool, tip: &str) -> Response {
    toolbar_toggle_enabled(ui, icon, active, true, tip)
}

/// 带禁用态的工具条切换按钮：`active` 时强调色浅底 + 强调色图标；禁用时图标降为弱色
/// （仍保留悬停提示说明为什么不可用）。
pub fn toolbar_toggle_enabled(
    ui: &mut Ui,
    icon: Icon,
    active: bool,
    enabled: bool,
    tip: &str,
) -> Response {
    let p = palette(ui.style());
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
    let hovered = resp.hovered() && enabled;
    let radius = CornerRadius::same(8);
    if enabled {
        if active {
            ui.painter().rect_filled(rect, radius, p.accent_dim);
        } else if hovered {
            ui.painter().rect_filled(rect, radius, p.surface_alt);
        }
    }
    let color = if !enabled {
        p.text_disabled
    } else if active {
        p.accent
    } else if hovered {
        p.text
    } else {
        p.text_weak
    };
    icons::paint(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(18.0)),
        icon,
        color,
        1.6,
    );
    focus_ring(ui, &resp, 8, &p);
    if enabled {
        resp.on_hover_text(tip)
    } else {
        resp.on_disabled_hover_text(tip)
    }
}

/// 工具条分组竖线：1×20 的竖线，占位宽 11（替代通高 `ui.separator()` 的长竖线）。
pub fn toolbar_divider(ui: &mut Ui) {
    let p = palette(ui.style());
    let (rect, _) = ui.allocate_exact_size(Vec2::new(11.0, 20.0), Sense::hover());
    let x = rect.center().x;
    ui.painter().line_segment(
        [
            Pos2::new(x, rect.center().y - 10.0),
            Pos2::new(x, rect.center().y + 10.0),
        ],
        Stroke::new(1.0_f32, p.divider),
    );
}

/// 分段控件的尺寸档（标准 34 高 / 紧凑 28 高，01 §4.2.4）。
struct SegmentedMetrics {
    /// 容器高。
    height: f32,
    /// 容器圆角。
    radius: u8,
    /// 段圆角。
    seg_radius: u8,
    /// 段内边距（水平）。
    pad_x: f32,
    /// 字号。
    font: f32,
    /// 容器内边距（上下）。
    inset: f32,
}

/// 分段控件的共用实现（标准档与紧凑档只差尺寸，状态与语义完全一致）。
fn segmented_impl<T: Copy + PartialEq>(
    ui: &mut Ui,
    current: T,
    options: &[(T, &str)],
    m: &SegmentedMetrics,
) -> Option<T> {
    let p = palette(ui.style());
    let enabled = ui.is_enabled();
    let font = FontId::new(m.font, FontFamily::Proportional);
    let galleys: Vec<_> = options
        .iter()
        .map(|(_, label)| {
            ui.painter()
                .layout_no_wrap((*label).to_owned(), font.clone(), p.text)
        })
        .collect();
    // 每段之间留 2px：否则相邻选项的文字会连成一片（「全部信息警告…」），读不出边界。
    let gap = 2.0;
    let widths: Vec<f32> = galleys
        .iter()
        .map(|g| g.size().x + m.pad_x * 2.0 + gap)
        .collect();
    let total: f32 = widths.iter().sum::<f32>() - gap;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(total, m.height), Sense::hover());
    let radius = CornerRadius::same(m.radius);
    ui.painter().rect_filled(rect, radius, p.surface_alt);
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(1.0_f32, p.stroke),
        StrokeKind::Inside,
    );
    let mut x = rect.left();
    let mut picked = None;
    for (i, (value, label)) in options.iter().enumerate() {
        let seg = Rect::from_min_size(Pos2::new(x, rect.top()), Vec2::new(widths[i], m.height));
        let selected = *value == current;
        let resp = ui.interact(seg, ui.id().with(("segmented", i, *label)), Sense::click());
        let inner = Rect::from_min_size(
            Pos2::new(seg.left() + gap / 2.0, seg.top() + m.inset),
            Vec2::new(widths[i] - gap, seg.height() - m.inset * 2.0),
        );
        let seg_radius = CornerRadius::same(m.seg_radius);
        if selected {
            ui.painter().rect_filled(inner, seg_radius, p.surface);
            ui.painter().rect_stroke(
                inner,
                seg_radius,
                Stroke::new(1.0_f32, p.stroke),
                StrokeKind::Inside,
            );
        } else if resp.hovered() && enabled {
            ui.painter()
                .rect_filled(inner, seg_radius, p.surface_raised);
        }
        focus_ring(ui, &resp, m.seg_radius, &p);
        let galley = galleys[i].clone();
        let color = if !enabled {
            p.text_disabled
        } else if selected {
            p.text
        } else {
            p.text_weak
        };
        ui.painter().galley(
            Pos2::new(
                seg.center().x - galley.size().x / 2.0,
                seg.center().y - galley.size().y / 2.0,
            ),
            galley,
            color,
        );
        if resp.clicked() && !selected && enabled {
            picked = Some(*value);
        }
        x += widths[i];
    }
    picked
}

/// 分段控件（标准档：容器 34、段 28、圆角 10/8、内边距 12、字号 13）。
pub fn segmented<T: Copy + PartialEq>(ui: &mut Ui, current: T, options: &[(T, &str)]) -> Option<T> {
    segmented_impl(
        ui,
        current,
        options,
        &SegmentedMetrics {
            height: 34.0,
            radius: 10,
            seg_radius: 8,
            pad_x: 12.0,
            font: 13.0,
            inset: 3.0,
        },
    )
}

/// 分段控件（紧凑档：容器 28、段 22、圆角 8/6、内边距 10、字号 12）。
///
/// 控制中心「画质」面板的帧率上限（30|60）用它。
pub fn segmented_compact<T: Copy + PartialEq>(
    ui: &mut Ui,
    current: T,
    options: &[(T, &str)],
) -> Option<T> {
    segmented_impl(
        ui,
        current,
        options,
        &SegmentedMetrics {
            height: 28.0,
            radius: 8,
            seg_radius: 6,
            pad_x: 10.0,
            font: 12.0,
            inset: 2.0,
        },
    )
}

/// 小号着色胶囊标签（非交互）：高 22、圆角 11（= 高/2）、内边距 8/3、字号 11。
pub fn pill(ui: &mut Ui, text: &str, fg: Color32, bg: Color32) {
    let font = FontId::new(11.0, FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, fg);
    let pad = Vec2::new(8.0, 3.0);
    let size = Vec2::new(galley.size().x + pad.x * 2.0, 22.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(11), bg);
    ui.painter().galley(
        Pos2::new(
            rect.center().x - galley.size().x / 2.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        fg,
    );
}

/// 语义徽标（可带图标）：高 22、圆角 8、内边距 8/4、字号 11、tone 描边 20%。
///
/// 返回响应，调用方可链 `.on_hover_text(..)` 挂提示。
pub fn badge(ui: &mut Ui, text: &str, tone: Tone, icon: Option<Icon>) -> Response {
    let p = palette(ui.style());
    let (fg, bg) = tone_colors(&p, tone);
    let border = with_alpha(fg, if p.dark { 56 } else { 51 });
    let font = FontId::new(11.0, FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, fg);
    let icon_w = if icon.is_some() { 13.0 + 4.0 } else { 0.0 };
    let width = galley.size().x + icon_w + 16.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 22.0), Sense::hover());
    let radius = CornerRadius::same(8);
    ui.painter().rect_filled(rect, radius, bg);
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(1.0_f32, border),
        StrokeKind::Inside,
    );
    let content_w = galley.size().x + icon_w;
    let mut x = rect.center().x - content_w / 2.0;
    if let Some(icon) = icon {
        let icon_rect = Rect::from_min_size(Pos2::new(x, rect.center().y - 6.5), Vec2::splat(13.0));
        icons::paint(ui.painter(), icon_rect, icon, fg, 1.6);
        x += 17.0;
    }
    ui.painter().galley(
        Pos2::new(x, rect.center().y - galley.size().y / 2.0),
        galley,
        fg,
    );
    resp
}

/// 信息条：淡色底 + 左侧图标 + 标题/正文（圆角 12、内边距 14/12）。
///
/// `Warn` / `Err` 在左缘加 3px 实色竖条：这是「这是警告」的一眼可辨度，不能只靠底色深浅。
pub fn info_bar(ui: &mut Ui, tone: Tone, title: Option<&str>, body: &str) {
    info_bar_custom(ui, tone, |ui| {
        let p = palette(ui.style());
        if let Some(title) = title {
            ui.label(
                RichText::new(title)
                    .font(icons::heading_font(13.5))
                    .color(p.text),
            );
            ui.add_space(2.0);
        }
        ui.label(RichText::new(body).size(12.0).color(p.text_weak));
    });
}

/// 紧凑提示条：圆角 10、内边距 10/6、字号 12，用于常驻提示（不再像信息条那样占好几行高度）。
pub fn notice_strip(ui: &mut Ui, tone: Tone, text: &str) {
    let p = palette(ui.style());
    let (fg, _) = tone_colors(&p, tone);
    let icon = match tone {
        Tone::Ok => Icon::Check,
        Tone::Warn | Tone::Err => Icon::Warning,
        Tone::Accent | Tone::Neutral => Icon::Info,
    };
    let frame = egui::Frame::new()
        .fill(tone_surface(&p, fg))
        .stroke(Stroke::new(
            1.0_f32,
            with_alpha(fg, if p.dark { 56 } else { 51 }),
        ))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                icons::paint(
                    ui.painter(),
                    Rect::from_center_size(rect.center(), Vec2::splat(14.0)),
                    icon,
                    fg,
                    1.6,
                );
                ui.add(egui::Label::new(RichText::new(text).size(12.0).color(p.text_weak)).wrap());
            });
        });
    paint_tone_edge(ui, &frame.response.rect, tone, fg);
    ui.add_space(6.0);
}

/// `Warn` / `Err` 信息条左缘的 3px 实色竖条（其它色调不加）。
fn paint_tone_edge(ui: &Ui, rect: &Rect, tone: Tone, fg: Color32) {
    if !matches!(tone, Tone::Warn | Tone::Err) {
        return;
    }
    let bar = Rect::from_min_size(
        Pos2::new(rect.left(), rect.top() + 8.0),
        Vec2::new(3.0, (rect.height() - 16.0).max(0.0)),
    );
    ui.painter().rect_filled(bar, CornerRadius::same(2), fg);
}

/// 自定义内容的信息条（图标按色调选择）。
pub fn info_bar_custom(ui: &mut Ui, tone: Tone, add: impl FnOnce(&mut Ui)) {
    let p = palette(ui.style());
    let (fg, _) = tone_colors(&p, tone);
    let icon = match tone {
        Tone::Ok => Icon::Check,
        Tone::Warn | Tone::Err => Icon::Warning,
        Tone::Accent | Tone::Neutral => Icon::Info,
    };
    let frame = egui::Frame::new()
        .fill(tone_surface(&p, fg))
        .stroke(Stroke::new(
            1.0_f32,
            with_alpha(fg, if p.dark { 56 } else { 51 }),
        ))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.horizontal_top(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
                icons::paint(
                    ui.painter(),
                    Rect::from_center_size(rect.center(), Vec2::splat(18.0)),
                    icon,
                    fg,
                    1.6,
                );
                ui.add_space(2.0);
                ui.vertical(|ui| add(ui));
            });
        });
    paint_tone_edge(ui, &frame.response.rect, tone, fg);
    ui.add_space(12.0);
}

/// 输入框：高 34、圆角 10、`input_bg` 底、内边距 12。
///
/// 边框随状态变化（默认 `stroke` / 悬停 `stroke_strong` / 聚焦 1.5px `accent` + 外 2px 焦点环），
/// 所以边框在 `TextEdit` 之后画（`frame(false)` 让 egui 自己不画边框）。
pub fn text_field(ui: &mut Ui, value: &mut String, hint: &str, width: f32) -> Response {
    text_field_impl(ui, value, hint, width, false)
}

/// 密码 / Token 输入框：与 [`text_field`] 同一套外观，`masked` 为真时内容按掩码显示。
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
    let height = 34.0;
    let width = width.min(ui.available_width().max(80.0));
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let radius = CornerRadius::same(10);
    ui.painter().rect_filled(rect, radius, p.input_bg);
    let edit_rect = rect.shrink2(Vec2::new(12.0, 6.0));
    let resp = ui.put(
        edit_rect,
        egui::TextEdit::singleline(value)
            .frame(false)
            .password(masked)
            .hint_text(hint)
            .desired_width(edit_rect.width()),
    );
    if resp.has_focus() {
        ui.painter().rect_stroke(
            rect,
            radius,
            Stroke::new(1.5_f32, p.accent),
            StrokeKind::Inside,
        );
        paint_focus_ring(ui.painter(), rect, 10, &p);
    } else if resp.hovered() || ui.rect_contains_pointer(rect) {
        ui.painter().rect_stroke(
            rect,
            radius,
            Stroke::new(1.0_f32, p.stroke_strong),
            StrokeKind::Inside,
        );
    } else {
        ui.painter().rect_stroke(
            rect,
            radius,
            Stroke::new(1.0_f32, p.stroke),
            StrokeKind::Inside,
        );
    }
    resp
}

/// 搜索框（左侧放大镜图标）：高 34、圆角 10、`input_bg` 底，文字起始 x=30。
pub fn search_field(ui: &mut Ui, text: &mut String, hint: &str) -> Response {
    let p = palette(ui.style());
    let height = 34.0;
    // 上限 320：日志页工具条里搜索框与「暂停」开关要排在同一行（窄窗口的卡片内宽约 450）。
    let width = ui.available_width().clamp(120.0, 320.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let radius = CornerRadius::same(10);
    ui.painter().rect_filled(rect, radius, p.input_bg);
    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 16.0, rect.center().y),
        Vec2::splat(15.0),
    );
    icons::paint(ui.painter(), icon_rect, Icon::Search, p.text_weak, 1.6);
    let edit_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 30.0, rect.top() + 4.0),
        Pos2::new(rect.right() - 8.0, rect.bottom() - 4.0),
    );
    let resp = ui.put(
        edit_rect,
        egui::TextEdit::singleline(text)
            .frame(false)
            .hint_text(hint)
            .desired_width(edit_rect.width()),
    );
    if resp.has_focus() {
        ui.painter().rect_stroke(
            rect,
            radius,
            Stroke::new(1.5_f32, p.accent),
            StrokeKind::Inside,
        );
        paint_focus_ring(ui.painter(), rect, 10, &p);
    } else if ui.rect_contains_pointer(rect) {
        ui.painter().rect_stroke(
            rect,
            radius,
            Stroke::new(1.0_f32, p.stroke_strong),
            StrokeKind::Inside,
        );
    } else {
        ui.painter().rect_stroke(
            rect,
            radius,
            Stroke::new(1.0_f32, p.stroke),
            StrokeKind::Inside,
        );
    }
    resp
}

/// 空状态：图标 40 + 标题 + 说明，上下各留 32。
pub fn empty_state(ui: &mut Ui, icon: Icon, title: &str, hint: &str) {
    let p = palette(ui.style());
    ui.add_space(32.0);
    ui.vertical_centered(|ui| {
        icons::icon(ui, icon, 40.0, p.text_disabled);
        ui.add_space(8.0);
        ui.label(RichText::new(title).size(14.0).color(p.text_weak));
        if !hint.is_empty() {
            ui.add_space(2.0);
            ui.label(RichText::new(hint).size(12.0).color(p.text_disabled));
        }
    });
    ui.add_space(32.0);
}

/// 水平分隔线。
pub fn divider(ui: &mut Ui) {
    let p = palette(ui.style());
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(ui.available_width().max(1.0), 1.0),
        Sense::hover(),
    );
    ui.painter().line_segment(
        [rect.left_center(), rect.right_center()],
        Stroke::new(1.0_f32, p.divider),
    );
}

/// 键值行（用于摘要卡片）。
pub fn key_value(ui: &mut Ui, label: &str, value: &str, mono: bool) {
    let p = palette(ui.style());
    ui.horizontal(|ui| {
        ui.add_sized(
            [LABEL_WIDTH, 20.0],
            egui::Label::new(RichText::new(label).size(12.0).color(p.text_weak)),
        );
        let text = if mono {
            RichText::new(value).monospace().size(12.5).color(p.text)
        } else {
            RichText::new(value).size(13.0).color(p.text)
        };
        ui.label(text);
    });
}

/// 弹层标题行：左侧标题（18）、右侧关闭按钮（32）；返回是否点了关闭。
pub fn modal_title(ui: &mut Ui, title: &str) -> bool {
    ui.horizontal(|ui| {
        let p = palette(ui.style());
        ui.label(
            RichText::new(title)
                .font(icons::heading_font(18.0))
                .color(p.text),
        );
        right_row(ui, |ui| icon_button(ui, Icon::Close, "关闭").clicked())
    })
    .inner
}

/// 设置分组卡（01 §4.2.1 的 `group` 型）：标题行（44 高，图标砖 26 + 标题 15）+ 满宽分隔线 +
/// 内容区。
///
/// 内容区**不加水平内边距**：`switch_row` / `settings_row` 各自带 16 的水平内边距，这样
/// 「整行可点」的悬停底与分隔线能对齐到卡片边缘，不会出现两层缩进。
pub fn settings_group_card<R>(
    ui: &mut Ui,
    icon: Option<Icon>,
    title: &str,
    subtitle: Option<&str>,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    let p = palette(ui.style());
    let header_h = if subtitle.is_some() { 52.0 } else { 44.0 };
    super::theme::group_frame(ui.style())
        .show(ui, |ui| {
            let width = ui.available_width();
            ui.allocate_ui_with_layout(
                Vec2::new(width, header_h),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.add_space(16.0);
                    if let Some(icon) = icon {
                        let (rect, _) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::hover());
                        ui.painter()
                            .rect_filled(rect, CornerRadius::same(8), p.accent_dim);
                        icons::paint(
                            ui.painter(),
                            Rect::from_center_size(rect.center(), Vec2::splat(15.0)),
                            icon,
                            p.accent,
                            1.6,
                        );
                        ui.add_space(8.0);
                    }
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(title)
                                .font(icons::heading_font(15.0))
                                .color(p.text),
                        );
                        if let Some(subtitle) = subtitle {
                            ui.label(RichText::new(subtitle).size(11.5).color(p.text_weak));
                        }
                    });
                },
            );
            divider(ui);
            ui.add_space(4.0);
            let out = add(ui);
            ui.add_space(4.0);
            out
        })
        .inner
}

/// 设置行：左列标题（13.5）+ 说明（11.5，最多两行），右列控件右对齐（01 §4.2.2）。
///
/// 行高下限 48（带说明 56）；右列预留宽度 = `clamp(42% 可用宽, 120..=340)`——够放下输入框/
/// 下拉，又不至于把标题挤没。控件由调用方在右列 `Ui` 里画（它的 `available_width()` 就是
/// 预留宽度）。**可用宽 < 420 时改为上下堆叠**（标题在上、控件占满宽度）：再窄下去右列预留
/// 会把分段控件挤到与文字重叠。
pub fn settings_row<R>(
    ui: &mut Ui,
    title: &str,
    subtitle: Option<&str>,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    let p = palette(ui.style());
    let width = ui.available_width().max(160.0);
    let pad_x = 16.0;
    // 很窄的列（< 300）：标题/说明在上、控件在下占满宽度。阈值不能定太大——会话控制中心的
    // 下拉面板（300–372 宽，扣掉面板内边距只有 ~270–344 可用）里的行标题很短，右列放一个
    // 128 宽的分段/下拉完全放得下；若按 420 判定，面板里每一行都会上下堆叠，面板被撑得老高。
    if width < 300.0 {
        return egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(16, 8))
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new(title).size(13.5).color(p.text));
                    if let Some(subtitle) = subtitle {
                        ui.add(
                            egui::Label::new(RichText::new(subtitle).size(11.5).color(p.text_weak))
                                .wrap(),
                        );
                    }
                    ui.add_space(4.0);
                    add(ui)
                })
                .inner
            })
            .inner;
    }
    let reserve = (width * 0.42).clamp(120.0, 340.0);
    let text_w = (width - reserve - pad_x * 2.0 - 24.0).max(80.0);
    let min_h = if subtitle.is_some() { 56.0 } else { 48.0 };
    // 先量后分配：说明最多两行，超出即截断（不能靠撑高行来放说明）。
    let (title_galley, sub_galley) = {
        let painter = ui.painter();
        let title_galley = painter.layout_no_wrap(
            title.to_owned(),
            FontId::new(13.5, FontFamily::Proportional),
            p.text,
        );
        let sub_galley = subtitle.map(|text| {
            painter.layout(
                text.to_owned(),
                FontId::new(11.5, FontFamily::Proportional),
                p.text_weak,
                text_w,
            )
        });
        (title_galley, sub_galley)
    };
    let title_h = title_galley.size().y;
    // 说明最多两行（约 30px）：再长的说明会被裁到两行，而不是把行撑高。
    let sub_h = sub_galley.as_ref().map_or(0.0, |g| g.size().y.min(30.0));
    let content_h = title_h + if subtitle.is_some() { 3.0 + sub_h } else { 0.0 };
    let height = (content_h + 20.0).max(min_h);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let top = rect.top() + (height - content_h) / 2.0;
    ui.painter()
        .galley(Pos2::new(rect.left() + pad_x, top), title_galley, p.text);
    if let Some(galley) = sub_galley {
        // 说明的绘制裁剪到两行高度内：超出部分不会盖到下一行上。
        let clip = Rect::from_min_size(
            Pos2::new(rect.left() + pad_x, top + title_h + 3.0),
            Vec2::new(text_w, sub_h),
        );
        ui.painter().with_clip_rect(clip).galley(
            Pos2::new(rect.left() + pad_x, top + title_h + 3.0),
            galley,
            p.text_weak,
        );
    }
    // 右列控件：右对齐、垂直居中。用 `new_child` 而不是 `allocate_new_ui`——后者会在父
    // `Ui` 里再分配一次空间（本行已经分配过了），把行高撑成两倍。
    let ctrl_rect = Rect::from_min_max(
        Pos2::new(rect.right() - pad_x - reserve, rect.top()),
        Pos2::new(rect.right() - pad_x, rect.bottom()),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(ctrl_rect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    add(&mut child)
}

/// 行内下拉（右对齐 ComboBox）。
///
/// 宽度取 `min(可用宽, 168)`：控制中心「窗口」面板的右列只有 120–144，写死 168 会盖到标题上。
pub fn select_row<T: Copy + PartialEq>(
    ui: &mut Ui,
    title: &str,
    subtitle: Option<&str>,
    current: T,
    options: &[(T, &str)],
) -> Option<T> {
    let mut picked = None;
    settings_row(ui, title, subtitle, |ui| {
        let selected_text = options
            .iter()
            .find(|(value, _)| *value == current)
            .map_or("", |(_, label)| *label);
        let combo_w = (ui.available_width() - 2.0).clamp(90.0, 168.0);
        egui::ComboBox::from_id_salt(("select_row", title))
            .width(combo_w)
            .selected_text(selected_text)
            .show_ui(ui, |ui| {
                for (value, label) in options {
                    if ui.selectable_label(*value == current, *label).clicked() && *value != current
                    {
                        picked = Some(*value);
                    }
                }
            });
    });
    picked
}

/// 行内滑杆 + 右侧数值胶囊。
///
/// 滑杆宽度取 `clamp(可用宽 − 数值胶囊, 48, 140)`：面板右列窄，写死 140 会把滑杆顶到标题上。
pub fn slider_row(
    ui: &mut Ui,
    title: &str,
    subtitle: Option<&str>,
    value: &mut u8,
    range: std::ops::RangeInclusive<u8>,
    suffix: &str,
    tip: &str,
) -> bool {
    let mut changed = false;
    let p = palette(ui.style());
    settings_row(ui, title, subtitle, |ui| {
        // 数值胶囊（如 "100%"）约占 52px；剩下的给滑杆，但不低于 48（再短就拖不动了）。
        ui.spacing_mut().slider_width = (ui.available_width() - 60.0).clamp(48.0, 140.0);
        // 右对齐布局里先加的在最右：数值胶囊在右，滑杆在它左边。
        pill(ui, &format!("{value}{suffix}"), p.text, p.surface_alt);
        let resp = ui.add(egui::Slider::new(value, range).show_value(false));
        if resp.changed() {
            changed = true;
        }
        // tooltip 挂在滑杆上（整行是 `settings_row`，它不返回 Response）。
        let _ = resp.on_hover_text(tip);
    });
    changed
}

/// 会话状态点颜色：活跃会话按延迟上色（与工具条同源），协商 / 建立中用警告色。
///
/// 主窗口会话 chip 与**会话标签条**共用这一份（02 §5.2 明确要求不要复制第三份同逻辑函数）。
pub(crate) fn session_dot_color(summary: &SessionSummary, p: &Palette) -> Color32 {
    match summary.state {
        SessionState::Active => summary.latency_ms.map_or(p.ok, latency_color),
        SessionState::Negotiating | SessionState::Connecting => p.warn,
        SessionState::Ended => p.text_disabled,
    }
}

/// 会话 chip 里的 ✕：视觉 18×18，**命中区放大到 28×28**（02 §8 的最小命中区要求）。
///
/// 会话标签条与主窗口的会话 chip 共用它（两处的 ✕ 必须长得一模一样）。
pub(crate) fn chip_close_button(ui: &mut Ui, p: &Palette, tip: &str) -> Response {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
    let resp = ui.interact(rect.expand(5.0), ui.id().with("chip_close"), Sense::click());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(5), with_alpha(p.err, 31));
    }
    let color = if resp.hovered() { p.err } else { p.text_weak };
    icons::paint(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(11.0)),
        Icon::Close,
        color,
        1.6,
    );
    focus_ring(ui, &resp, 5, p);
    resp.on_hover_text(tip)
}

/// 单个会话 chip（活动会话条内）：高 34、圆角 10、内边距 12/6。
///
/// 非焦点底 `surface_alt` + 1px `stroke`；焦点底 `accent_dim` + **1.5px** `accent`（现状语义）。
/// 点击 chip（✕ 之外）→ [`SessionViews::activate`]：切焦点并打开/前置控制端会话窗口；
/// ✕ → 只断开这一条会话（`abort_session`），不影响其它会话。
pub fn session_chip(
    ui: &mut Ui,
    sessions: &Arc<SessionViews>,
    manager: &Arc<RemoteManager>,
    summary: &SessionSummary,
) {
    let p = palette(ui.style());
    let focused = summary.focused;
    let mut close_clicked = false;
    let frame = egui::Frame::new()
        .fill(if focused { p.accent_dim } else { p.surface_alt })
        .stroke(Stroke::new(
            if focused { 1.5_f32 } else { 1.0 },
            if focused { p.accent } else { p.stroke },
        ))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(12, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(9.0), Sense::hover());
                ui.painter()
                    .circle_filled(dot_rect.center(), 3.5, session_dot_color(summary, &p));
                ui.label(
                    RichText::new(summary.peer_name.as_str())
                        .strong()
                        .size(12.5)
                        .color(p.text),
                );
                if let Some(ms) = summary.latency_ms {
                    ui.label(
                        RichText::new(format!("{ms} ms"))
                            .size(11.0)
                            .color(latency_color(ms)),
                    );
                }
                if summary.mode != RemoteMode::Control {
                    ui.label(
                        RichText::new(mode_short(summary.mode))
                            .size(11.0)
                            .color(p.accent),
                    );
                }
                if summary.role == SessionRole::Controlled {
                    ui.label(RichText::new("被控中").size(11.0).color(p.warn));
                }
                // ✕ 是 chip 里唯一的交互控件：点它时由按钮消费，不会被当成整块 chip 的切换。
                if chip_close_button(ui, &p, "断开此会话（不影响其它会话）").clicked()
                {
                    close_clicked = true;
                    manager.abort_session(&summary.session_id);
                }
            });
        });
    let rect = frame.response.rect;
    // 整块 chip 可点：用原始指针位置判定（不额外注册点击热区，免得与 ✕ 抢命中顺序）。
    let hovering = ui.rect_contains_pointer(rect);
    if hovering {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if close_clicked {
        return;
    }
    let clicked = ui.input(|i| {
        i.pointer
            .primary_clicked()
            .then(|| i.pointer.interact_pos())
            .flatten()
    });
    if hovering && clicked.is_some_and(|pos| rect.contains(pos)) {
        sessions.activate(ui.ctx(), manager, &summary.session_id, summary.role);
    }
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

/// 在线设备卡（01 §4.3.1）：高 80、圆角 14、`surface` 底 + 描边，悬停描边加强并抬起。
///
/// 未连接态 = 图标砖 40 + 名称/副信息 + 主「进入桌面」/ 次「仅观看」/ 幽灵「文件」/ 星标；
/// 已连接态（`existing` 非空）= 状态点 + 状态文案 +「切换」+「断开」。动作写进 `out`，
/// 卡片本身不碰引擎（widgets 层不该知道会话管理）。
#[expect(
    clippy::too_many_lines,
    reason = "一张卡同时有图标砖、文本列、已连接/未连接两套动作区；按条件拆分会重复传 6 个参数"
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
    let width = ui.available_width().max(220.0);
    let height = 80.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let radius = CornerRadius::same(14);
    // 悬停：描边加强 + shadow-2（「抬起」），**不换底色**（换底色会和已连接态的强调色底打架）。
    if resp.hovered() {
        ui.painter()
            .add(egui::Shape::Rect(shadow_2(&p).as_shape(rect, radius)));
    }
    ui.painter().rect_filled(rect, radius, p.surface);
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(
            1.0_f32,
            if resp.hovered() {
                p.stroke_strong
            } else {
                p.stroke
            },
        ),
        StrokeKind::Inside,
    );

    let inner_rect = rect.shrink2(Vec2::new(14.0, 12.0));
    let mut ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    // 图标砖 40×40（圆角 10，accent_dim 底 + 20 图标）。
    let (tile, _) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::hover());
    ui.painter()
        .rect_filled(tile, CornerRadius::same(10), p.accent_dim);
    icons::paint(
        ui.painter(),
        Rect::from_center_size(tile.center(), Vec2::splat(20.0)),
        Icon::Monitor,
        p.accent,
        1.6,
    );
    ui.add_space(10.0);

    // 文本列给固定宽度：`ui.vertical` 在水平布局里会吃掉全部剩余宽度，不先算好宽度右侧
    // 按钮会被挤出卡片。已连接态按钮更少，文字可以多占一点。
    let reserve = if existing.is_some() { 210.0 } else { 262.0 };
    let text_w = (ui.available_width() - reserve).max(80.0);
    ui.allocate_ui_with_layout(
        Vec2::new(text_w, 46.0),
        Layout::top_down(Align::Min),
        |ui| {
            ui.set_width(text_w);
            ui.add(
                egui::Label::new(
                    RichText::new(name)
                        .font(icons::heading_font(14.5))
                        .color(p.text),
                )
                .truncate(),
            );
            ui.add_space(2.0);
            // 协商中：副信息尾追加「等待对方确认…」——「协商中」三个字对新用户等于没说（02 §4.5）。
            let mut meta_text = meta.to_owned();
            if existing.is_some_and(|session| session.state == SessionState::Negotiating) {
                meta_text.push_str(" · 等待对方确认…");
            }
            ui.add(
                egui::Label::new(RichText::new(meta_text).size(11.5).color(p.text_weak)).truncate(),
            );
        },
    );

    right_row_sized(&mut ui, 34.0, |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        // 右对齐布局里先加的在最右：星标最右，往左依次是次按钮与主按钮。
        let star_color = if is_favorite { p.warn } else { p.text_weak };
        let tip = if is_favorite {
            "取消收藏"
        } else {
            "收藏"
        };
        if icon_button_colored(ui, Icon::Star, tip, Some(star_color)).clicked() {
            *out = Some(DeviceCardAction::ToggleFavorite);
        }
        if let Some(session) = existing {
            if button_sized(ui, "断开", None, ButtonKind::Secondary, 32.0, 13.0)
                .on_hover_text("只结束这条会话，不影响其它连接")
                .clicked()
            {
                *out = Some(DeviceCardAction::Disconnect);
            }
            if button_sized(ui, "切换", None, ButtonKind::Primary, 32.0, 13.0)
                .on_hover_text("切到该会话并前置它的远程窗口")
                .clicked()
            {
                *out = Some(DeviceCardAction::Switch);
            }
            // 状态点 + 状态文案（在按钮左侧）：一眼看出是协商中还是已连接。
            let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
            ui.painter()
                .circle_filled(dot_rect.center(), 4.0, session_dot_color(session, &p));
            ui.label(
                RichText::new(state_label(session.state))
                    .size(11.5)
                    .color(p.text_weak),
            );
        } else {
            if button_sized(ui, "文件", None, ButtonKind::Subtle, 32.0, 13.0)
                .on_hover_text("仅传输文件，不传输画面")
                .clicked()
            {
                *out = Some(DeviceCardAction::Connect(RemoteMode::FileTransfer));
            }
            if button_sized(ui, "仅观看", None, ButtonKind::Secondary, 32.0, 13.0).clicked() {
                *out = Some(DeviceCardAction::Connect(RemoteMode::ViewOnly));
            }
            if button_sized(ui, "进入桌面", None, ButtonKind::Primary, 32.0, 13.0).clicked() {
                *out = Some(DeviceCardAction::Connect(RemoteMode::Control));
            }
        }
    });
}

/// 会话顶部延迟胶囊的固定高度（逻辑点）。
///
/// 胶囊只用固定高度（不由字体撑），这样它和展开后的工具条在垂直方向上完全一致——
/// 收/展切换时上缘位置不动。它同时也是「隐藏态」兜底热区的高度。
pub const PILL_HEIGHT: f32 = 28.0;

/// 胶囊圆角：满圆角（= 高度/2）。
const PILL_RADIUS: u8 = 14;

/// 可点击的胶囊按钮（会话顶部收起态：只显示延迟，点它展开控制中心）。
///
/// 高 28、满圆角、玻璃底（`glass_fill` + `glass_stroke` + shadow-2），悬停换成更实的
/// `surface_raised` 提示「可点」；内容 =（可选）状态点 8 + 延迟文字 12 + `ChevronDown` 12
/// （01 §4.4.5）。`dot` 为 `None` 时不画状态点。
pub fn pill_button(
    ui: &mut Ui,
    dot: Option<Color32>,
    text: &str,
    fg: Color32,
    tip: &str,
) -> Response {
    let p = palette(ui.style());
    let font = FontId::new(12.0, FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, fg);
    let pad_x = 10.0;
    let caret = 12.0;
    // 状态点 8 + 6 间距（与箭头前的 6 间距对称）。
    let dot_w = if dot.is_some() { 8.0 + 6.0 } else { 0.0 };
    let size = Vec2::new(
        galley.size().x + pad_x * 2.0 + caret + 6.0 + dot_w,
        PILL_HEIGHT,
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let radius = CornerRadius::same(PILL_RADIUS);
    let fill = if resp.hovered() {
        p.surface_raised
    } else {
        p.glass_fill
    };
    // 投影先画（在胶囊底下），再画填充与描边。
    ui.painter()
        .add(egui::Shape::Rect(shadow_2(&p).as_shape(rect, radius)));
    ui.painter().rect_filled(rect, radius, fill);
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(1.0_f32, p.glass_stroke),
        StrokeKind::Inside,
    );
    // 顶缘 1px 高光（左右各内缩 10）：模拟玻璃上沿受光。
    ui.painter().line_segment(
        [
            Pos2::new(rect.left() + 10.0, rect.top() + 1.0),
            Pos2::new(rect.right() - 10.0, rect.top() + 1.0),
        ],
        Stroke::new(1.0_f32, p.glass_highlight),
    );
    if let Some(dot) = dot {
        ui.painter().circle_filled(
            Pos2::new(rect.left() + pad_x + 4.0, rect.center().y),
            4.0,
            dot,
        );
    }
    ui.painter().galley(
        Pos2::new(
            rect.left() + pad_x + dot_w,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        fg,
    );
    let caret_rect = Rect::from_center_size(
        Pos2::new(rect.right() - pad_x - caret / 2.0, rect.center().y),
        Vec2::splat(caret),
    );
    icons::paint(
        ui.painter(),
        caret_rect,
        Icon::ChevronDown,
        p.text_weak,
        1.3,
    );
    focus_ring(ui, &resp, PILL_RADIUS, &p);
    resp.on_hover_text(tip)
}

/// 主题按钮在导航栏里的形态：图标 16 + 标签 13，整行可点，高 34、圆角 8。
pub fn nav_theme_button(ui: &mut Ui, icon: Icon, label: &str, tip: &str) -> Response {
    let p = palette(ui.style());
    let width = ui.available_width().max(80.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 34.0), Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(
            rect.shrink2(Vec2::new(0.0, 1.0)),
            CornerRadius::same(8),
            p.surface_alt,
        );
    }
    let icon_rect = Rect::from_min_size(
        Pos2::new(rect.left() + 16.0, rect.center().y - 8.0),
        Vec2::splat(16.0),
    );
    icons::paint(ui.painter(), icon_rect, icon, p.text_weak, 1.6);
    ui.painter().text(
        Pos2::new(rect.left() + 40.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        FontId::new(13.0, FontFamily::Proportional),
        p.text_weak,
    );
    focus_ring(ui, &resp, 8, &p);
    resp.on_hover_text(tip)
}
