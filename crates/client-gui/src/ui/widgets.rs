//! 主题感知的小部件库：Fluent 风的导航项、卡片、开关、按钮、徽标、趋势线等。
//!
//! 所有组件都只读 `ui.style()/ui.visuals()`（经 [`palette`]），不持有状态，也不依赖具体页面。

#![allow(
    clippy::cast_precision_loss,
    reason = "UI 尺寸与采样点在 f32 范围内的精度损失不可感知"
)]

use egui::{
    Align, Color32, CornerRadius, FontFamily, FontId, Layout, Pos2, Rect, Response, RichText,
    Sense, Stroke, StrokeKind, Ui, Vec2,
};

use super::icons::{self, Icon};
use super::theme::{card_frame, palette, Palette};

/// 表单标签列的固定宽度。
pub const LABEL_WIDTH: f32 = 96.0;

/// 语义色调。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// 中性（灰）。
    Neutral,
    /// 强调（系统强调色）。
    Accent,
    /// 成功。
    Ok,
    /// 警告。
    Warn,
    /// 错误。
    Err,
}

/// 色调对应的（前景, 淡背景）颜色。
#[must_use]
pub fn tone_colors(p: &Palette, tone: Tone) -> (Color32, Color32) {
    let fg = match tone {
        Tone::Neutral => p.text_weak,
        Tone::Accent => p.accent,
        Tone::Ok => p.ok,
        Tone::Warn => p.warn,
        Tone::Err => p.err,
    };
    let bg = Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), if p.dark { 40 } else { 26 });
    (fg, bg)
}

/// 页面标题行：左侧标题 + 副标题，右侧动作区。
pub fn page_header(ui: &mut Ui, title: &str, subtitle: &str, right: impl FnOnce(&mut Ui)) {
    let p = palette(ui.style());
    // **必须给这一行固定高度**：`with_layout`/`allocate_new_ui` 会拿到父级剩余的全部高度，
    // 在垂直布局里直接用会把页头撑满整页（后续内容被推到窗口外）。这里先分配一条 54px 的
    // 横向带，左右两侧都在这条带内排布。
    let height = if subtitle.is_empty() { 36.0 } else { 54.0 };
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        Vec2::new(width, height),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.vertical(|ui| {
                ui.label(
                    RichText::new(title)
                        .font(icons::heading_font(26.0))
                        .color(p.text),
                );
                if !subtitle.is_empty() {
                    ui.add_space(2.0);
                    ui.label(RichText::new(subtitle).size(12.5).color(p.text_weak));
                }
            });
            right_row(ui, right);
        },
    );
    ui.add_space(14.0);
}

/// 在一行内右对齐一组控件，高度固定为 32。
///
/// **不要用裸 `ui.with_layout(...)` 做右对齐**：`with_layout` 会拿到父级剩余的全部高度，
/// 在卡片/页面的垂直布局里用会把整行撑到几百像素高（后续内容被推到窗口外）。
pub fn right_row<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    right_row_sized(ui, 32.0, add)
}

/// 同 [`right_row`]，可指定行高（工具条 26、日志行 18 等紧凑场景）。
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
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(8), p.accent_dim);
    icons::paint(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(16.0)),
        icon,
        p.accent,
        1.6,
    );
    ui.add_space(2.0);
    ui.label(
        RichText::new(title)
            .font(icons::heading_font(16.0))
            .color(p.text),
    );
}

