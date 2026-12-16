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

use egui::{Align, Color32, FontFamily, FontId, Layout, Pos2, Rect, RichText, Sense, Ui, Vec2};
use rust_tunnel_client::ClientStatus;

use crate::service_watch::{passive_notice, IdentityOwner};
use crate::tray::TrayState;

use super::icons::{self, Icon};
use super::theme::{hero_frame, palette, Palette};
use super::widgets::{self, badge, info_bar, page_header, stat_tile, Tone};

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

/// 状态页入口。
pub fn show(ui: &mut Ui, status: &ClientStatus, owner: IdentityOwner, history: &StatusHistory) {
    let state = TrayState::from_status_with_service(status, owner);
    egui::ScrollArea::vertical()
        .id_salt("status_page")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // 页头不再放状态徽标：主卡里已有醒目的状态圆点 + 状态大字，同一屏只说一次。
            page_header(ui, "状态", "连接与隧道概览", |_ui| {});
            if owner.is_service() {
                info_bar(
                    ui,
                    Tone::Warn,
                    Some("Windows 服务正在承载客户端身份"),
                    passive_notice(),
                );
            }
            if let Some(error) = status.last_error.as_deref() {
                info_bar(ui, Tone::Err, Some("最近错误"), error);
            }
            hero_card(ui, status, state, history);
            ui.add_space(8.0);
            stat_row(ui, status, history);
            ui.add_space(8.0);
            tunnels_card(ui, status);
        });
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

/// 托盘态 → 状态圆点颜色。
fn state_color(p: &Palette, state: TrayState) -> Color32 {
    match state {
        TrayState::Connected => p.ok,
        TrayState::Reconnecting | TrayState::ServiceOwned => p.warn,
        TrayState::Offline => p.text_disabled,
    }
}

/// 主卡片：左侧大号连接状态 + 服务器 / 本机身份胶囊，右侧大号延迟 + 近 60 秒 RTT 趋势线。
///
/// 延迟只在主卡出现一次（下方统计块不再重复「延迟」）。右侧读数用 `Painter` 直接落字：
/// 数字在前、单位贴在数字右下角，嵌套右对齐布局里单位会被排到数字左边的问题不再出现。
fn hero_card(ui: &mut Ui, status: &ClientStatus, state: TrayState, history: &StatusHistory) {
    let p = palette(ui.style());
    hero_frame(ui.style()).show(ui, |ui| {
        let avail = ui.available_width();
        let spacing = 16.0;
        // 窄窗口（最小 480 宽）放不下左右并排：上下堆叠，避免左侧文字被右侧读数列挤没。
        if avail < 360.0 {
            hero_identity(ui, status, state, &p, avail);
            ui.add_space(10.0);
            let (rect, _) = ui.allocate_exact_size(Vec2::new(avail, 96.0), Sense::hover());
            paint_latency(ui.painter(), rect, status, history, &p);
            return;
        }
        let right_w = (avail * 0.38).clamp(150.0, 220.0);
        let left_w = (avail - right_w - spacing).max(120.0);
        let height = 104.0;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = spacing;
            hero_identity(ui, status, state, &p, left_w);
            let (rect, _) = ui.allocate_exact_size(Vec2::new(right_w, height), Sense::hover());
            paint_latency(ui.painter(), rect, status, history, &p);
        });
    });
}

/// 主卡左侧的身份区：状态大字 + 服务器地址 + 身份胶囊（固定宽 `width`、高 104）。
fn hero_identity(ui: &mut Ui, status: &ClientStatus, state: TrayState, p: &Palette, width: f32) {
    ui.allocate_ui_with_layout(
        Vec2::new(width, 104.0),
        Layout::top_down(Align::Min),
        |ui| {
            ui.set_width(width);
            hero_status(ui, state, p);
            ui.add_space(8.0);
            hero_server(ui, status, p);
            ui.add_space(6.0);
            hero_meta_pills(ui, status, p);
        },
    );
}

