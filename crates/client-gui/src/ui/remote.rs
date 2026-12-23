//! 「远程」页（v2 · 02 §3）：**无顶部 Tab，同屏单列三段**——进行中的会话 → 本机被控 →
//! 在线设备（区块顺序 = [`REMOTE_SECTION_ORDER`]，单测锁）。
//!
//! 为什么取消 Tab：v2 蓝图已是单列；「本机被控」是**状态**不是工作区，藏在第二个 Tab 里
//! 等于被控时还要切页才看得到开关；最小窗 720 时 A=420，两段纵向滚动的代价远小于来回切
//! Tab + 每 Tab 各自空状态。
//!
//! 画面 / 输入捕获 / 剪贴板 / 文件面板 / 统计角标都在独立会话窗口（3C）；本页只留：
//! 会话 chips、本机被控的 4 行操作态开关 + 已信任对端、在线设备列表（设备行 72）。
//! 被控横幅（[`controlled_banner`]）由 `GuiApp` 在纸面最上方跨 5 页调用，本页不再重复画。

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use egui::{Align, Color32, CornerRadius, Layout, Pos2, Rect, RichText, Sense, Stroke, Ui, Vec2};
use rust_tunnel_common::protocol::{RemoteMode, RemotePeerInfo};
use rust_tunnel_remote::{
    ApprovalPolicy, RemoteManager, RemoteUiState, SessionRole, SessionState, APPROVAL_TIMEOUT,
};

use crate::app::AppState;
use crate::remote::sessions::SessionViews;
use crate::remote::{self, PermissionKind, RemoteView};
use crate::ui::icons::{self, Icon};
use crate::ui::session_window::{format_kbps, latency_color, transport_label};
use crate::ui::theme::{self, palette};
use crate::ui::widgets::{self, ButtonKind, DeviceCardAction, Tone};

/// 会话状态中文标签。
pub fn state_label(state: SessionState) -> &'static str {
    match state {
        SessionState::Negotiating => "协商中",
        SessionState::Connecting => "建立连接中",
        SessionState::Active => "已连接",
        SessionState::Ended => "已结束",
    }
}

/// 平台标识的展示名（`windows` → `Windows`；未知值原样返回）。
fn platform_label(platform: &str) -> &str {
    match platform {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        "" => "—",
        other => other,
    }
}

/// `RemoteMode` 的徽标色调：完全控制风险最高，用警示色。
fn mode_tone(mode: RemoteMode) -> Tone {
    match mode {
        RemoteMode::Control => Tone::Warn,
        RemoteMode::ViewOnly | RemoteMode::FileTransfer => Tone::Accent,
    }
}

/// 带透明度的同色（被控横幅 `warn`@35% 描边用）。
fn with_alpha(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

/// 取共享视图的锁（中毒时取回内部值，一个视图锁中毒不该拖垮整个 UI）。
fn lock(view: &Arc<Mutex<RemoteView>>) -> MutexGuard<'_, RemoteView> {
    view.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 首屏滚动锚点（`RUST_TUNNEL_GUI_REMOTE_TAB` 的语义：不再是 Tab 选择，而是定位参数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteAnchor {
    /// 滚到「本机被控」区块标题（`remote` / `local`）。
    LocalControl,
    /// 滚到「在线设备」区块标题（`other`）。
    Devices,
}

/// 环境变量文本 → 滚动锚点（纯函数，便于单测）。
///
/// `other` → 在线设备；`remote`（旧值）/`local` → 本机被控；其余/缺省 → `None`（滚顶）。
#[must_use]
pub fn parse_remote_anchor(value: Option<&str>) -> Option<RemoteAnchor> {
    match value.map(str::trim) {
        Some("other") => Some(RemoteAnchor::Devices),
        Some("remote" | "local") => Some(RemoteAnchor::LocalControl),
        _ => None,
    }
}

/// 「远程」页的跨帧 UI 状态（搜索词 + 一次性滚动锚点）。
///
/// `anchor` 消费一次即清空；`search` 跨帧存活（切页回来不丢过滤词）。
#[derive(Default)]
pub struct RemotePage {
    /// 在线设备列表的搜索词（按 display_name / client_name / 平台，大小写不敏感）。
    pub search: String,
    /// 首屏滚动锚点（截图/QA 用 `RUST_TUNNEL_GUI_REMOTE_TAB` 初始化）。
    pub anchor: Option<RemoteAnchor>,
}

/// 在线客户端列表的收藏 / 最近连接信息（只读借用自 `GuiPrefs`）。
///
/// 排序规则：收藏优先 → 最近连接顺序 → 其余（保持服务端列表原顺序，稳定排序）。
#[derive(Clone, Copy, Default)]
pub struct PeerHighlights<'a> {
    /// 收藏的对端 `client_name`。
    pub favorites: &'a [String],
    /// 最近连接的对端 `client_name`（最近在前）。
    pub recent: &'a [String],
}

/// 「远程」页的用户操作结果，由 `GuiApp` 同步到引擎与偏好文件。
#[derive(Default)]
pub struct RemoteTabActions {
    /// 用户切换了「允许被远程控制」开关（`Some` 表示有变化）。
    pub allow_remote: Option<bool>,
    /// 用户切换了接入确认策略（`Some` 表示有变化）。
    pub approval_policy: Option<ApprovalPolicy>,
    /// 用户切换了「会话结束后自动锁定本机屏幕」（`Some` 表示有变化）。
    pub auto_lock_on_disconnect: Option<bool>,
    /// 用户点了某个在线客户端的收藏星标（`Some(client_name)`）。
    pub toggle_favorite: Option<String>,
    /// 用户对某个在线客户端发起了连接（任意模式）；`client_name` 用于记录最近连接。
    pub connected_peer: Option<String>,
    /// macOS 授权后点「立即重启」：`GuiApp` 重新拉起自身并退出当前进程。
    pub restart_app: bool,
}

