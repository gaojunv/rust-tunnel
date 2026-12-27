//! 状态页：连接概览、延迟趋势与最近隧道。
//!
//! 统计块固定 2×2：第一行是实时指标（延迟、活跃隧道），第二行是计数指标（等待拨号、在线时长）；
//! 布局不随窗口宽度变化，宽度自适应性交给 `stat_tile` 内部。
//!
//! 页面只读 [`ClientStatus`] 与 [`StatusHistory`]，自身不持有状态：趋势采样由调用方每帧调用
//! [`StatusHistory::sample`] 推进，这里只负责把快照画成 Fluent 风的实色层次。

#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "趋势点就是 f32：RTT 的 f64→f32、隧道数的 usize→f32 误差远小于一个像素，\
              这些转换属于采样类型定义本身"
)]
#![allow(
    clippy::module_name_repetitions,
    reason = "`StatusHistory` 是跨模块公开的类型名（主窗口持有一份），改成 `History` 会让调用处失去语境"
)]

use std::collections::VecDeque;
use std::time::{Duration, Instant, SystemTime};

use egui::{Align, Color32, Layout, Pos2, Rect, Sense, Ui, Vec2};
use rust_tunnel_client::ClientStatus;

use crate::service_watch::{passive_notice, IdentityOwner};
use crate::tray::TrayState;

use super::icons::{self, Icon};
use super::theme::{self, palette, Palette};
use super::widgets::{self, info_bar, stat_tile, Tone};

/// 趋势线容量：与页面上「近 60 秒」的文案一致（约 1 Hz × 60）。
const HISTORY_CAPACITY: usize = 60;

/// 采样周期。
const SAMPLE_PERIOD: Duration = Duration::from_secs(1);

/// 最近隧道一次展示的行数；超出部分在卡片内滚动查看。
const RECENT_TUNNEL_ROWS: usize = 8;

/// RTT 与活跃隧道数的秒级趋势（约 1 Hz、容量 60），供状态页画迷你趋势线。
///
/// `None` 是**断点**而不是数值 0：未连接时会写入，长时间没有新采样时也会补上。
/// 趋势线在断点处不连线，因此「断开」与「延迟 0 ms / 零隧道」在视觉上不会混为一谈。
pub struct StatusHistory {
    /// RTT 采样（毫秒）。
    rtt: VecDeque<Option<f32>>,
    /// 活跃隧道数采样。
    tunnels: VecDeque<Option<f32>>,
    /// 上一次采样的时刻。
    last_sample: Instant,
}

impl Default for StatusHistory {
    fn default() -> Self {
        Self {
            rtt: VecDeque::with_capacity(HISTORY_CAPACITY),
            tunnels: VecDeque::with_capacity(HISTORY_CAPACITY),
            last_sample: Instant::now(),
        }
    }
}

impl StatusHistory {
    /// 推进采样：距上次采样满一个周期才写入，并补齐期间漏掉的秒数（写作断点）。
    ///
    /// 调用方每帧调用即可。窗口被隐藏或进程挂起很久时**不逐秒补满**：超过容量的旧秒数
    /// 对「最近 60 秒」的语义已经没有展示价值，直接清空后只写当前值。
    pub fn sample(&mut self, status: &ClientStatus, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last_sample);
        if elapsed < SAMPLE_PERIOD {
            return;
        }
        let missed = usize::try_from(elapsed.as_secs()).unwrap_or(usize::MAX);
        if missed > HISTORY_CAPACITY {
            self.rtt.clear();
            self.tunnels.clear();
        } else {
            // 本次采样本身代表最近一个周期，之前每个漏掉的周期各补一个断点。
            for _ in 1..missed {
                self.push(None, None);
            }
        }
        let (rtt, tunnels) = live_values(status);
        self.push(rtt, tunnels);
        self.last_sample = now;
    }

    /// RTT 采样序列（毫秒）；`None` 为断点。
    #[must_use]
    pub fn rtt(&self) -> &[Option<f32>] {
        // `push` 每次写入后都会 `make_contiguous`，故第一段切片就是全部内容。
        self.rtt.as_slices().0
    }

    /// 活跃隧道数采样序列；`None` 为断点。
    ///
    /// v2 §6.24 把趋势线从统计卡移走（趋势线全页只在 hero 卡出现一次），目前只有单测
    /// 消费这条序列；保留采样与接口以免将来要画隧道趋势时还要重做采样。
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "隧道数趋势采样目前仅单测消费（v2 §6.24 去掉了统计卡趋势线）"
        )
    )]
    #[must_use]
    pub fn tunnels(&self) -> &[Option<f32>] {
        // 理由同 `rtt()`。
        self.tunnels.as_slices().0
    }

    /// 写入一对采样并维持容量。
    fn push(&mut self, rtt: Option<f32>, tunnels: Option<f32>) {
        self.rtt.push_back(rtt);
        self.tunnels.push_back(tunnels);
        while self.rtt.len() > HISTORY_CAPACITY {
            self.rtt.pop_front();
        }
        while self.tunnels.len() > HISTORY_CAPACITY {
            self.tunnels.pop_front();
        }
        // `pop_front` 会让环形缓冲回绕，而 `rtt()`/`tunnels()` 只交第一段切片：
        // 每次写入后立刻摆平，保证它们始终是完整序列。
        self.rtt.make_contiguous();
        self.tunnels.make_contiguous();
    }
}