/// 卡片标题行（可带左侧图标砖）。
pub fn card_header_with_icon(ui: &mut Ui, icon: Option<Icon>, title: &str, subtitle: Option<&str>) {
    let p = palette(ui.style());
    let Some(icon) = icon else {
        ui.label(
            RichText::new(title)
                .font(icons::heading_font(16.0))
                .color(p.text),
        );
        if let Some(subtitle) = subtitle {
            ui.add_space(2.0);
            ui.label(RichText::new(subtitle).size(12.0).color(p.text_weak));
        }
        return;
    };
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::hover());
        ui.painter()
            .rect_filled(rect, CornerRadius::same(8), p.accent_dim);
        icons::paint(
            ui.painter(),
            Rect::from_center_size(rect.center(), Vec2::splat(16.0)),
            icon,
            p.accent,
            1.6,
        );
        ui.add_space(2.0);
        ui.vertical(|ui| {
            ui.label(
                RichText::new(title)
                    .font(icons::heading_font(16.0))
                    .color(p.text),
            );
            if let Some(subtitle) = subtitle {
                ui.add_space(1.0);
                ui.label(RichText::new(subtitle).size(12.0).color(p.text_weak));
            }
        });
    });
}

/// 左侧导航项（图标 + 文字）；返回点击响应。
pub fn nav_item(ui: &mut Ui, icon: Icon, label: &str, selected: bool) -> Response {
    let p = palette(ui.style());
    let width = ui.available_width().max(80.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 40.0), Sense::click());
    let row = rect.shrink2(Vec2::new(0.0, 2.0));
    if resp.hovered() && !selected {
        ui.painter()
            .rect_filled(row, CornerRadius::same(7), p.surface_alt);
    }
    if selected {
        ui.painter()
            .rect_filled(row, CornerRadius::same(7), p.accent_dim);
        let bar = Rect::from_min_size(
            Pos2::new(row.left() + 1.0, row.top() + 9.0),
            Vec2::new(3.0, row.height() - 18.0),
        );
        ui.painter()
            .rect_filled(bar, CornerRadius::same(2), p.accent);
    }
    let icon_color = if selected { p.accent } else { p.text_weak };
    let icon_rect = Rect::from_min_size(
        Pos2::new(rect.left() + 17.0, rect.center().y - 9.0),
        Vec2::splat(18.0),
    );
    icons::paint(ui.painter(), icon_rect, icon, icon_color, 1.6);
    let font = FontId::new(14.0, FontFamily::Proportional);
    ui.painter().text(
        Pos2::new(rect.left() + 45.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        font,
        p.text,
    );
    resp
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
                    let value_size = if width < 170.0 { 22.0 } else { 27.0 };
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
    let alpha = |a: u8| Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), a);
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

/// Fluent 开关（独立控件）。
pub fn toggle(ui: &mut Ui, value: &mut bool) -> Response {
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(40.0, 22.0), Sense::click());
    if resp.clicked() {
        *value = !*value;
        resp.mark_changed();
    }
    let p = palette(ui.style());
    paint_toggle(ui.painter(), rect, *value, resp.hovered(), &p);
    resp
}

/// 开关 + 标题/说明的整行（整行可点）。
pub fn switch_row(ui: &mut Ui, title: &str, subtitle: Option<&str>, value: &mut bool) -> bool {
    let p = palette(ui.style());
    let width = ui.available_width().max(120.0);
    let text_width = (width - 72.0).max(60.0);
    // 先量后分配：副标题必须换行（远程页的「自动锁屏」说明有两行），固定行高会把它裁掉。
    let (title_galley, sub_galley) = {
        let painter = ui.painter();
        let title_font = FontId::new(14.0, FontFamily::Proportional);
        let sub_font = FontId::new(11.5, FontFamily::Proportional);
        let title_galley = painter.layout_no_wrap(title.to_owned(), title_font, p.text);
        let sub_galley =
            subtitle.map(|text| painter.layout(text.to_owned(), sub_font, p.text_weak, text_width));
        (title_galley, sub_galley)
    };
    let title_h = title_galley.size().y;
    let sub_h = sub_galley.as_ref().map_or(0.0, |galley| galley.size().y);
    let height =
        (9.0 + title_h + if subtitle.is_some() { 3.0 + sub_h } else { 0.0 } + 9.0).max(44.0);
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let row = rect.shrink2(Vec2::new(0.0, 1.0));
    if resp.hovered() {
        ui.painter()
            .rect_filled(row, CornerRadius::same(7), p.surface_alt);
    }
    let text_x = rect.left() + 10.0;
    let top = rect.top() + 9.0;
    ui.painter()
        .galley(Pos2::new(text_x, top), title_galley, p.text);
    if let Some(galley) = sub_galley {
        ui.painter()
            .galley(Pos2::new(text_x, top + title_h + 3.0), galley, p.text_weak);
    }
    let track = Rect::from_center_size(
        Pos2::new(rect.right() - 34.0, rect.center().y),
        Vec2::new(40.0, 22.0),
    );
    paint_toggle(ui.painter(), track, *value, resp.hovered(), &p);
    if resp.clicked() {
        *value = !*value;
        resp.mark_changed();
    }
    resp.changed()
}