/// 单列三段的固定顺序（02 §3.2 / §8.1：会话 → 本机被控 → 在线设备）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoteSection {
    /// 进行中的会话。
    Sessions,
    /// 本机被控。
    LocalControl,
    /// 在线设备。
    Devices,
}

/// 区块顺序常量（单测锁：不设顶部 Tab，三段固定顺序）。
const REMOTE_SECTION_ORDER: [RemoteSection; 3] = [
    RemoteSection::Sessions,
    RemoteSection::LocalControl,
    RemoteSection::Devices,
];

/// 页头右侧的控制通道状态徽标（02 §3.2：ok「控制通道已连接」/ warn「控制通道未连接」）。
fn header_badge(ui: &mut Ui, state: &RemoteUiState) {
    if state.connected {
        widgets::badge(ui, "控制通道已连接", Tone::Ok, Some(Icon::Check));
    } else {
        widgets::badge(ui, "控制通道未连接", Tone::Warn, Some(Icon::Pulse));
    }
}

/// 区块标题行（18 Semibold）：可选紧跟的计数 Pill（tooltip）与右侧动作；下 12。
///
/// 返回标题行矩形（滚动锚点用）。
fn section_header(
    ui: &mut Ui,
    title: &str,
    pill: Option<(&str, Option<&str>)>,
    right: impl FnOnce(&mut Ui),
) -> Rect {
    let p = palette(ui.style());
    let width = ui.available_width();
    let resp = ui.allocate_ui_with_layout(
        Vec2::new(width, 26.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.label(
                RichText::new(title)
                    .font(theme::font_h2())
                    .color(p.text_1),
            );
            if let Some((text, tip)) = pill {
                ui.add_space(2.0);
                let (fg, bg) = widgets::tone_colors(&p, Tone::Neutral);
                let pill_resp = widgets::pill(ui, text, fg, bg);
                if let Some(tip) = tip {
                    widgets::tooltip(ui, &pill_resp, tip);
                }
            }
            widgets::right_row_sized(ui, 28.0, right);
        },
    );
    ui.add_space(12.0);
    resp.response.rect
}

/// 渲染「远程」页（单列三段）。返回本帧的用户操作，由调用方（`GuiApp`）同步到引擎、
/// 托盘与偏好文件。
pub fn show(
    ui: &mut Ui,
    sessions: &Arc<SessionViews>,
    manager: Option<&Arc<RemoteManager>>,
    page: &mut RemotePage,
    highlights: PeerHighlights<'_>,
    app_state: &Arc<AppState>,
) -> RemoteTabActions {
    let Some(manager) = manager else {
        widgets::page_header(
            ui,
            "远程",
            "本机被控、接入策略与在线设备",
            |ui| {
                widgets::badge(ui, "控制通道未连接", Tone::Warn, Some(Icon::Pulse));
            },
        );
        widgets::empty_state(
            ui,
            Icon::Monitor,
            "远程控制引擎尚未就绪",
            "等待客户端配置 / 连接…",
        );
        return RemoteTabActions::default();
    };
    let state = manager.snapshot();
    let mut actions = RemoteTabActions::default();

    widgets::page_header(
        ui,
        "远程",
        "本机被控、接入策略与在线设备",
        |ui| {
            header_badge(ui, &state);
        },
    );

    // 条件：控制通道离线（列表陈旧，必须明说）。
    if !state.connected {
        widgets::info_bar(
            ui,
            Tone::Warn,
            None,
            "控制通道未连接，设备列表可能已过期",
        );
        ui.add_space(8.0);
    }
    // 保留「最近错误」反馈（连接被拒 / 对端离线 / 审批超时）：v2 §3.2 蓝图未列这一行，
    // 但去掉会让「点了进入桌面没反应」无任何可见解释；条件出现、不占默认画面。
    if let Some(err) = state.last_error.as_deref() {
        widgets::info_bar(ui, Tone::Err, Some("最近错误"), err);
        ui.add_space(8.0);
    }

    // 页级滚动：条子借位到纸面右 padding（内容宽 = A 不变）。
    widgets::scroll_area(ui, "remote_page", |ui| {
        // 重连退避提示（与独立会话窗口的重连条同源；窗口隐藏时这里是唯一可见入口）。
        show_reconnect(ui, sessions, manager);

        let mut local_rect = None;
        let mut devices_rect = None;
        // 单列三段：直接按 `REMOTE_SECTION_ORDER` 遍历（顺序 = 会话 → 本机被控 → 在线设备，
        // 单测锁）；每段之间 28px 间距（02 §2.1 区块间距）。
        for section in REMOTE_SECTION_ORDER {
            match section {
                RemoteSection::Sessions => {
                    if !state.sessions.is_empty() {
                        sessions_section(ui, sessions, manager, &state);
                        ui.add_space(28.0);
                    }
                }
                RemoteSection::LocalControl => {
                    local_rect = Some(local_control_section(
                        ui,
                        &state,
                        &mut actions,
                        manager,
                        app_state,
                    ));
                    ui.add_space(28.0);
                }
                RemoteSection::Devices => {
                    devices_rect = Some(devices_section(
                        ui,
                        &state,
                        manager,
                        sessions,
                        page,
                        highlights,
                        &mut actions,
                    ));
                }
            }
        }

        // 首屏滚动锚点：消费一次（`RUST_TUNNEL_GUI_REMOTE_TAB`）。
        if let Some(anchor) = page.anchor.take() {
            let target = match anchor {
                RemoteAnchor::LocalControl => local_rect,
                RemoteAnchor::Devices => devices_rect,
            };
            if let Some(rect) = target {
                ui.scroll_to_rect(rect, Some(Align::TOP));
            }
        }
    });

    actions
}