/// 当前时刻应写入趋势线的值；未连接时两侧都是断点。
fn live_values(status: &ClientStatus) -> (Option<f32>, Option<f32>) {
    if !status.connected {
        return (None, None);
    }
    (
        status.rtt_ms.map(|ms| ms as f32),
        Some(status.active_tunnels as f32),
    )
}

/// 状态页页头「快捷操作」菜单里的动作（由 `main.rs` 统一执行）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickAction {
    /// 立即重连（置 `reconnect_requested`）。
    Reconnect,
    /// 切到「远程」页。
    Remote,
    /// 切到「设置」页。
    Settings,
    /// 切到「日志」页。
    Logs,
}

/// 快捷操作弹层的开关状态键（`ctx.data` 临时值）。
const QUICK_OPEN_KEY: &str = "v6_status_quick_open";

/// 状态页入口（v6 F3 卡片工作台）。
///
/// 结构：页头（右侧「⚡ 快捷操作 Ctrl K」玻璃药丸 + 弹层）→（服务接管 / 最近错误提示条）→
/// Bento 栅格：极光 hero 卡（2/3）+ 延迟折线卡（1/3）→ 三枚统计瓦片 → 最近隧道玻璃卡。
/// 内容区窄于 700 时退化为单列堆叠。
pub fn show(
    ui: &mut Ui,
    status: &ClientStatus,
    owner: IdentityOwner,
    history: &StatusHistory,
    quick: &mut Option<QuickAction>,
) {
    let state = TrayState::from_status_with_service(status, owner);
    widgets::scroll_area(ui, "status_page", |ui| {
        status_header(ui, quick);
        if owner.is_service() {
            info_bar(ui, Tone::Warn, None, passive_notice());
            ui.add_space(8.0);
        }
        if let Some(error) = status.last_error.as_deref() {
            info_bar(ui, Tone::Err, Some("最近错误"), error);
            ui.add_space(8.0);
        }
        bento(ui, status, state, history);
    });
}