/// 主卡片左侧第一行：带柔光环的状态圆点 + 22px 状态文字。
fn hero_status(ui: &mut Ui, state: TrayState, p: &Palette) {
    let color = state_color(p, state);
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
        ui.painter().circle_filled(
            rect.center(),
            8.0,
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 52),
        );
        ui.painter().circle_filled(rect.center(), 5.0, color);
        ui.label(
            RichText::new(state_label(state))
                .font(icons::heading_font(22.0))
                .color(p.text),
        );
    });
}

/// 主卡片左侧第二行：服务器地址（等宽弱色）。
fn hero_server(ui: &mut Ui, status: &ClientStatus, p: &Palette) {
    ui.horizontal(|ui| {
        icons::icon(ui, Icon::Server, 13.0, p.text_weak);
        let server = if status.server.is_empty() {
            "未配置服务器"
        } else {
            status.server.as_str()
        };
        ui.label(
            RichText::new(server)
                .monospace()
                .size(13.0)
                .color(p.text_weak),
        );
    });
}

/// 主卡片左侧第三行：客户端名 / 版本 / 映射规则条数，各自一枚中性胶囊（拿不到的部分省略）。
fn hero_meta_pills(ui: &mut Ui, status: &ClientStatus, p: &Palette) {
    // 胶囊底色用 `surface_alt`：深色下是一枚清晰的灰片，浅色下也不会淡到看不见边。
    let fg = p.text_weak;
    let bg = p.surface_alt;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
        if !status.client_name.is_empty() {
            widgets::pill(ui, &status.client_name, fg, bg);
        }
        if !status.version.is_empty() {
            let version = status.version.trim_start_matches('v');
            widgets::pill(ui, &format!("v{version}"), fg, bg);
        }
        if let Some(summary) = status.mapping_summary.as_ref() {
            widgets::pill(ui, &format!("映射规则 {} 条", summary.rules.len()), fg, bg);
        }
    });
}

/// 主卡片右侧：小标签 + 34px 延迟数字（单位贴右下）+ 近 60 秒 RTT 趋势线；未知时显示「—」。
fn paint_latency(
    painter: &egui::Painter,
    rect: Rect,
    status: &ClientStatus,
    history: &StatusHistory,
    p: &Palette,
) {
    icons::paint(
        painter,
        Rect::from_min_size(Pos2::new(rect.left(), rect.top() + 1.5), Vec2::splat(13.0)),
        Icon::Gauge,
        p.text_weak,
        1.4,
    );
    let label = painter.layout_no_wrap(
        "延迟 · 近 60 秒".to_owned(),
        FontId::new(11.5, FontFamily::Proportional),
        p.text_weak,
    );
    painter.galley(
        Pos2::new(rect.left() + 18.0, rect.top()),
        label,
        p.text_weak,
    );

    let (text, color) = match status.rtt_ms {
        Some(ms) => (format!("{ms:.0}"), p.text),
        None => ("—".to_owned(), p.text_disabled),
    };
    let number = painter.layout_no_wrap(text, icons::heading_font(34.0), color);
    let number_pos = Pos2::new(rect.left(), rect.top() + 15.0);
    let number_bottom = number_pos.y + number.size().y;
    let number_width = number.size().x;
    painter.galley(number_pos, number, color);
    if status.rtt_ms.is_some() {
        let unit = painter.layout_no_wrap(
            "ms".to_owned(),
            FontId::new(13.0, FontFamily::Proportional),
            p.text_weak,
        );
        let unit_pos = Pos2::new(
            number_pos.x + number_width + 5.0,
            number_bottom - unit.size().y - 5.0,
        );
        painter.galley(unit_pos, unit, p.text_weak);
    }

    let spark_top = (rect.bottom() - 38.0).max(rect.top() + 58.0);
    let spark_rect = Rect::from_min_max(
        Pos2::new(rect.left(), spark_top),
        Pos2::new(rect.right(), rect.bottom()),
    );
    widgets::paint_sparkline(painter, spark_rect, history.rtt(), p.accent);
}