/// 区块 1：进行中的会话（`state.sessions` 非空时）：18 标题 + Pill「N 条」+
/// （控制器会话 ≥ 2 时）全部显示 / 全部隐藏；chips 流式换行（gap 8，行高 36）。
fn sessions_section(
    ui: &mut Ui,
    sessions: &Arc<SessionViews>,
    manager: &Arc<RemoteManager>,
    state: &RemoteUiState,
) {
    let count_text = format!("{} 条", state.sessions.len());
    let controller_count = state
        .sessions
        .iter()
        .filter(|summary| summary.role == SessionRole::Controller)
        .count();
    section_header(
        ui,
        "进行中的会话",
        Some((count_text.as_str(), Some("Ctrl+Tab 切换会话 · Ctrl+1…9 直达"))),
        |ui| {
            if controller_count >= 2 {
                if widgets::button_sized(ui, "全部显示", None, ButtonKind::Secondary, 28.0, 12.5)
                    .on_hover_text("显示并前置全部远程会话窗口")
                    .clicked()
                {
                    sessions.set_controller_windows_open(ui.ctx(), state, true);
                }
                if widgets::button_sized(ui, "全部隐藏", None, ButtonKind::Secondary, 28.0, 12.5)
                    .on_hover_text("隐藏全部远程会话窗口（会话继续运行，可随时单独显示）")
                    .clicked()
                {
                    sessions.set_controller_windows_open(ui.ctx(), state, false);
                }
            }
        },
    );
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
        for summary in &state.sessions {
            widgets::session_chip(ui, sessions, manager, summary);
        }
    });
}

/// 区块 2：本机被控（常驻）——服务接管 / macOS 权限 InfoBar（条件）+ 4 行组卡。
fn local_control_section(
    ui: &mut Ui,
    state: &RemoteUiState,
    actions: &mut RemoteTabActions,
    manager: &Arc<RemoteManager>,
    app_state: &Arc<AppState>,
) -> Rect {
    let title_rect = section_header(ui, "本机被控", None, |_ui| {});

    // 服务实例承载本机被控身份：本窗口的开关只影响本窗口（当前不生效），直接说明现状与去处。
    if app_state.service_owner().is_service() {
        widgets::info_bar(
            ui,
            Tone::Warn,
            None,
            "无人值守服务正在承载本机被控（按 host.toml 处理）；本窗口仅作控制端在线，\
             可在「在线设备」远程其他机器。",
        );
        ui.add_space(8.0);
    }
    if show_permissions(ui, actions) {
        ui.add_space(8.0);
    }

    // 组卡（padding 0）：4 行，行 56，行间 divider 满宽。
    theme::group_frame(ui.style()).show(ui, |ui| {
        // ① 允许被远程控制（被控总开关，整行可点）。
        let mut enabled = state.enabled;
        if widgets::switch_row(
            ui,
            "允许被远程控制",
            Some("开启后本机屏幕与输入可被持有效 token 的对端接管"),
            &mut enabled,
        ) {
            actions.allow_remote = Some(enabled);
        }
        widgets::divider(ui);

        // ② 接入前需要确认（segmented 2：需要确认 / 自动接受，右列 220）。
        let note = match state.approval_policy {
            ApprovalPolicy::Confirm => "每次接入都会弹窗，由你决定是否放行。",
            ApprovalPolicy::Auto => {
                "自动接受：任何在线客户端都能直接接管本机，不再向你询问（风险最高）。"
            }
        };
        widgets::settings_row(ui, "接入前需要确认", Some(note), |ui| {
            if let Some(policy) = widgets::segmented(
                ui,
                state.approval_policy,
                &[
                    (ApprovalPolicy::Confirm, "需要确认"),
                    (ApprovalPolicy::Auto, "自动接受"),
                ],
            ) {
                actions.approval_policy = Some(policy);
            }
        });
        widgets::divider(ui);

        // ③ 会话结束后自动锁屏（默认关闭；纯文件传输会话不触发）。
        let mut auto_lock = state.auto_lock_on_disconnect;
        if widgets::switch_row(
            ui,
            "会话结束后自动锁定本机屏幕",
            Some("被控会话结束（含网络断开）后锁定本机屏幕；仅文件传输会话不触发。"),
            &mut auto_lock,
        ) {
            actions.auto_lock_on_disconnect = Some(auto_lock);
        }
        widgets::divider(ui);

        // ④ 已信任对端（列表行 44；空 → 12 `text_3`「暂无已信任对端」）。
        trusted_peers_row(ui, state, manager);
    });
    title_rect
}

/// 已信任对端：逐条可移除、可一键全清；空时显示 12 `text_3`「暂无已信任对端」。
///
/// 信任名单由 GUI 持久化到 `gui.toml`（`GuiPrefs::remote_trusted_peers`，启动时种回引擎），
/// 因此这里说明的是「持久保存、可随时移除」，而不是旧版的「退出即清除」。
#[expect(
    clippy::too_many_lines,
    reason = "已信任对端：空态 / 头行 / 逐条 44 行 / 说明 caption 是同一块列表的四种状态"
)]
fn trusted_peers_row(ui: &mut Ui, state: &RemoteUiState, manager: &Arc<RemoteManager>) {
    let p = palette(ui.style());
    let width = ui.available_width().max(120.0);
    if state.trusted_peers.is_empty() {
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 56.0), Sense::hover());
        let x = rect.left() + 20.0;
        ui.painter().text(
            Pos2::new(x, rect.center().y - 8.0),
            egui::Align2::LEFT_CENTER,
            "已信任对端",
            theme::font_h3(),
            p.text_1,
        );
        ui.painter().text(
            Pos2::new(x, rect.center().y + 11.0),
            egui::Align2::LEFT_CENTER,
            "暂无已信任对端",
            theme::font_caption(),
            p.text_3,
        );
        return;
    }
    // 头行：标题 + 右「全部清除」。
    ui.allocate_ui_with_layout(
        Vec2::new(width, 56.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.add_space(20.0);
            ui.label(
                RichText::new("已信任对端")
                    .font(theme::font_h3())
                    .color(p.text_1),
            );
            widgets::right_row_sized(ui, 34.0, |ui| {
                ui.add_space(20.0);
                if widgets::button_sized(
                    ui,
                    "全部清除",
                    None,
                    ButtonKind::Secondary,
                    28.0,
                    12.5,
                )
                .clicked()
                {
                    manager.clear_trusted();
                }
            });
        },
    );
    for name in &state.trusted_peers {
        widgets::divider(ui);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 44.0), Sense::hover());
        icons::paint(
            ui.painter(),
            Rect::from_min_size(
                Pos2::new(rect.left() + 20.0, rect.center().y - 7.0),
                Vec2::splat(14.0),
            ),
            Icon::Check,
            p.ok,
            1.6,
        );
        ui.painter().text(
            Pos2::new(rect.left() + 42.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            name.as_str(),
            theme::font_label(),
            p.text_1,
        );
        // 右移除：24×24 视觉、命中 28×28；hover `err_soft`。
        let hit = Rect::from_center_size(
            Pos2::new(rect.right() - 20.0 - 12.0, rect.center().y),
            Vec2::splat(28.0),
        );
        let resp = ui.interact(hit, ui.id().with(("untrust", name.as_str())), Sense::click());
        if resp.hovered() {
            ui.painter().rect_filled(
                Rect::from_center_size(hit.center(), Vec2::splat(24.0)),
                CornerRadius::same(theme::R_XS),
                p.err_soft,
            );
        }
        icons::paint(
            ui.painter(),
            Rect::from_center_size(hit.center(), Vec2::splat(13.0)),
            Icon::Trash,
            if resp.hovered() { p.err } else { p.text_2 },
            1.6,
        );
        widgets::tooltip(ui, &resp, "移除");
        if resp.clicked() {
            manager.untrust(name);
        }
    }
    let p = palette(ui.style());
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(20, 8))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "已信任的对端会持久保存（退出应用后仍有效），接入时不再弹窗确认。\
                         请只信任你自己的设备，可随时逐条移除或全部清除。",
                    )
                    .font(theme::font_caption())
                    .color(p.text_2),
                )
                .wrap(),
            );
        });
}