/// 页头 + 右侧「⚡ 快捷操作 Ctrl K」玻璃药丸（点开玻璃弹层：立即重连 / 远程控制 /
/// 设置 / 日志）。
fn status_header(ui: &mut Ui, quick: &mut Option<QuickAction>) {
    let p = palette(ui.style());
    let open_id = ui.id().with(QUICK_OPEN_KEY);
    let mut open = ui.ctx().data(|d| d.get_temp::<bool>(open_id)).unwrap_or(false);
    let mut pill_resp: Option<egui::Response> = None;
    widgets::page_header(ui, "状态", "连接与隧道概览", |ui| {
        pill_resp = Some(quick_pill(ui, &p));
    });
    let Some(pill) = pill_resp else { return };
    if pill.clicked() {
        open = !open;
    }
    let mut popup_rect: Option<Rect> = None;
    if open {
        let anchor = pill.rect.left_bottom() + Vec2::new(0.0, 6.0);
        let mut picked: Option<QuickAction> = None;
        let area = egui::Area::new(ui.id().with("status_quick_popup"))
            .order(egui::Order::Foreground)
            .fixed_pos(anchor)
            .show(ui.ctx(), |ui| {
                theme::panel_frame(ui.style())
                    .inner_margin(egui::Margin::symmetric(8, 8))
                    .show(ui, |ui| {
                        ui.set_width(224.0);
                        if quick_row(ui, Icon::Refresh, "立即重连", "Ctrl R", &p).clicked() {
                            picked = Some(QuickAction::Reconnect);
                        }
                        if quick_row(ui, Icon::Monitor, "远程控制", "", &p).clicked() {
                            picked = Some(QuickAction::Remote);
                        }
                        if quick_row(ui, Icon::Settings, "设置", "", &p).clicked() {
                            picked = Some(QuickAction::Settings);
                        }
                        if quick_row(ui, Icon::List, "日志", "", &p).clicked() {
                            picked = Some(QuickAction::Logs);
                        }
                    });
            });
        popup_rect = Some(area.response.rect);
        if let Some(action) = picked {
            *quick = Some(action);
            open = false;
        }
    }
    let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
    let clicked_outside = ui.input(|i| i.pointer.any_pressed())
        && !pill.hovered()
        && popup_rect.is_some_and(|rect| !ui.ctx().pointer_latest_pos().is_some_and(|pos| rect.contains(pos)));
    if esc || clicked_outside {
        open = false;
    }
    ui.ctx().data_mut(|d| d.insert_temp(open_id, open));
}

/// 页头右侧的「⚡ 快捷操作  Ctrl K」玻璃药丸（高 34、r11、`glass_plate` 底 + 细描边）。
fn quick_pill(ui: &mut Ui, p: &Palette) -> egui::Response {
    let label_font = theme::font_label();
    let icon_w = 15.0;
    let label_w = ui
        .painter()
        .layout_no_wrap("快捷操作".to_owned(), label_font.clone(), Color32::WHITE)
        .size()
        .x;
    let kbd_w = 44.0;
    let width = 12.0 + icon_w + 8.0 + label_w + 8.0 + kbd_w + 8.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 34.0), Sense::click());
    let hover_t = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("hv"), resp.hovered(), 0.12);
    ui.painter().rect_filled(rect, egui::CornerRadius::same(11), p.glass_plate);
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::same(11),
        egui::Stroke::new(1.0_f32, p.glass_plate_line),
        egui::StrokeKind::Inside,
    );
    if hover_t > 0.01 {
        ui.painter().rect_filled(
            rect,
            egui::CornerRadius::same(11),
            theme::mix_color(Color32::TRANSPARENT, p.glass_plate_hover, hover_t),
        );
    }
    icons::paint(
        ui.painter(),
        Rect::from_min_size(Pos2::new(rect.left() + 12.0, rect.center().y - 7.5), Vec2::splat(15.0)),
        Icon::Command,
        p.accent,
        1.7,
    );
    ui.painter().text(
        Pos2::new(rect.left() + 12.0 + icon_w + 8.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        "快捷操作",
        label_font,
        p.text_1,
    );
    let kbd_rect = Rect::from_min_size(
        Pos2::new(rect.right() - 8.0 - kbd_w, rect.center().y - 10.0),
        Vec2::new(kbd_w, 20.0),
    );
    ui.painter()
        .rect_filled(kbd_rect, egui::CornerRadius::same(6), p.glass_chip);
    ui.painter().text(
        kbd_rect.center(),
        egui::Align2::CENTER_CENTER,
        "Ctrl K",
        theme::font_num_s(),
        p.text_2,
    );
    resp
}