fn paint_toggle(painter: &egui::Painter, rect: Rect, on: bool, hovered: bool, p: &Palette) {
    let track = if on {
        if hovered {
            p.accent_hover
        } else {
            p.accent
        }
    } else if hovered {
        if p.dark {
            Color32::from_rgb(0x6A, 0x6A, 0x6A)
        } else {
            Color32::from_rgb(0xB0, 0xB0, 0xB0)
        }
    } else if p.dark {
        Color32::from_rgb(0x5C, 0x5C, 0x5C)
    } else {
        Color32::from_rgb(0xC6, 0xC6, 0xC6)
    };
    painter.rect_filled(rect, CornerRadius::same(11), track);
    let knob_radius = 7.0;
    let knob_x = if on {
        rect.right() - 11.0
    } else {
        rect.left() + 11.0
    };
    painter.circle_filled(
        Pos2::new(knob_x, rect.center().y),
        knob_radius,
        if on { p.on_accent } else { Color32::WHITE },
    );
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

/// 通用按钮：可选前置图标，悬停/按下态由自己绘制。
pub fn button(ui: &mut Ui, label: &str, icon: Option<Icon>, kind: ButtonKind) -> Response {
    button_sized(ui, label, icon, kind, 32.0, 14.0)
}

/// 指定高度与字号的按钮（会话工具条用更紧凑的一档）。
pub fn button_sized(
    ui: &mut Ui,
    label: &str,
    icon: Option<Icon>,
    kind: ButtonKind,
    height: f32,
    font_size: f32,
) -> Response {
    let p = palette(ui.style());
    let font = FontId::new(font_size, FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, p.text);
    let icon_w = if icon.is_some() { 16.0 + 8.0 } else { 0.0 };
    let pad = if height <= 26.0 { 10.0 } else { 14.0 };
    let size = Vec2::new(galley.size().x + icon_w + pad * 2.0, height);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hovered = resp.hovered();
    let (bg, stroke, fg) = match kind {
        ButtonKind::Primary => (
            if hovered { p.accent_hover } else { p.accent },
            Stroke::NONE,
            p.on_accent,
        ),
        ButtonKind::Secondary => (
            if hovered {
                p.surface_alt
            } else {
                p.surface_raised
            },
            Stroke::new(1.0_f32, if hovered { p.stroke_strong } else { p.stroke }),
            p.text,
        ),
        ButtonKind::Subtle => (
            if hovered {
                p.surface_alt
            } else {
                Color32::TRANSPARENT
            },
            Stroke::NONE,
            p.text,
        ),
        ButtonKind::Danger => (
            if hovered {
                Color32::from_rgba_unmultiplied(p.err.r(), p.err.g(), p.err.b(), 32)
            } else {
                Color32::TRANSPARENT
            },
            Stroke::NONE,
            p.err,
        ),
    };
    let radius = CornerRadius::same(6);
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

/// 图标按钮（28×28，悬停出提示）。
pub fn icon_button(ui: &mut Ui, icon: Icon, tip: &str) -> Response {
    icon_button_colored(ui, icon, tip, None)
}

/// 可指定颜色的图标按钮（危险操作用错误色）。
pub fn icon_button_colored(ui: &mut Ui, icon: Icon, tip: &str, color: Option<Color32>) -> Response {
    let p = palette(ui.style());
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), p.surface_alt);
    }
    let icon_rect = Rect::from_center_size(rect.center(), Vec2::splat(17.0));
    icons::paint(
        ui.painter(),
        icon_rect,
        icon,
        color.unwrap_or(if resp.hovered() { p.text } else { p.text_weak }),
        1.6,
    );
    resp.on_hover_text(tip)
}