/// 区块 3：在线设备——18 标题 +「N 台在线」→ 搜索框（宽 min(A, 360)）→ 设备行 72（卡间 8）。
#[expect(
    clippy::too_many_lines,
    reason = "在线设备区：标题 + 搜索 + 4 种空态 + 设备行循环与动作分发必须按阅读顺序写在一起"
)]
fn devices_section(
    ui: &mut Ui,
    state: &RemoteUiState,
    manager: &Arc<RemoteManager>,
    sessions: &Arc<SessionViews>,
    page: &mut RemotePage,
    highlights: PeerHighlights<'_>,
    actions: &mut RemoteTabActions,
) -> Rect {
    let count_text = format!("{} 台在线", state.peers.len());
    let title_rect = section_header(
        ui,
        "在线设备",
        Some((count_text.as_str(), None)),
        |_ui| {},
    );

    // 搜索框：34 高，宽 min(A, 360)，左对齐；占位符与「清除」保留。
    let search_w = ui.available_width().min(360.0);
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(search_w, 34.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                widgets::search_field(ui, &mut page.search, "搜索设备（名称 / 客户端名 / 平台）");
            },
        );
        if !page.search.is_empty()
            && widgets::button_sized(ui, "清除", None, ButtonKind::Ghost, 28.0, 12.5).clicked()
        {
            page.search.clear();
        }
    });
    ui.add_space(8.0);

    if !state.capability {
        widgets::empty_state(
            ui,
            Icon::Server,
            "服务端未启用远程控制",
            "启用后会在这里列出可连接的在线客户端。",
        );
        return title_rect;
    }
    if state.peers.is_empty() {
        widgets::empty_state(
            ui,
            Icon::Monitor,
            "暂无开启被控的在线客户端",
            "对端需要打开「允许被远程控制」并连接到同一服务端。",
        );
        return title_rect;
    }
    let visible = visible_peers(
        &state.peers,
        &page.search,
        highlights.favorites,
        highlights.recent,
    );
    if visible.is_empty() {
        widgets::empty_state(
            ui,
            Icon::Search,
            "没有匹配的设备",
            "换个关键词试试，或点「清除」查看全部在线客户端。",
        );
        return title_rect;
    }
    for (idx, peer) in visible.iter().enumerate() {
        if idx > 0 {
            ui.add_space(8.0);
        }
        let is_favorite = highlights
            .favorites
            .iter()
            .any(|name| name == &peer.client_name);
        // 同一对端有多条会话时只认最早一条（现状语义）。
        let existing = state.sessions.iter().find(|summary| {
            summary.role == SessionRole::Controller && summary.peer_client == peer.client_name
        });
        let mut picked = None;
        widgets::device_card(
            ui,
            peer.display_name.as_str(),
            &peer_meta(peer),
            existing,
            is_favorite,
            &mut picked,
        );
        match picked {
            Some(DeviceCardAction::Connect(mode)) => {
                connect(sessions, manager, &peer.client_name, mode);
                actions.connected_peer = Some(peer.client_name.clone());
            }
            Some(DeviceCardAction::Switch) => {
                if let Some(session) = existing {
                    sessions.activate(
                        ui.ctx(),
                        manager,
                        &session.session_id,
                        SessionRole::Controller,
                    );
                }
            }
            Some(DeviceCardAction::Disconnect) => {
                if let Some(session) = existing {
                    manager.abort_session(&session.session_id);
                }
            }
            Some(DeviceCardAction::ToggleFavorite) => {
                actions.toggle_favorite = Some(peer.client_name.clone());
            }
            None => {}
        }
    }
    title_rect
}