/// 快捷操作弹层里的一行：图标 + 标签 + 右侧 kbd；hover `glass_chip` 圆角底。
fn quick_row(ui: &mut Ui, icon: Icon, label: &str, kbd: &str, p: &Palette) -> egui::Response {
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 34.0), Sense::click());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(10), p.glass_chip);
    }
    icons::paint(
        ui.painter(),
        Rect::from_min_size(Pos2::new(rect.left() + 9.0, rect.center().y - 7.5), Vec2::splat(15.0)),
        icon,
        p.text_2,
        1.7,
    );
    ui.painter().text(
        Pos2::new(rect.left() + 9.0 + 15.0 + 9.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        theme::font_label(),
        if resp.hovered() { p.text_1 } else { p.text_2 },
    );
    if !kbd.is_empty() {
        ui.painter().text(
            Pos2::new(rect.right() - 9.0, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            kbd,
            theme::font_num_s(),
            p.text_3,
        );
    }
    if resp.hovered() {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Bento 栅格：宽内容区（≥ 700）两列（hero 2/3 + 延迟 1/3）→ 统计瓦片 → 隧道卡；
/// 窄内容区退化为单列堆叠。
fn bento(ui: &mut Ui, status: &ClientStatus, state: TrayState, history: &StatusHistory) {
    let gap = 12.0;
    let avail = ui.available_width();
    if avail >= 700.0 {
        let right_w = ((avail - gap) / 3.0).max(200.0);
        let left_w = (avail - gap - right_w).max(240.0);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, 204.0),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(left_w);
                    hero_bento(ui, status, state);
                },
            );
            ui.allocate_ui_with_layout(
                Vec2::new(right_w, 204.0),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(right_w);
                    latency_card(ui, status, history);
                },
            );
        });
        ui.add_space(gap);
        stat_row(ui, status);
        ui.add_space(gap);
        tunnels_card(ui, status);
    } else {
        hero_bento(ui, status, state);
        ui.add_space(gap);
        latency_card(ui, status, history);
        ui.add_space(gap);
        stat_row(ui, status);
        ui.add_space(gap);
        tunnels_card(ui, status);
    }
}

/// 托盘态 → 状态文案（与托盘首行保持同一套说法）。
const fn state_label(state: TrayState) -> &'static str {
    match state {
        TrayState::Connected => "已连接",
        TrayState::Reconnecting => "重连中",
        TrayState::Offline => "离线",
        TrayState::ServiceOwned => "服务接管",
    }
}

/// 托盘态 → 极光卡里的小标签文案。
const fn state_pill(state: TrayState) -> &'static str {
    match state {
        TrayState::Connected => "控制通道在线",
        TrayState::Reconnecting => "正在重连",
        TrayState::Offline => "未连接",
        TrayState::ServiceOwned => "服务接管中",
    }
}