/// 工具条图标按钮（28px 触控区，悬停浅底，圆角 7）。
pub fn toolbar_icon(ui: &mut Ui, icon: Icon, tip: &str) -> Response {
    toolbar_icon_colored(ui, icon, tip, None)
}

/// 可指定颜色的工具条图标按钮（危险操作用错误色）。
pub fn toolbar_icon_colored(
    ui: &mut Ui,
    icon: Icon,
    tip: &str,
    color: Option<Color32>,
) -> Response {
    let p = palette(ui.style());
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(7), p.surface_alt);
    }
    let icon_rect = Rect::from_center_size(rect.center(), Vec2::splat(17.0));
    icons::paint(
        ui.painter(),
        icon_rect,
        icon,
        color.unwrap_or(if resp.hovered() { p.text } else { p.text_weak }),
        1.6,
    );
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
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
    let hovered = resp.hovered() && enabled;
    let radius = CornerRadius::same(7);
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
        Rect::from_center_size(rect.center(), Vec2::splat(17.0)),
        icon,
        color,
        1.6,
    );
    if enabled {
        resp.on_hover_text(tip)
    } else {
        resp.on_disabled_hover_text(tip)
    }
}

/// 工具条里的关闭会话按钮：错误色图标，悬停淡红底，和普通工具图标拉开权重。
pub fn toolbar_close(ui: &mut Ui, tip: &str) -> Response {
    let p = palette(ui.style());
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(7),
            Color32::from_rgba_unmultiplied(p.err.r(), p.err.g(), p.err.b(), 34),
        );
    }
    icons::paint(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(17.0)),
        Icon::Close,
        p.err,
        1.6,
    );
    resp.on_hover_text(tip)
}

/// 工具条分组竖线：1px 高 16px、左右留白（替代通高 `ui.separator()` 的长竖线）。
pub fn toolbar_divider(ui: &mut Ui) {
    let p = palette(ui.style());
    let (rect, _) = ui.allocate_exact_size(Vec2::new(11.0, 20.0), Sense::hover());
    let x = rect.center().x;
    ui.painter().line_segment(
        [
            Pos2::new(x, rect.center().y - 8.0),
            Pos2::new(x, rect.center().y + 8.0),
        ],
        Stroke::new(1.0_f32, p.divider),
    );
}