/// 平台权限提示（缺失时给出「去授权」按钮，避免被控时静默黑屏）；返回是否画了提示。
///
/// macOS 上授权后必须重启进程才生效，故缺失权限时额外给一个「立即重启」按钮（其它平台不显示）。
fn show_permissions(ui: &mut Ui, actions: &mut RemoteTabActions) -> bool {
    let perms = remote::permissions();
    if !perms.supported || perms.all_granted() {
        return false;
    }
    let restart = cfg!(target_os = "macos");
    widgets::info_bar_custom(ui, Tone::Warn, |ui| {
        let p = palette(ui.style());
        ui.label(
            RichText::new("远程控制权限不足")
                .font(icons::heading_font(13.5))
                .color(p.text_1),
        );
        ui.add_space(2.0);
        if !perms.screen_capture {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("缺少「屏幕录制」权限，被控时无法采集画面。")
                        .size(12.0)
                        .color(p.text_2),
                );
                if widgets::button(ui, "请求授权", None, ButtonKind::Secondary).clicked() {
                    remote::request_permission(PermissionKind::ScreenCapture);
                }
                if widgets::button(ui, "打开系统设置", None, ButtonKind::Secondary).clicked()
                {
                    remote::open_permission_settings(PermissionKind::ScreenCapture);
                }
            });
        }
        if !perms.accessibility {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("缺少「辅助功能」权限，被控时无法注入鼠标键盘。")
                        .size(12.0)
                        .color(p.text_2),
                );
                if widgets::button(ui, "请求授权", None, ButtonKind::Secondary).clicked() {
                    remote::request_permission(PermissionKind::Accessibility);
                }
                if widgets::button(ui, "打开系统设置", None, ButtonKind::Secondary).clicked()
                {
                    remote::open_permission_settings(PermissionKind::Accessibility);
                }
            });
        }
        ui.label(
            RichText::new(
                "点击「请求授权」后系统会弹授权框；若之前拒绝过，请在系统设置里打开开关。\
                 授权后需重启本应用方可生效。",
            )
            .size(12.0)
            .color(p.text_2),
        );
        if restart {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if widgets::button(ui, "立即重启", Some(Icon::Refresh), ButtonKind::Secondary)
                    .on_hover_text("以原参数重新启动应用，让刚授予的权限生效")
                    .clicked()
                {
                    actions.restart_app = true;
                }
                ui.label(
                    RichText::new("授予权限后点此重启，无需手动退出再打开")
                        .size(12.0)
                        .color(p.text_2),
                );
            });
        }
    });
    true
}

/// 断线自动重连提示条（与独立窗口里那条同源，这里给隐藏窗口时的可见入口）。
///
/// 重连中的槽位可能有多条（多开时同时断了两条）：逐条给出提示与「立即重试 / 停止」。
fn show_reconnect(ui: &mut Ui, sessions: &Arc<SessionViews>, manager: &Arc<RemoteManager>) {
    for view in sessions.reconnecting_views() {
        let mut v = lock(&view);
        let Some(note) = v.reconnect_note.clone() else {
            continue;
        };
        let active = v.reconnect_active;
        let p = palette(ui.style());
        widgets::info_bar_custom(ui, Tone::Warn, |ui| {
            ui.label(
                RichText::new(note)
                    .font(theme::font_body_s())
                    .color(p.text_1),
            );
            if active {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if widgets::button(ui, "立即重试", None, ButtonKind::Secondary).clicked() {
                        if let Some(target) = v.reconnect.retry_now(Instant::now()) {
                            manager.request_connect(&target.client_name, target.mode);
                        }
                    }
                    if widgets::button(ui, "停止", None, ButtonKind::Ghost).clicked() {
                        v.reconnect.cancel();
                        v.reconnect_note = None;
                        v.reconnect_active = false;
                    }
                });
            }
        });
        ui.add_space(8.0);
    }
}

/// 被控期间的常驻横幅（02 §3.2 强调卡：`card` 底 + 1px `warn`@35% 边 + 标题前 8px warn dot）。
///
/// 由 `GuiApp` 在**纸面最上方、所有 Tab 之前**调用（不随页面滚动），确保被控时无论用户
/// 在哪个页都能看到并随时中断。被控会话不一定在焦点上，故从 `state.sessions` 里找被控
/// 会话，并取**它自己**的快照显示延迟 / 路径 / 声音状态；中断也只中止这一条。
pub fn controlled_banner(ui: &mut Ui, manager: Option<&Arc<RemoteManager>>) {
    let Some(manager) = manager else {
        return;
    };
    let state = manager.snapshot();
    let Some(controlled) = state
        .sessions
        .iter()
        .find(|summary| summary.role == SessionRole::Controlled)
    else {
        return;
    };
    let session_id = controlled.session_id.clone();
    let peer_name = controlled.peer_name.clone();
    let state = manager.snapshot_for(&session_id).unwrap_or(state);
    let p = palette(ui.style());
    egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0_f32, with_alpha(p.warn, 89)))
        .corner_radius(CornerRadius::same(theme::R_LG))
        .inner_margin(egui::Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                ui.painter().circle_filled(dot_rect.center(), 4.0, p.warn);
                ui.add_space(4.0);
                let title = format!("正在被「{peer_name}」远程控制");
                // 标题限宽截断：按钮固定占右侧，窄窗口下标题不会压到按钮下面。
                let title_w = (ui.available_width() - 230.0).max(120.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(title_w, 26.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(title)
                                    .font(theme::font_h3())
                                    .color(p.text_1),
                            )
                            .truncate(),
                        );
                    },
                );
                // 右对齐布局里先加的在最右：危险的「立即中断」放最右（Windows 对话框惯例）。
                widgets::right_row(ui, |ui| {
                    if widgets::button(ui, "立即中断", None, ButtonKind::Danger).clicked() {
                        // 只中止这一条被控会话（多开时不动本机控制别人的会话）。
                        manager.abort_session(&session_id);
                    }
                    // 声音是独立于画面的权限：用户可以在**不中断会话**的前提下只停声音。
                    if state.audio_enabled
                        && widgets::button(ui, "停止转发声音", None, ButtonKind::Secondary)
                            .clicked()
                    {
                        manager.set_audio_allowed(false);
                    }
                });
            });
            // 延迟与数据面路径（被控方最关心的两项：卡不卡、直连还是中继）。
            show_latency(ui, &state, None);
            if state.audio_enabled {
                ui.label(
                    RichText::new("系统声音与画面一起转发中")
                        .font(theme::font_caption())
                        .color(p.text_2),
                );
            }
            // 被控时明确告知对外共享的目录，让用户一眼看到别人能读到什么。
            if let Some(dir) = manager.share_dir() {
                ui.label(
                    RichText::new(format!("对外共享目录：{}", dir.display()))
                        .font(theme::font_caption())
                        .color(p.text_2),
                );
            }
        });
}