/// Bento 主卡（极光渐变卡，两主题都保持深靛底）：r26、高 204、padding 24/26；
/// 左上：状态点 10 + 状态 22 Semibold 白字 + 状态小标签；其下服务器 mono 行；底部身份标签。
fn hero_bento(ui: &mut Ui, status: &ClientStatus, state: TrayState) {
    let p = palette(ui.style());
    let frame = egui::Frame::new()
        .fill(Color32::from_rgb(0x1D, 0x21, 0x52))
        .stroke(egui::Stroke::new(
            1.0_f32,
            Color32::from_rgba_unmultiplied(255, 255, 255, 40),
        ))
        .corner_radius(egui::CornerRadius::same(26))
        .inner_margin(egui::Margin::symmetric(26, 22))
        .shadow(theme::shadow_2(&p));
    frame.show(ui, |ui| {
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 160.0), Sense::hover());
        let painter = ui.painter();
        // 极光主卡装饰：一枚细环（右下、整圆在内容矩形内）——低 alpha 浅色在 egui 线性
        // 预乘下会被放大成实心亮块，这里用与卡底预混的不透明色描边，只有层层微光感。
        // 整圆必须落在内容矩形内（painter 不裁剪，越界会画到卡外）。
        let ring_c = Pos2::new(rect.right() - 96.0, rect.top() + 80.0);
        let base_c = Color32::from_rgb(0x1D, 0x21, 0x52);
        painter.circle_stroke(
            ring_c,
            70.0,
            egui::Stroke::new(1.0_f32, theme::mix_color(base_c, Color32::from_rgb(0xA7, 0x8B, 0xFA), 0.34)),
        );
        painter.circle_stroke(
            ring_c,
            46.0,
            egui::Stroke::new(1.0_f32, theme::mix_color(base_c, Color32::from_rgb(0xA7, 0x8B, 0xFA), 0.22)),
        );
        // ① 状态行
        let dot_color = match state {
            TrayState::Connected => Color32::from_rgb(0x3D, 0xDC, 0x97),
            TrayState::Reconnecting => Color32::from_rgb(0xF5, 0xB5, 0x44),
            TrayState::ServiceOwned => Color32::from_rgb(0x2E, 0xD0, 0xD4),
            TrayState::Offline => Color32::from_rgb(0x8A, 0x91, 0xA6),
        };
        let cy = rect.top() + 16.0;
        painter.circle_filled(Pos2::new(rect.left() + 5.0, cy), 5.0, dot_color);
        let title_galley = painter.layout_no_wrap(
            state_label(state).to_owned(),
            icons::heading_font(22.0),
            Color32::from_rgb(0xF2, 0xF4, 0xFA),
        );
        let title_w = title_galley.size().x;
        painter.galley(Pos2::new(rect.left() + 20.0, cy - title_galley.size().y / 2.0), title_galley, Color32::WHITE);
        // 状态小标签
        let pill_text = state_pill(state);
        let pill_font = theme::font_caption();
        let pill_galley = painter.layout_no_wrap(pill_text.to_owned(), pill_font, Color32::from_rgb(0x5C, 0xE3, 0xAC));
        let pill_rect = Rect::from_min_size(
            Pos2::new(rect.left() + 20.0 + title_w + 12.0, cy - 11.0),
            Vec2::new(pill_galley.size().x + 16.0, 22.0),
        );
        painter.rect_filled(pill_rect, egui::CornerRadius::same(7), Color32::from_rgba_unmultiplied(0x3D, 0xDC, 0x97, 28));
        painter.galley(
            Pos2::new(pill_rect.left() + 8.0, pill_rect.center().y - pill_galley.size().y / 2.0),
            pill_galley,
            Color32::WHITE,
        );
        // ② 服务器行
        let srv_y = rect.top() + 62.0;
        icons::paint(
            painter,
            Rect::from_min_size(Pos2::new(rect.left(), srv_y - 7.0), Vec2::splat(14.0)),
            Icon::Server,
            Color32::from_rgb(0xB6, 0xBD, 0xD8),
            1.6,
        );
        let server = if status.server.is_empty() {
            "未配置服务器"
        } else {
            status.server.as_str()
        };
        painter.text(
            Pos2::new(rect.left() + 22.0, srv_y),
            egui::Align2::LEFT_CENTER,
            server,
            theme::font_num(),
            Color32::from_rgb(0xB6, 0xBD, 0xD8),
        );
        // ③ 身份标签
        let mut tag_x = rect.left();
        let tag_y = rect.bottom() - 30.0;
        let mut draw_tag = |text: String| {
            let galley = painter.layout_no_wrap(text, theme::font_caption(), Color32::from_rgb(0xC7, 0xCD, 0xE6));
            let rect_tag = Rect::from_min_size(Pos2::new(tag_x, tag_y), Vec2::new(galley.size().x + 16.0, 24.0));
            painter.rect_filled(rect_tag, egui::CornerRadius::same(8), Color32::from_rgba_unmultiplied(255, 255, 255, 26));
            painter.galley(
                Pos2::new(rect_tag.left() + 8.0, rect_tag.center().y - galley.size().y / 2.0),
                galley,
                Color32::WHITE,
            );
            tag_x = rect_tag.right() + 8.0;
        };
        if !status.client_name.is_empty() {
            draw_tag(status.client_name.clone());
        }
        if !status.version.is_empty() {
            draw_tag(format!("v{}", status.version.trim_start_matches('v')));
        }
        if let Some(summary) = status.mapping_summary.as_ref() {
            draw_tag(format!("规则 {} 条", summary.rules.len()));
        }
    });
}