/// 带图标的小芯片按钮（工具条上的档位摘要 + 设置入口）。
///
/// 比无框文字按钮多一圈浅底与描边：它既是「当前画质 / 帧率」读数，也是打开会话设置的入口。
pub fn summary_chip(ui: &mut Ui, icon: Icon, text: &str, tip: &str) -> Response {
    let p = palette(ui.style());
    let font = FontId::new(12.5, FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, p.text);
    let height = 26.0;
    let icon_w = 15.0 + 5.0;
    let pad = 8.0;
    let size = Vec2::new(galley.size().x + icon_w + pad * 2.0, height);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let radius = CornerRadius::same(8);
    ui.painter().rect_filled(
        rect,
        radius,
        if resp.hovered() {
            p.surface_alt
        } else {
            p.surface_raised
        },
    );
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
    let icon_rect = Rect::from_min_size(
        Pos2::new(rect.left() + pad, rect.center().y - 7.0),
        Vec2::splat(14.0),
    );
    icons::paint(ui.painter(), icon_rect, icon, p.text_weak, 1.6);
    ui.painter().galley(
        Pos2::new(
            rect.left() + pad + icon_w,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        p.text,
    );
    resp.on_hover_text(tip)
}

/// 分段控件（Fluent 的 pill 组）。
pub fn segmented<T: Copy + PartialEq>(ui: &mut Ui, current: T, options: &[(T, &str)]) -> Option<T> {
    let p = palette(ui.style());
    let font = FontId::new(13.0, FontFamily::Proportional);
    let galleys: Vec<_> = options
        .iter()
        .map(|(_, label)| {
            ui.painter()
                .layout_no_wrap((*label).to_owned(), font.clone(), p.text)
        })
        .collect();
    let pad = 12.0;
    let height = 32.0;
    // 每段之间留 2px：否则相邻选项的文字会连成一片（「全部信息警告…」），读不出边界。
    let gap = 2.0;
    let widths: Vec<f32> = galleys
        .iter()
        .map(|g| g.size().x + pad * 2.0 + gap)
        .collect();
    let total: f32 = widths.iter().sum::<f32>() - gap;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(total, height), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(8), p.surface_alt);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(8),
        Stroke::new(1.0_f32, p.stroke),
        StrokeKind::Inside,
    );
    let mut x = rect.left();
    let mut picked = None;
    for (i, (value, label)) in options.iter().enumerate() {
        let seg = Rect::from_min_size(Pos2::new(x, rect.top()), Vec2::new(widths[i], height));
        let selected = *value == current;
        let resp = ui.interact(seg, ui.id().with(("segmented", i, *label)), Sense::click());
        if selected {
            let pill = seg.shrink2(Vec2::new(2.0, 3.0));
            ui.painter()
                .rect_filled(pill, CornerRadius::same(6), p.surface);
            ui.painter().rect_stroke(
                pill,
                CornerRadius::same(6),
                Stroke::new(1.0_f32, p.stroke),
                StrokeKind::Inside,
            );
        } else if resp.hovered() {
            ui.painter().rect_filled(
                seg.shrink2(Vec2::new(2.0, 3.0)),
                CornerRadius::same(6),
                p.surface_raised,
            );
        }
        let galley = galleys[i].clone();
        ui.painter().galley(
            Pos2::new(
                seg.center().x - galley.size().x / 2.0,
                seg.center().y - galley.size().y / 2.0,
            ),
            galley,
            if selected { p.text } else { p.text_weak },
        );
        if resp.clicked() && !selected {
            picked = Some(*value);
        }
        x += widths[i];
    }
    picked
}

/// 小号着色胶囊标签（非交互）。
pub fn pill(ui: &mut Ui, text: &str, fg: Color32, bg: Color32) {
    let font = egui::TextStyle::Small.resolve(ui.style());
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, fg);
    let padding = Vec2::new(8.0, 3.0);
    let (rect, _) = ui.allocate_exact_size(galley.size() + padding * 2.0, Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(7), bg);
    ui.painter().galley(rect.min + padding, galley, fg);
}

/// 语义徽标（可带图标）；返回响应，调用方可链 `.on_hover_text(..)` 挂提示。
pub fn badge(ui: &mut Ui, text: &str, tone: Tone, icon: Option<Icon>) -> Response {
    let p = palette(ui.style());
    let (fg, bg) = tone_colors(&p, tone);
    let font = egui::TextStyle::Small.resolve(ui.style());
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, fg);
    let icon_w = if icon.is_some() { 15.0 } else { 0.0 };
    let pad = Vec2::new(8.0, 3.0);
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::new(
            galley.size().x + icon_w + pad.x * 2.0,
            galley.size().y + pad.y * 2.0,
        ),
        Sense::hover(),
    );
    ui.painter().rect_filled(rect, CornerRadius::same(7), bg);
    let mut x = rect.left() + pad.x;
    if let Some(icon) = icon {
        let icon_rect = Rect::from_min_size(Pos2::new(x, rect.center().y - 7.5), Vec2::splat(15.0));
        icons::paint(ui.painter(), icon_rect, icon, fg, 1.6);
        x += 15.0;
    }
    ui.painter().galley(
        Pos2::new(x, rect.center().y - galley.size().y / 2.0),
        galley,
        fg,
    );
    resp
}