/// 延迟（按阈值上色）与数据面路径；本端作为**被控端**时另有编码侧读数（阶段 3 QoS）。
///
/// `keyframe_rate` 是控制器侧的关键帧请求速率（次/秒）；被控端传 `None`。
fn show_latency(ui: &mut Ui, state: &RemoteUiState, keyframe_rate: Option<u32>) {
    ui.horizontal_wrapped(|ui| {
        match state.latency_ms {
            Some(ms) => {
                ui.colored_label(
                    latency_color(ms),
                    RichText::new(format!("延迟 {ms} ms")).small(),
                );
            }
            None => {
                ui.label(RichText::new("延迟 —").weak().small());
            }
        }
        if let Some(path) = state.transport {
            ui.label(
                RichText::new(format!("路径 {}", transport_label(path)))
                    .weak()
                    .small(),
            );
        }
        // 被控端编码侧读数（由编码任务每秒经进程内通道上报）：编码耗时 / 实测帧率 / 当前生效
        // 码率，以及出码拆解（关键帧 vs 普通帧的码率）与平均变化面积。控制器侧恒为 `None`。
        if let Some(ms) = state.encode_ms {
            let capture = state.encode_capture_us.map_or(String::new(), |us| {
                format!(" · 采集 {:.1} ms", f64::from(us) / 1000.0)
            });
            let fps = state
                .encode_fps
                .map_or("—".to_owned(), |f| format!("{f} fps"));
            let kbps = state.encode_kbps.map_or("—".to_owned(), format_kbps);
            let mut parts = vec![format!("编码 {ms} ms{capture}"), fps, kbps];
            if let Some(n) = state.encode_skipped.filter(|n| *n > 0) {
                parts.push(format!("跳过 {n}/s"));
            }
            // 出码拆解：关键帧与普通帧分开显示，才看得出带宽尖峰是不是 IDR 造成的。
            if let Some(n) = state.encode_keyframes.filter(|n| *n > 0) {
                parts.push(format!("关键帧 {n}/s"));
            }
            if let Some(kbps) = state.encode_idr_kbps.filter(|n| *n > 0) {
                parts.push(format!("关键帧 {}", format_kbps(kbps)));
            }
            // 单个关键帧的平均大小：`累计关键帧字节 / 关键帧数 / 1024`。
            if let (Some(bytes), Some(n)) = (
                state.encode_idr_bytes,
                state.encode_keyframes.filter(|n| *n > 0),
            ) {
                let avg_kb = bytes / (u64::from(n) * 1024);
                parts.push(format!("关键帧平均 {avg_kb} KB"));
            }
            if let Some(kbps) = state.encode_p_kbps.filter(|n| *n > 0) {
                parts.push(format!("普通帧 {}", format_kbps(kbps)));
            }
            if let Some(permille) = state.encode_changed_permille.filter(|n| *n > 0) {
                parts.push(format!("变化 {}", format_permille_percent(permille)));
            }
            ui.label(RichText::new(parts.join(" · ")).weak().small());
        }
        // 控制器侧的关键帧请求速率：0/s 时不占版面。
        if let Some(rate) = keyframe_rate.filter(|n| *n > 0) {
            ui.label(RichText::new(format!("关键帧请求 {rate}/s")).weak().small());
        }
        // 控制器侧的补丁速率：0/s 时不占版面。
        if let Some(n) = state.decode_patches.filter(|n| *n > 0) {
            ui.label(RichText::new(format!("补丁 {n}/s")).weak().small());
        }
    });
}

/// 把千分比显示成百分比（保留一位小数，整数时省略 `.0`）：`30` → `3%`、`3` → `0.3%`。
fn format_permille_percent(permille: u32) -> String {
    let whole = permille / 10;
    let tenths = permille % 10;
    if tenths == 0 {
        format!("{whole}%")
    } else {
        format!("{whole}.{tenths}%")
    }
}

/// 会话模式的中文说明（审批弹窗按「要什么权限」写清楚，不能只显示英文枚举名）。
fn mode_label(mode: RemoteMode) -> &'static str {
    match mode {
        RemoteMode::Control => "完全控制（画面 + 鼠标键盘）",
        RemoteMode::ViewOnly => "仅观看",
        RemoteMode::FileTransfer => "仅文件传输",
    }
}

/// 距自动拒绝还剩多少毫秒（`deadline_ms` 为 epoch 毫秒；已过点时为 0）。
fn remaining_ms(deadline_ms: u64) -> u64 {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    deadline_ms.saturating_sub(now_ms)
}

/// 距自动拒绝还剩多少秒（`deadline_ms` 为 epoch 毫秒；已过点时为 0）。
fn remaining_secs(deadline_ms: u64) -> u64 {
    remaining_ms(deadline_ms) / 1000
}

/// 剩余时间占 [`APPROVAL_TIMEOUT`] 的比例（0.0–1.0），给倒计时进度条用。
///
/// 用千分比整数运算再转 `f32`，避免 `u64 → f32` 的精度损失告警。
fn remaining_fraction(deadline_ms: u64) -> f32 {
    let total = u64::try_from(APPROVAL_TIMEOUT.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    let permille = remaining_ms(deadline_ms).min(total).saturating_mul(1000) / total;
    f32::from(u16::try_from(permille).unwrap_or(1000).min(1000)) / 1000.0
}

/// 自动拒绝倒计时进度条：4px 圆角轨道 + 随剩余时间收缩的填充。
fn countdown_bar(ui: &mut Ui, fraction: f32, color: Color32, track: Color32) {
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), 4.0),
        Sense::hover(),
    );
    let radius = CornerRadius::same(2);
    ui.painter().rect_filled(rect, radius, track);
    let width = rect.width() * fraction.clamp(0.0, 1.0);
    if width > 0.5 {
        let fill = Rect::from_min_size(rect.min, Vec2::new(width, rect.height()));
        ui.painter().rect_filled(fill, radius, color);
    }
}