/// 延迟折线卡（r26、高 204、`glass_panel`）：上排标签「延迟 · 近 60 秒」+ 大号数字，
/// 下方通栏趋势线。
fn latency_card(ui: &mut Ui, status: &ClientStatus, history: &StatusHistory) {
    let p = palette(ui.style());
    let frame = egui::Frame::new()
        .fill(p.glass_panel)
        .stroke(egui::Stroke::new(1.0_f32, p.glass_stroke))
        .corner_radius(egui::CornerRadius::same(26))
        .inner_margin(egui::Margin::symmetric(20, 18))
        .shadow(theme::shadow_2(&p));
    frame.show(ui, |ui| {
        let width = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 168.0), Sense::hover());
        let painter = ui.painter();
        icons::paint(
            painter,
            Rect::from_min_size(Pos2::new(rect.left(), rect.top() + 1.0), Vec2::splat(13.0)),
            Icon::Gauge,
            p.text_2,
            1.5,
        );
        painter.text(
            Pos2::new(rect.left() + 19.0, rect.top() + 7.0),
            egui::Align2::LEFT_CENTER,
            "延迟 · 近 60 秒",
            theme::font_caption(),
            p.text_2,
        );
        let (text, color) = match status.rtt_ms {
            Some(ms) => (format!("{ms:.0}"), p.text_1),
            None => ("—".to_owned(), p.disabled),
        };
        let number = painter.layout_no_wrap(text, icons::heading_font(40.0), color);
        let num_pos = Pos2::new(rect.left(), rect.top() + 26.0);
        let num_bottom = num_pos.y + number.size().y;
        let num_w = number.size().x;
        painter.galley(num_pos, number, color);
        if status.rtt_ms.is_some() {
            painter.text(
                Pos2::new(rect.left() + num_w + 6.0, num_bottom - 6.0),
                egui::Align2::LEFT_BOTTOM,
                "ms",
                theme::font_caption(),
                p.text_2,
            );
        }
        let spark_rect = Rect::from_min_max(
            Pos2::new(rect.left(), rect.bottom() - 46.0),
            Pos2::new(rect.right(), rect.bottom()),
        );
        widgets::paint_sparkline(painter, spark_rect, history.rtt(), Color32::from_rgb(0xA7, 0x8B, 0xFA));
    });
}

/// 统计卡行：活跃隧道 / 等待拨号 / 在线时长（gap 12 等分；窄内容区退化 2 列）。
fn stat_row(ui: &mut Ui, status: &ClientStatus) {
    let gap = 12.0;
    let avail = ui.available_width();
    let uptime = status
        .connected_at
        .and_then(|at| at.elapsed().ok())
        .map_or_else(|| "—".to_owned(), format_uptime);
    let active = status.active_tunnels.to_string();
    let pending = status.pending_tunnels.to_string();
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        if avail >= 390.0 {
            let width = ((avail - gap * 2.0) / 3.0).max(0.0);
            ui.columns(3, |columns| {
                stat_tile(&mut columns[0], width, Icon::Route, "活跃隧道", &active, "条");
                stat_tile(&mut columns[1], width, Icon::Pulse, "等待拨号", &pending, "条");
                stat_tile(&mut columns[2], width, Icon::Clock, "在线时长", &uptime, "");
            });
        } else {
            let width = ((avail - gap) / 2.0).max(0.0);
            ui.columns(2, |columns| {
                stat_tile(&mut columns[0], width, Icon::Route, "活跃隧道", &active, "条");
                stat_tile(&mut columns[1], width, Icon::Pulse, "等待拨号", &pending, "条");
            });
            ui.add_space(gap);
            ui.columns(2, |columns| {
                stat_tile(&mut columns[0], width, Icon::Clock, "在线时长", &uptime, "");
            });
        }
    });
}

/// 在线时长：`42s` / `5m 12s` / `1h 2m` / `2d 3h`。
fn format_uptime(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 60 {
        return format!("{secs}s");
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins}m {}s", secs % 60);
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{hours}h {}m", mins % 60);
    }
    format!("{}d {}h", hours / 24, hours % 24)
}