/// 8px 状态圆点 + 文本。
pub fn status_dot(ui: &mut Ui, color: Color32, label: &str) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
        ui.painter().circle_filled(rect.center(), 4.0, color);
        ui.label(label);
    });
}

/// 信息条：淡色底 + 左侧图标 + 标题/正文。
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

/// 紧凑提示条：单行小字号 + 小内边距，用于常驻提示（不再像信息条那样占好几行高度）。
pub fn notice_strip(ui: &mut Ui, tone: Tone, text: &str) {
    let p = palette(ui.style());
    let (fg, bg) = tone_colors(&p, tone);
    egui::Frame::new()
        .fill(bg)
        .stroke(Stroke::new(
            1.0_f32,
            Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), 60),
        ))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(9, 5))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("●").size(10.0).color(fg));
                ui.add(egui::Label::new(RichText::new(text).size(12.0).color(p.text_weak)).wrap());
            });
        });
    ui.add_space(6.0);
}

/// 自定义内容的信息条（图标按色调选择）。
pub fn info_bar_custom(ui: &mut Ui, tone: Tone, add: impl FnOnce(&mut Ui)) {
    let p = palette(ui.style());
    let (fg, bg) = tone_colors(&p, tone);
    let icon = match tone {
        Tone::Ok => Icon::Check,
        Tone::Warn | Tone::Err => Icon::Warning,
        Tone::Accent | Tone::Neutral => Icon::Info,
    };
    egui::Frame::new()
        .fill(bg)
        .stroke(Stroke::new(
            1.0_f32,
            Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), 70),
        ))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(12, 10))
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
    ui.add_space(8.0);
}

/// 搜索框（左侧放大镜图标）。
pub fn search_field(ui: &mut Ui, text: &mut String, hint: &str) -> Response {
    let p = palette(ui.style());
    let height = 32.0;
    // 上限 280：日志页工具条里搜索框与「暂停」开关要排在同一行（760 窗口的卡片内宽约 450）。
    let width = ui.available_width().clamp(120.0, 280.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(6), p.surface_raised);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(6),
        Stroke::new(1.0_f32, p.stroke),
        StrokeKind::Inside,
    );
    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 16.0, rect.center().y),
        Vec2::splat(15.0),
    );
    icons::paint(ui.painter(), icon_rect, Icon::Search, p.text_weak, 1.6);
    let edit_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 30.0, rect.top() + 3.0),
        Pos2::new(rect.right() - 6.0, rect.bottom() - 3.0),
    );
    ui.put(
        edit_rect,
        egui::TextEdit::singleline(text)
            .frame(false)
            .hint_text(hint)
            .desired_width(edit_rect.width()),
    )
}