/// 待确认的远程接入弹窗（安全提示，**必须在所有页面之上**）。
///
/// 由 `GuiApp` 每帧调用（与 [`controlled_banner`] 同理）：请求到达时用户可能正在任何页面、
/// 窗口甚至已隐藏到托盘，安全提示绝不能只在「远程」页可见。
///
/// 只展示 [`rust_tunnel_remote::PendingApproval`] 携带的字段——其中**不含**握手 token。
/// 弹窗壳走 v2 `modal_scaffold`（scrim、r20、shadow_3、180ms 入场）；内容与结构沿用现状：
/// 倒计时随 `GuiApp::update` 的 `request_repaint_after` 自然刷新，无需额外唤醒。
///
/// `remember` 是「本次运行内不再询问该对端」的勾选态，由 `GuiApp` 持有。
/// 安全弹窗**必须显式选择**：点遮罩 / Esc 不关闭（忽略 `should_close`），不自动拒绝也不放行。
#[expect(
    clippy::too_many_lines,
    reason = "弹窗的请求卡、倒计时条、风险条与按钮组必须放在一起看，拆开只会把布局顺序打散"
)]
pub fn approval_modal(
    ctx: &egui::Context,
    remember: &mut bool,
    manager: Option<&Arc<RemoteManager>>,
) {
    let Some(manager) = manager else {
        return;
    };
    let state = manager.snapshot();
    let Some(pending) = state.pending_approval.as_ref() else {
        // 请求已消失（批准/拒绝/超时/断线）：清掉勾选态，别让它带到下一条请求。
        *remember = false;
        return;
    };

    let _ = widgets::modal_scaffold(ctx, egui::Id::new("remote_approval"), 420.0, |ui| {
        let p = palette(ui.style());
        // 右上角关闭与「拒绝」同义：安全提示弹窗的默认必须是**不放行**。
        if widgets::modal_title(ui, "远程接入请求") {
            manager.reject_pending(None);
            return;
        }
        ui.add_space(6.0);

        // 请求方主卡：谁、要什么权限、还剩多久，三件事一屏可辨。
        egui::Frame::new()
            .fill(p.surface_2)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(egui::Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover());
                    ui.painter()
                        .rect_filled(rect, CornerRadius::same(12), p.accent_soft);
                    icons::paint(
                        ui.painter(),
                        Rect::from_center_size(rect.center(), Vec2::splat(22.0)),
                        Icon::Monitor,
                        p.accent,
                        1.6,
                    );
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(format!("「{}」请求接入本机", pending.from_name))
                                .font(icons::heading_font(16.0))
                                .color(p.text_1),
                        );
                        ui.add_space(4.0);
                        widgets::badge(
                            ui,
                            mode_label(pending.mode),
                            mode_tone(pending.mode),
                            Some(Icon::Shield),
                        );
                    });
                });

                ui.add_space(12.0);
                let remaining = remaining_secs(pending.deadline_ms);
                let urgent = remaining <= 10;
                let accent = if urgent { p.err } else { p.warn };
                ui.horizontal(|ui| {
                    icons::icon(
                        ui,
                        Icon::Clock,
                        13.0,
                        if urgent { p.err } else { p.text_2 },
                    );
                    ui.label(
                        RichText::new(format!("{remaining} 秒后自动拒绝"))
                            .font(theme::font_num_s())
                            .color(if urgent { p.err } else { p.warn }),
                    );
                });
                ui.add_space(5.0);
                countdown_bar(
                    ui,
                    remaining_fraction(pending.deadline_ms),
                    accent,
                    p.surface_2,
                );
            });

        ui.add_space(10.0);
        // 三种模式的风险各不相同，都要写明白——批准是知情同意。
        let risk = match pending.mode {
            RemoteMode::Control => "批准后对方可看到你的屏幕，并操作你的鼠标键盘。",
            RemoteMode::ViewOnly => "批准后对方可看到你的屏幕（但不能操作鼠标键盘）。",
            RemoteMode::FileTransfer => "批准后对方可读取共享目录中的文件，并可向其中写入文件。",
        };
        widgets::info_bar(ui, Tone::Warn, None, risk);
        widgets::switch_row(ui, "信任该对端（以后免确认）", None, remember);
        ui.label(
            RichText::new(
                "勾选后该对端会被记住并持久保存，下次接入不再弹窗；可随时在「远程 → 本机被控 → \
                 已信任对端」中移除。请只信任你自己的设备。",
            )
            .font(theme::font_caption())
            .color(p.text_2),
        );
        ui.add_space(10.0);
        // 右对齐，主操作「允许」放最右（Windows 对话框惯例）；「拒绝」是默认安全出口。
        ui.horizontal(|ui| {
            widgets::right_row(ui, |ui| {
                if widgets::button(ui, "允许", Some(Icon::Check), ButtonKind::Primary).clicked() {
                    manager.approve_pending(*remember);
                }
                if widgets::button(ui, "拒绝", Some(Icon::Close), ButtonKind::Secondary).clicked()
                {
                    manager.reject_pending(None);
                }
            });
        });
    });
}