/// 最近隧道玻璃卡（r26）：卡内顶行「最近隧道」14 Semibold + 右侧「N 条」chip，
/// 下方行高 43 + 内缩分隔线；空状态在卡内显示。
fn tunnels_card(ui: &mut Ui, status: &ClientStatus) {
    let p = palette(ui.style());
    let frame = egui::Frame::new()
        .fill(p.glass_panel)
        .stroke(egui::Stroke::new(1.0_f32, p.glass_stroke))
        .corner_radius(egui::CornerRadius::same(26))
        .inner_margin(egui::Margin::symmetric(22, 14))
        .shadow(theme::shadow_2(&p));
    frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        let width = ui.available_width();
        let (head_rect, _) = ui.allocate_exact_size(Vec2::new(width, 30.0), Sense::hover());
        ui.painter().text(
            Pos2::new(head_rect.left(), head_rect.center().y),
            egui::Align2::LEFT_CENTER,
            "最近隧道",
            icons::heading_font(14.0),
            p.text_1,
        );
        let count_text = format!("{} 条", status.recent_tunnels.len());
        let chip_galley = ui
            .painter()
            .layout_no_wrap(count_text, theme::font_caption(), p.text_2);
        let chip_rect = Rect::from_min_size(
            Pos2::new(head_rect.right() - chip_galley.size().x - 16.0, head_rect.center().y - 10.0),
            Vec2::new(chip_galley.size().x + 16.0, 20.0),
        );
        ui.painter()
            .rect_filled(chip_rect, egui::CornerRadius::same(7), p.glass_chip);
        ui.painter().galley(
            Pos2::new(chip_rect.left() + 8.0, chip_rect.center().y - chip_galley.size().y / 2.0),
            chip_galley,
            p.text_2,
        );
        ui.add_space(4.0);
        if status.recent_tunnels.is_empty() {
            widgets::empty_state(
                ui,
                Icon::Route,
                "暂无隧道活动",
                "客户端发起或接受隧道后会显示在这里",
            );
            return;
        }
        let max_height = 43.0 * RECENT_TUNNEL_ROWS as f32;
        widgets::scroll_area_with(
            ui,
            "status_recent_tunnels",
            widgets::ScrollAreaOpts {
                fit: widgets::ScrollFit::Inset,
                max_height: Some(max_height),
                shrink_to_content: true,
                ..widgets::ScrollAreaOpts::default()
            },
            |ui| {
                let total = status.recent_tunnels.len();
                for (index, (id, addr, at)) in status.recent_tunnels.iter().enumerate() {
                    tunnel_row(ui, *id, addr, relative_time(*at));
                    if index + 1 < total {
                        widgets::divider_inset(ui, 0.0);
                    }
                }
            },
        );
    });
}

/// 一条隧道记录：`#id`（Num 12 `text_3`）+ 目标地址（Num 13 `text_1`）+ 右侧相对时间
/// （12 `text_2`）；行高 43、hover 叠加。
fn tunnel_row(ui: &mut Ui, id: u64, addr: &str, when: String) {
    let p = palette(ui.style());
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 43.0), Sense::hover());
    if resp.hovered() {
        ui.painter().rect_filled(
            rect.shrink2(Vec2::new(8.0, 3.0)),
            egui::CornerRadius::same(8),
            p.hover,
        );
    }
    let id_text = format!("#{id}");
    let id_font = theme::font_num_s();
    let id_w = ui
        .painter()
        .layout_no_wrap(id_text.clone(), id_font.clone(), Color32::WHITE)
        .size()
        .x;
    ui.painter().text(
        Pos2::new(rect.left(), rect.center().y),
        egui::Align2::LEFT_CENTER,
        id_text,
        id_font,
        p.text_3,
    );
    ui.painter().text(
        Pos2::new(rect.left() + id_w + 12.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        addr,
        theme::font_num(),
        p.text_1,
    );
    ui.painter().text(
        Pos2::new(rect.right(), rect.center().y),
        egui::Align2::RIGHT_CENTER,
        when,
        theme::font_caption(),
        p.text_2,
    );
}