/// 统计块行：活跃隧道（带 60 秒趋势线）、等待拨号、在线时长。
///
/// 宽度足够（≥ 420）时三块并排；窄窗口退化为 2 列两行（第三块单独一行左对齐），
/// 避免三列在 480 宽的最小窗口里被压成一条细缝。
fn stat_row(ui: &mut Ui, status: &ClientStatus, history: &StatusHistory) {
    let gap = ui.spacing().item_spacing.x;
    let avail = ui.available_width();
    let uptime = status
        .connected_at
        .and_then(|at| at.elapsed().ok())
        .map_or_else(|| "—".to_owned(), format_uptime);
    let active = status.active_tunnels.to_string();
    let pending = status.pending_tunnels.to_string();
    if avail >= 420.0 {
        let width = ((avail - gap * 2.0) / 3.0).max(0.0);
        ui.columns(3, |columns| {
            stat_tile(
                &mut columns[0],
                width,
                Icon::Route,
                "活跃隧道",
                &active,
                "条",
                Some(history.tunnels()),
            );
            stat_tile(
                &mut columns[1],
                width,
                Icon::Refresh,
                "等待拨号",
                &pending,
                "条",
                None,
            );
            stat_tile(
                &mut columns[2],
                width,
                Icon::Clock,
                "在线时长",
                &uptime,
                "",
                None,
            );
        });
    } else {
        let width = ((avail - gap) / 2.0).max(0.0);
        ui.columns(2, |columns| {
            stat_tile(
                &mut columns[0],
                width,
                Icon::Route,
                "活跃隧道",
                &active,
                "条",
                Some(history.tunnels()),
            );
            stat_tile(
                &mut columns[1],
                width,
                Icon::Refresh,
                "等待拨号",
                &pending,
                "条",
                None,
            );
        });
        ui.add_space(gap);
        ui.columns(2, |columns| {
            stat_tile(
                &mut columns[0],
                width,
                Icon::Clock,
                "在线时长",
                &uptime,
                "",
                None,
            );
        });
    }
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

/// 最近隧道卡片：标题 + 条数，逐行展示 id / 目标地址 / 相对时间。
fn tunnels_card(ui: &mut Ui, status: &ClientStatus) {
    widgets::card(ui, |ui| {
        ui.horizontal(|ui| {
            widgets::inline_title(ui, Icon::Route, "最近隧道");
            widgets::right_row(ui, |ui| {
                let count = format!("{} 条", status.recent_tunnels.len());
                badge(ui, &count, Tone::Neutral, None);
            });
        });
        ui.add_space(8.0);
        if status.recent_tunnels.is_empty() {
            widgets::empty_state(
                ui,
                Icon::Route,
                "暂无隧道活动",
                "客户端发起或接受隧道后会显示在这里",
            );
            return;
        }
        // 只给视口 8 行高；更多的历史记录在卡片内滚动。行高 = 行内容 + 分隔线 + 上下间距。
        let row_h = 18.0 + 1.0 + ui.spacing().item_spacing.y * 2.0;
        let max_height = row_h * RECENT_TUNNEL_ROWS as f32;
        egui::ScrollArea::vertical()
            .id_salt("status_recent_tunnels")
            .max_height(max_height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                let total = status.recent_tunnels.len();
                for (index, (id, addr, at)) in status.recent_tunnels.iter().enumerate() {
                    tunnel_row(ui, *id, addr, relative_time(*at));
                    if index + 1 < total {
                        widgets::divider(ui);
                    }
                }
            });
    });
}

/// 一条隧道记录：`#id`（弱色）+ 目标地址（等宽）+ 右对齐的相对时间。
fn tunnel_row(ui: &mut Ui, id: u64, addr: &str, when: String) {
    let p = palette(ui.style());
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!("#{id}"))
                .monospace()
                .size(11.5)
                .color(p.text_weak),
        );
        ui.label(RichText::new(addr).monospace().size(12.5).color(p.text));
        widgets::right_row_sized(ui, 18.0, |ui| {
            ui.label(RichText::new(when).size(11.5).color(p.text_weak));
        });
    });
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