/// 在线客户端列表的过滤与排序（纯函数，便于单测）。
///
/// - 搜索词非空时按 `display_name` / `client_name` / 平台展示名做大小写不敏感的子串匹配；
///   空搜索词不过滤。
/// - 排序：收藏优先（按收藏列表顺序）→ 最近连接（按最近顺序）→ 其余保持原顺序（稳定）。
pub(crate) fn visible_peers<'a>(
    peers: &'a [RemotePeerInfo],
    query: &str,
    favorites: &[String],
    recent: &[String],
) -> Vec<&'a RemotePeerInfo> {
    let needle = query.trim().to_lowercase();
    let matches = |peer: &RemotePeerInfo| {
        needle.is_empty()
            || peer.display_name.to_lowercase().contains(&needle)
            || peer.client_name.to_lowercase().contains(&needle)
            || platform_label(&peer.platform)
                .to_lowercase()
                .contains(&needle)
    };
    let rank = |list: &[String], name: &str| {
        list.iter()
            .position(|item| item == name)
            .unwrap_or(usize::MAX)
    };
    let mut ranked: Vec<(usize, usize, usize, &RemotePeerInfo)> = peers
        .iter()
        .enumerate()
        .filter(|(_, peer)| matches(peer))
        .map(|(idx, peer)| {
            (
                rank(favorites, &peer.client_name),
                rank(recent, &peer.client_name),
                idx,
                peer,
            )
        })
        .collect();
    ranked.sort_by_key(|(fav, recent_rank, idx, _)| (*fav, *recent_rank, *idx));
    ranked.into_iter().map(|(_, _, _, peer)| peer).collect()
}

/// 设备行副信息：`{平台} · {N} 显示器 · {client_name}`（空项省略）。
///
/// 补上 `client_name` 是为了区分同名设备（两台都叫「办公室-PC」时，只有它是稳定标识）。
/// 展示名与客户端名相同时不重复写。地址不在本协议快照里（`RemotePeerInfo` 无 addr），故省略。
fn peer_meta(peer: &RemotePeerInfo) -> String {
    let mut parts = Vec::new();
    let platform = platform_label(&peer.platform);
    if platform != "—" {
        parts.push(platform.to_owned());
    }
    parts.push(format!("{} 显示器", peer.displays));
    if !peer.client_name.is_empty() && peer.client_name != peer.display_name {
        parts.push(peer.client_name.clone());
    }
    parts.join(" · ")
}

/// 发起连接：只记下连接意图（新会话出现时由 `SessionViews::sync` 据此写入重连目标）并发请求。
///
/// 多开语义下**不中止**任何已有会话；目标客户端名 + 模式由引擎排队，授权到达后各自开窗口。
fn connect(
    sessions: &Arc<SessionViews>,
    manager: &Arc<RemoteManager>,
    client_name: &str,
    mode: RemoteMode,
) {
    sessions.note_connect_intent(client_name, mode);
    manager.request_connect(client_name, mode);
}

#[cfg(test)]
mod tests {
    //! 远程页纯逻辑单测：在线客户端过滤/排序、单列三段顺序、滚动锚点解析。

    use super::*;

    fn peer(client_name: &str, display_name: &str, platform: &str) -> RemotePeerInfo {
        RemotePeerInfo {
            client_name: client_name.to_owned(),
            display_name: display_name.to_owned(),
            platform: platform.to_owned(),
            displays: 1,
        }
    }

    fn names<'a>(peers: &[&'a RemotePeerInfo]) -> Vec<&'a str> {
        peers.iter().map(|p| p.client_name.as_str()).collect()
    }

    /// 不设顶部 Tab：同屏单列三段，顺序固定 = 会话 → 本机被控 → 在线设备（02 §8.1）。
    #[test]
    fn remote_sections_are_single_column() {
        assert_eq!(
            REMOTE_SECTION_ORDER,
            [
                RemoteSection::Sessions,
                RemoteSection::LocalControl,
                RemoteSection::Devices
            ],
            "远程页区块顺序必须固定为 进行中的会话 → 本机被控 → 在线设备"
        );
    }

    /// `RUST_TUNNEL_GUI_REMOTE_TAB` 现在是首屏滚动锚点（02 §3.1）：`other` → 在线设备，
    /// `remote`（旧值）/`local` → 本机被控，缺省/乱写 → 不滚动。
    #[test]
    fn remote_anchor_parses_legacy_values() {
        assert_eq!(parse_remote_anchor(Some("other")), Some(RemoteAnchor::Devices));
        assert_eq!(
            parse_remote_anchor(Some("remote")),
            Some(RemoteAnchor::LocalControl)
        );
        assert_eq!(
            parse_remote_anchor(Some(" local ")),
            Some(RemoteAnchor::LocalControl)
        );
        assert_eq!(parse_remote_anchor(None), None);
        assert_eq!(parse_remote_anchor(Some("nonsense")), None);
    }

    #[test]
    fn visible_peers_filters_case_insensitively_on_name_and_platform() {
        let peers = vec![
            peer("home-nas", "HOME-NAS", "windows"),
            peer("mac-mini", "Mac mini", "macos"),
            peer("office-pc", "Office PC", "linux"),
        ];
        // 空搜索词：全部保留。
        assert_eq!(
            names(&visible_peers(&peers, "  ", &[], &[])),
            vec!["home-nas", "mac-mini", "office-pc"]
        );
        // 按展示名 / client_name，大小写不敏感。
        assert_eq!(
            names(&visible_peers(&peers, "nas", &[], &[])),
            vec!["home-nas"]
        );
        assert_eq!(
            names(&visible_peers(&peers, "MINI", &[], &[])),
            vec!["mac-mini"]
        );
        // 按平台展示名（macOS / Linux）。
        assert_eq!(
            names(&visible_peers(&peers, "linux", &[], &[])),
            vec!["office-pc"]
        );
        // 无匹配：空列表（UI 显示空状态）。
        let none = visible_peers(&peers, "nonexistent", &[], &[]);
        assert_eq!(none.len(), 0, "无匹配应为空：{none:?}");
    }

    #[test]
    fn visible_peers_sorts_favorites_then_recent_then_original() {
        let peers = vec![
            peer("a", "Alpha", "windows"),
            peer("b", "Beta", "windows"),
            peer("c", "Gamma", "windows"),
            peer("d", "Delta", "windows"),
        ];
        // 收藏优先（按收藏列表顺序），其余按最近连接顺序，最后保持原顺序。
        let favorites = vec!["c".to_owned(), "a".to_owned()];
        let recent = vec!["d".to_owned(), "a".to_owned()];
        let sorted = visible_peers(&peers, "", &favorites, &recent);
        assert_eq!(names(&sorted), vec!["c", "a", "d", "b"]);
    }
}