/// 相对时间（`3s 前` / `2m 前` / `1h 前` / `2d 前`）；系统时钟回拨时退化为「—」。
fn relative_time(at: SystemTime) -> String {
    let Ok(elapsed) = at.elapsed() else {
        return "—".to_owned();
    };
    let secs = elapsed.as_secs();
    // 逐档早退（而不是 if/else-if 链）：比较链上同一个值会命中 `comparison_chain`。
    if secs < 60 {
        return format!("{secs}s 前");
    }
    if secs < 3600 {
        return format!("{}m 前", secs / 60);
    }
    if secs < 86_400 {
        return format!("{}h 前", secs / 3600);
    }
    format!("{}d 前", secs / 86_400)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use rust_tunnel_client::ClientStatus;

    use super::{StatusHistory, HISTORY_CAPACITY, SAMPLE_PERIOD};

    fn connected(rtt_ms: f64, tunnels: usize) -> ClientStatus {
        let mut status = ClientStatus::new(
            "srv:3000".to_owned(),
            "home-nas".to_owned(),
            "0.18.6".to_owned(),
        );
        status.connected = true;
        status.rtt_ms = Some(rtt_ms);
        status.active_tunnels = tunnels;
        status
    }

    /// 逐点比较（不直接对 f32 用 `==`）。
    fn approx(values: &[Option<f32>], expected: &[Option<f32>]) -> bool {
        values.len() == expected.len()
            && values
                .iter()
                .zip(expected)
                .all(|(got, want)| match (got, want) {
                    (Some(got), Some(want)) => (*got - *want).abs() < f32::EPSILON,
                    (None, None) => true,
                    _ => false,
                })
    }

    #[test]
    fn samples_about_once_per_second() {
        let mut history = StatusHistory::default();
        let t0 = Instant::now();
        history.sample(&connected(12.0, 2), t0 + Duration::from_millis(400));
        assert!(history.rtt().is_empty(), "不足一个采样周期不应写入");

        history.sample(&connected(12.0, 2), t0 + SAMPLE_PERIOD);
        assert!(approx(history.rtt(), &[Some(12.0)]));
        assert!(approx(history.tunnels(), &[Some(2.0)]));
    }

    #[test]
    fn missed_seconds_become_none_breakpoints() {
        let mut history = StatusHistory::default();
        let t0 = Instant::now();
        history.sample(&connected(20.0, 1), t0 + SAMPLE_PERIOD);
        // 中间隔了整整一秒没有采样：趋势线应有一个断点，而不是把两点直接连起来。
        history.sample(&connected(21.0, 3), t0 + SAMPLE_PERIOD * 3);
        assert!(approx(history.rtt(), &[Some(20.0), None, Some(21.0)]));
        assert!(approx(history.tunnels(), &[Some(1.0), None, Some(3.0)]));
    }

    #[test]
    fn history_is_capped_and_stays_contiguous() {
        let mut history = StatusHistory::default();
        let t0 = Instant::now();
        for i in 1..=(HISTORY_CAPACITY + 5) {
            history.sample(&connected(10.0, 1), t0 + SAMPLE_PERIOD * i as u32);
        }
        // 环形缓冲回绕后仍必须交出完整切片（`rtt()` 只取第一段）。
        assert_eq!(history.rtt().len(), HISTORY_CAPACITY);
        assert_eq!(history.tunnels().len(), HISTORY_CAPACITY);
        assert!(history.rtt().iter().all(Option::is_some));
    }

    #[test]
    fn long_pause_clears_instead_of_backfilling() {
        let mut history = StatusHistory::default();
        let t0 = Instant::now();
        history.sample(&connected(10.0, 1), t0 + SAMPLE_PERIOD);
        let far = t0 + SAMPLE_PERIOD * (HISTORY_CAPACITY as u32 + 2);
        history.sample(&connected(11.0, 2), far);
        assert!(
            approx(history.rtt(), &[Some(11.0)]),
            "挂起超过容量后只保留当前值"
        );
    }

    #[test]
    fn disconnected_samples_are_breakpoints() {
        let mut history = StatusHistory::default();
        let t0 = Instant::now();
        let mut offline = connected(5.0, 4);
        offline.connected = false;
        history.sample(&offline, t0 + SAMPLE_PERIOD);
        assert!(approx(history.rtt(), &[None]));
        assert!(approx(history.tunnels(), &[None]));
    }
}