/// 空状态：图标 + 标题 + 说明，垂直居中。
pub fn empty_state(ui: &mut Ui, icon: Icon, title: &str, hint: &str) {
    let p = palette(ui.style());
    ui.add_space(18.0);
    ui.vertical_centered(|ui| {
        icons::icon(ui, icon, 30.0, p.text_disabled);
        ui.add_space(6.0);
        ui.label(RichText::new(title).size(14.0).color(p.text_weak));
        if !hint.is_empty() {
            ui.label(RichText::new(hint).size(12.0).color(p.text_disabled));
        }
    });
    ui.add_space(18.0);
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

/// 左侧固定宽度的小号弱色标签 + 右侧内容。
pub fn labeled_row(ui: &mut Ui, label: &str, body: impl FnOnce(&mut Ui)) {
    let p = palette(ui.style());
    ui.horizontal(|ui| {
        ui.add_sized(
            [LABEL_WIDTH, ui.spacing().interact_size.y],
            egui::Label::new(RichText::new(label).size(12.0).color(p.text_weak)),
        );
        body(ui);
    });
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

/// 弹层标题行：左侧标题、右侧关闭图标；返回是否点了关闭。
pub fn modal_title(ui: &mut Ui, title: &str) -> bool {
    ui.horizontal(|ui| {
        let p = palette(ui.style());
        ui.label(
            RichText::new(title)
                .font(icons::heading_font(20.0))
                .color(p.text),
        );
        right_row(ui, |ui| icon_button(ui, Icon::Close, "关闭").clicked())
    })
    .inner
}

/// 会话顶部延迟胶囊的固定高度（逻辑点）。
///
/// 胶囊只用固定高度（不由字体撑），这样它和展开后的贴顶面板在垂直方向上完全一致——
/// 收/展切换时上缘位置不动。它同时也是「隐藏态」兜底热区的高度。
pub const PILL_HEIGHT: f32 = 20.0;

/// 可点击的胶囊按钮（会话顶部收起态：只显示延迟，点它展开工具条面板）。
///
/// 视觉上**紧贴窗口上缘**：上角直角、下角圆角，读起来像从窗口边沿垂下来的一枚小舌片；
/// 右侧带一枚向下箭头（"点我展开"）。刻意做得比普通按钮小一号（[`PILL_HEIGHT`] 固定高、
/// 横向内边距 8），因为它长期盖在画面上。
pub fn pill_button(ui: &mut Ui, text: &str, fg: Color32, tip: &str) -> Response {
    let p = palette(ui.style());
    let font = FontId::new(12.0, FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, fg);
    let pad_x = 10.0;
    let caret = 11.0;
    let size = Vec2::new(galley.size().x + pad_x * 2.0 + caret + 2.0, PILL_HEIGHT);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let bg = if resp.hovered() {
        p.surface_raised
    } else {
        Color32::from_rgba_unmultiplied(p.surface.r(), p.surface.g(), p.surface.b(), 236)
    };
    // 上缘贴齐窗口边沿：上角不圆，才不会露出两道缝；下角 10px 与展开态面板的圆角呼应。
    let corner = CornerRadius {
        nw: 0,
        ne: 0,
        sw: 10,
        se: 10,
    };
    ui.painter().rect_filled(rect, corner, bg);
    // 底缘一根细线，让贴顶胶囊在黑色画面上有清晰的收口。
    ui.painter().line_segment(
        [
            Pos2::new(rect.left() + 8.0, rect.bottom() - 0.5),
            Pos2::new(rect.right() - 8.0, rect.bottom() - 0.5),
        ],
        Stroke::new(1.0_f32, p.stroke_strong),
    );
    ui.painter().galley(
        Pos2::new(rect.left() + pad_x, rect.center().y - galley.size().y / 2.0),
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
    resp.on_hover_text(tip)
}

/// 主题按钮在导航栏里的形态：图标 + 标签，整行可点。
pub fn nav_theme_button(ui: &mut Ui, icon: Icon, label: &str, tip: &str) -> Response {
    let p = palette(ui.style());
    let width = ui.available_width().max(80.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 34.0), Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(
            rect.shrink2(Vec2::new(0.0, 1.0)),
            CornerRadius::same(6),
            p.surface_alt,
        );
    }
    let icon_rect = Rect::from_min_size(
        Pos2::new(rect.left() + 17.0, rect.center().y - 8.0),
        Vec2::splat(16.0),
    );
    icons::paint(ui.painter(), icon_rect, icon, p.text_weak, 1.6);
    ui.painter().text(
        Pos2::new(rect.left() + 41.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        FontId::new(13.0, FontFamily::Proportional),
        p.text_weak,
    );
    resp.on_hover_text(tip)
}
