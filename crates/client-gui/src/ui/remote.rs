//! 「远程」Tab：本机被控与接入策略、已信任对端、会话摘要、在线客户端列表。
//!
//! 画面 / 输入捕获 / 剪贴板 / 文件面板已整体迁到独立会话窗口（[`crate::ui::session_window`]）；本
//! Tab 只留下**摘要卡**：会话状态、延迟、数据面路径、以及「显示窗口 / 中断会话」两个动作。会话窗
//! 口可被最小化（会话继续保留），故这里必须留一个把它召回入口。
//!
//! 信息架构（Fluent，页头 + 顶部两个 Tab）：
//! - **页头**：标题 / 副标题 / 控制通道状态徽标（固定，不随内容滚动）；
//! - **Tab 行**：「本机被控」/「连接到其他设备」二选一（固定，不随内容滚动）；
//! - **本机被控**：允许被控、接入确认策略、自动锁屏、本机元信息、已信任对端、被控方会话摘要；
//! - **连接到其他设备**：重连提示、控制方会话摘要、在线客户端。
//!
//! 为什么用 Tab 而不是继续上下堆叠：这两大区的**语义完全独立**（一个是「别人能连我」，一个是
//! 「我去连别人」），彼此之间没有阅读顺序上的依赖；而默认窗口只有 760 宽、高度也有限，两个大区
//! 叠在一起时第二区几乎整块落在可视区之外（本页此前还没有滚动区）。拆成 Tab 后每个 Tab 只
//! 呈现一条完整任务线，窗口再矮也只需滚动一个区。

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use egui::{Align, Color32, Layout, RichText, Ui, Vec2};
use rust_tunnel_common::protocol::{RemoteMode, RemotePeerInfo};
use rust_tunnel_remote::{
    ActiveSessionInfo, ApprovalPolicy, RemoteManager, RemoteUiState, SessionRole, SessionState,
    SessionSummary, APPROVAL_TIMEOUT,
};

use crate::app::AppState;
use crate::remote::sessions::SessionViews;
use crate::remote::{self, PermissionKind, RemoteView};
use crate::ui::icons::{self, Icon};
use crate::ui::session_window::{format_kbps, latency_color, mode_short, transport_label};
use crate::ui::theme::{palette, Palette};
use crate::ui::widgets::{self, ButtonKind, Tone};

/// 会话状态中文标签。
pub fn state_label(state: SessionState) -> &'static str {
    match state {
        SessionState::Negotiating => "协商中",
        SessionState::Connecting => "建立连接中",
        SessionState::Active => "已连接",
        SessionState::Ended => "已结束",
    }
}

/// 会话状态对应的语义色调（徽标用）。
fn state_tone(state: SessionState) -> Tone {
    match state {
        SessionState::Active => Tone::Ok,
        SessionState::Connecting | SessionState::Negotiating => Tone::Warn,
        SessionState::Ended => Tone::Neutral,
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

/// 取共享视图的锁（中毒时取回内部值，一个视图锁中毒不该拖垮整个 UI）。
fn lock(view: &Arc<Mutex<RemoteView>>) -> MutexGuard<'_, RemoteView> {
    view.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 「远程」页顶部的两个 Tab。
///
/// 两个大区语义独立（「别人能连我」vs「我去连别人」），默认窗口放不下并排展示，故用 Tab 二选一。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RemoteTab {
    /// 本机被控：被控开关、接入确认、自动锁屏、已信任对端、被控方会话摘要。
    #[default]
    LocalControl,
    /// 连接到其他设备：重连提示、控制方会话摘要、在线客户端列表。
    OtherDevices,
}

/// 「远程」页的跨帧 UI 状态（选中的 Tab 与在线客户端搜索词）。
///
/// 由 `GuiApp` 持有并传入 [`show`]：Tab 选择与搜索词必须在帧之间保持，否则每次重绘都会跳回
/// 第一个 Tab / 清空搜索。
#[derive(Default)]
pub struct RemotePage {
    /// 当前选中的 Tab（默认「本机被控」）。
    pub tab: RemoteTab,
    /// 在线客户端列表的搜索词（按 display_name / client_name / 平台，大小写不敏感）。
    pub search: String,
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

/// 「远程」Tab 的用户操作结果，由 `GuiApp` 同步到引擎与偏好文件。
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

/// 页头右侧的控制通道状态徽标。
///
/// 三种状态互斥且按「先看连接、再看能力」判定：控制通道没连上时，服务端能力位是陈旧的，
/// 说「未启用远程控制」会误导用户（他看到的其实是断线）。
fn header_badge(ui: &mut Ui, state: &RemoteUiState) {
    if !state.connected {
        widgets::badge(ui, "控制通道未连接", Tone::Neutral, Some(Icon::Pulse));
    } else if !state.capability {
        widgets::badge(ui, "服务端未启用远程控制", Tone::Warn, Some(Icon::Warning));
    } else {
        widgets::badge(ui, "控制通道已连接", Tone::Ok, Some(Icon::Check));
    }
}

/// 渲染「远程」页。返回本帧的用户操作，由调用方（`GuiApp`）同步到引擎、托盘与偏好文件。
///
/// `page` 携带跨帧的 UI 状态（当前 Tab）；页头与 Tab 行留在滚动区外固定，只有 Tab 内容滚动。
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
                widgets::badge(ui, "控制通道未连接", Tone::Neutral, Some(Icon::Pulse));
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

    widgets::page_header(
        ui,
        "远程",
        "本机被控、接入策略与在线设备",
        |ui| {
            header_badge(ui, &state);
        },
    );

    // 活动会话切换条：页头下方、Tab 行上方（多开时无论当前在哪个 Tab 都能看到全部会话，
    // 且不随 Tab 内容滚动）。没有任何会话时整条隐藏。
    if !state.sessions.is_empty() {
        show_session_switcher(ui, sessions, manager, &state);
        ui.add_space(10.0);
    }

    // Tab 行：直接左对齐放在页头下方（**不要**用裸 `with_layout` 做右对齐——它会吃掉父级剩余
    // 高度，把下面的滚动区压成零高）。
    if let Some(tab) = ui
        .horizontal(|ui| {
            widgets::segmented(
                ui,
                page.tab,
                &[
                    (RemoteTab::LocalControl, "本机被控"),
                    (RemoteTab::OtherDevices, "连接到其他设备"),
                ],
            )
        })
        .inner
    {
        page.tab = tab;
    }
    ui.add_space(10.0);

    // 每个 Tab 各自记住滚动位置：切到另一条任务线时不会停在上一个 Tab 的半截位置。
    let mut actions = RemoteTabActions::default();
    egui::ScrollArea::vertical()
        .id_salt(("remote_page", matches!(page.tab, RemoteTab::OtherDevices)))
        .auto_shrink([false, false])
        .show(ui, |ui| match page.tab {
            RemoteTab::LocalControl => {
                if app_state.service_owner().is_service() {
                    // 服务实例承载本机被控身份：本页跳过的开关只影响本窗口（当前不生效），
                    // 与其让用户改了没反应，不如直接说清现状与去哪里管。
                    widgets::notice_strip(
                        ui,
                        Tone::Warn,
                        "无人值守服务正在承载本机被控（按 host.toml 处理）；本窗口仅作控制端在线，\
                         可在「连接到其他设备」远程其他机器。",
                    );
                    show_trusted_peers(ui, &state, manager);
                } else {
                    show_permissions(ui, &mut actions);
                    show_local_control(ui, &state, &mut actions);
                    show_trusted_peers(ui, &state, manager);
                    // 被控方的会话摘要只在这个 Tab 出现：它属于「别人正在连我」这条任务线。
                    show_session(ui, sessions, manager, &state, SessionRole::Controlled);
                }
            }
            RemoteTab::OtherDevices => {
                show_reconnect(ui, sessions, manager);
                // 控制端的最近错误（对端离线 / 被拒绝 / 审批超时等）必须在这个 Tab 也看得到：
                // 它原本只画在「本机被控」Tab 的本机元信息里，用户点了连接后站在这个 Tab 上
                // 只会看到「什么都没发生」。放在 show_peers 之前，避免被任何 early return 吞掉。
                if let Some(err) = state.last_error.as_deref() {
                    widgets::info_bar(ui, Tone::Err, None, &format!("最近错误：{err}"));
                }
                // 控制中的会话摘要并进「在线客户端」卡片，直接显示在列表上方（同一张卡，
                // 不再单独占一张卡片）；被控方的摘要仍留在「本机被控」Tab。
                show_peers(
                    ui,
                    &state,
                    manager,
                    sessions,
                    page,
                    highlights,
                    &mut actions,
                );
            }
        });
    actions
}

/// 平台权限提示（缺失时给出「去授权」按钮，避免被控时静默黑屏）。
///
/// macOS 上授权后必须重启进程才生效，故缺失权限时额外给一个「立即重启」按钮（其它平台不显示）。
fn show_permissions(ui: &mut Ui, actions: &mut RemoteTabActions) {
    let perms = remote::permissions();
    if !perms.supported || perms.all_granted() {
        return;
    }
    let restart = cfg!(target_os = "macos");
    widgets::info_bar_custom(ui, Tone::Warn, |ui| {
        let p = palette(ui.style());
        ui.label(
            RichText::new("远程控制权限不足")
                .font(icons::heading_font(13.5))
                .color(p.text),
        );
        ui.add_space(2.0);
        if !perms.screen_capture {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("缺少「屏幕录制」权限，被控时无法采集画面。")
                        .size(12.0)
                        .color(p.text_weak),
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
                        .color(p.text_weak),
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
            .color(p.text_weak),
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
                        .color(p.text_weak),
                );
            });
        }
    });
}

/// 「本机被控」卡片：被控开关、接入确认策略、自动锁屏、本机元信息。
fn show_local_control(ui: &mut Ui, state: &RemoteUiState, actions: &mut RemoteTabActions) {
    widgets::card(ui, |ui| {
        // 卡片标题：这一张卡是「本机被控」这条任务线的主开关区。
        ui.horizontal(|ui| {
            widgets::inline_title(ui, Icon::Shield, "本机被控");
        });
        ui.add_space(6.0);
        widgets::divider(ui);
        // 被控总开关：整行可点。
        let mut enabled = state.enabled;
        if widgets::switch_row(
            ui,
            "允许被远程控制",
            Some("开启后本机屏幕与输入可被持有效 token 的对端接管"),
            &mut enabled,
        ) {
            actions.allow_remote = Some(enabled);
        }

        ui.add_space(6.0);
        widgets::divider(ui);
        ui.add_space(8.0);

        show_approval_policy(ui, state, actions);

        ui.add_space(2.0);
        widgets::divider(ui);
        ui.add_space(8.0);

        // 会话结束后自动锁屏：默认关闭。它改变的是**本机**状态，故必须在接入确认策略旁边
        // 让用户显式选择；纯文件传输会话不触发（会话收尾守卫只在该会话共享画面时创建）。
        let mut auto_lock = state.auto_lock_on_disconnect;
        if widgets::switch_row(
            ui,
            "会话结束后自动锁定本机屏幕",
            Some("被控会话结束（含网络断开）后锁定本机屏幕；仅文件传输会话不触发。"),
            &mut auto_lock,
        ) {
            actions.auto_lock_on_disconnect = Some(auto_lock);
        }

        ui.add_space(6.0);
        widgets::divider(ui);
        ui.add_space(8.0);

        show_local_meta(ui, state);
    });
    ui.add_space(10.0);
}

/// 接入确认策略选择器与对应的风险说明。
fn show_approval_policy(ui: &mut Ui, state: &RemoteUiState, actions: &mut RemoteTabActions) {
    let p = palette(ui.style());
    ui.horizontal(|ui| {
        ui.label(RichText::new("接入确认").size(12.0).color(p.text_weak));
        ui.add_space(6.0);
        // 默认「需要确认」；「自动接受」是风险更高的无人值守选择。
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
    ui.add_space(6.0);
    match state.approval_policy {
        ApprovalPolicy::Confirm => {
            ui.label(
                RichText::new("需要确认：每次接入都会弹窗，由你决定是否放行。")
                    .size(12.0)
                    .color(p.text_weak),
            );
        }
        ApprovalPolicy::Auto => {
            widgets::info_bar(
                ui,
                Tone::Warn,
                None,
                "自动接受：任何在线客户端都能直接接管本机，不再向你询问（无人值守场景，风险最高）。",
            );
        }
    }
}

/// 本机元信息：三枚状态胶囊（控制通道 / 服务端能力 / 平台）+ 最近错误。
fn show_local_meta(ui: &mut Ui, state: &RemoteUiState) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
        widgets::badge(
            ui,
            if state.connected {
                "控制通道已连接"
            } else {
                "控制通道未连接"
            },
            if state.connected {
                Tone::Ok
            } else {
                Tone::Neutral
            },
            Some(if state.connected {
                Icon::Check
            } else {
                Icon::Pulse
            }),
        );
        widgets::badge(
            ui,
            if state.capability {
                "服务端已启用远程控制"
            } else {
                "服务端未启用远程控制"
            },
            if state.capability {
                Tone::Ok
            } else {
                Tone::Warn
            },
            Some(if state.capability {
                Icon::Check
            } else {
                Icon::Warning
            }),
        );
        widgets::badge(
            ui,
            &format!("平台 {}", platform_label(&state.self_platform)),
            Tone::Neutral,
            Some(Icon::Monitor),
        );
    });
    if let Some(err) = &state.last_error {
        ui.add_space(6.0);
        widgets::info_bar(ui, Tone::Err, None, &format!("最近错误：{err}"));
    }
}

/// 已信任对端列表：逐条可移除、可一键全清。列表为空时整段隐藏。
///
/// 信任名单由 GUI 持久化到 `gui.toml`（`GuiPrefs::remote_trusted_peers`，启动时种回引擎），
/// 因此这里说明的是「持久保存、可随时移除」，而不是旧版的「退出即清除」。
fn show_trusted_peers(ui: &mut Ui, state: &RemoteUiState, manager: &Arc<RemoteManager>) {
    if state.trusted_peers.is_empty() {
        return;
    }
    widgets::card(ui, |ui| {
        let p = palette(ui.style());
        ui.horizontal(|ui| {
            widgets::inline_title(ui, Icon::Shield, "已信任的对端");
            widgets::right_row(ui, |ui| {
                if widgets::button(ui, "全部清除", None, ButtonKind::Secondary).clicked() {
                    manager.clear_trusted();
                }
            });
        });
        ui.label(
            RichText::new(
                "已信任的对端会持久保存（退出应用后仍有效），接入时不再弹窗确认。\
                 请只信任你自己的设备，可随时逐条移除或全部清除。",
            )
            .size(12.0)
            .color(p.text_weak),
        );
        ui.add_space(8.0);
        for (index, name) in state.trusted_peers.iter().enumerate() {
            if index > 0 {
                widgets::divider(ui);
            }
            ui.horizontal(|ui| {
                ui.add_space(2.0);
                icons::icon(ui, Icon::Check, 14.0, p.ok);
                ui.add_space(2.0);
                ui.label(RichText::new(name.as_str()).size(13.5).color(p.text));
                widgets::right_row_sized(ui, 24.0, |ui| {
                    let remove = widgets::icon_button_colored(ui, Icon::Trash, "移除", Some(p.err));
                    if remove.clicked() {
                        manager.untrust(name);
                    }
                });
            });
        }
    });
    ui.add_space(10.0);
}

/// 活动会话切换条：主窗口里一眼看全所有会话（含被控会话），点击 chip 切焦点并前置窗口。
///
/// 放在页头下方、Tab 行上方：与当前 Tab 无关，用户在任意一条任务线上都能看到「现在有几条
/// 会话、哪条是焦点」。控制器会话 ≥2 时在条尾给「全部显示 / 全部隐藏」批量窗口操作。
fn show_session_switcher(
    ui: &mut Ui,
    sessions: &Arc<SessionViews>,
    manager: &Arc<RemoteManager>,
    state: &RemoteUiState,
) {
    let p = palette(ui.style());
    egui::Frame::new()
        .fill(p.surface_raised)
        .stroke(egui::Stroke::new(1.0_f32, p.stroke))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                widgets::inline_title(ui, Icon::Switch, "活动会话");
                widgets::badge(ui, &state.sessions.len().to_string(), Tone::Neutral, None);
                let controller_count = state
                    .sessions
                    .iter()
                    .filter(|s| s.role == SessionRole::Controller)
                    .count();
                widgets::right_row_sized(ui, 26.0, |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    // right_to_left：先加的在最右 →「全部显示」在最右（更常用）。
                    if controller_count >= 2
                        && widgets::button_sized(
                            ui,
                            "全部显示",
                            None,
                            ButtonKind::Secondary,
                            26.0,
                            12.0,
                        )
                        .on_hover_text("显示并前置全部远程会话窗口")
                        .clicked()
                    {
                        sessions.set_controller_windows_open(ui.ctx(), state, true);
                    }
                    if controller_count >= 2
                        && widgets::button_sized(
                            ui,
                            "全部隐藏",
                            None,
                            ButtonKind::Secondary,
                            26.0,
                            12.0,
                        )
                        .on_hover_text("隐藏全部远程会话窗口（会话继续运行，可随时单独显示）")
                        .clicked()
                    {
                        sessions.set_controller_windows_open(ui.ctx(), state, false);
                    }
                });
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                for summary in &state.sessions {
                    session_chip(ui, sessions, manager, summary, &p);
                }
            });
        });
}

/// 单个会话 chip：状态点 + 对端名 + 延迟 + 非完全控制模式标签 +（被控会话）「被控中」+ ✕。
///
/// 焦点会话用强调色底与描边高亮。点击 chip（✕ 之外）→ [`SessionViews::activate`]：切焦点并
/// 打开/前置控制端会话窗口；✕ → 只断开这一条会话（`abort_session`），不影响其它会话。
fn session_chip(
    ui: &mut Ui,
    sessions: &Arc<SessionViews>,
    manager: &Arc<RemoteManager>,
    summary: &SessionSummary,
    p: &Palette,
) {
    let focused = summary.focused;
    let mut close_clicked = false;
    let frame = egui::Frame::new()
        .fill(if focused { p.accent_dim } else { p.surface_alt })
        .stroke(egui::Stroke::new(
            if focused { 1.5_f32 } else { 1.0 },
            if focused { p.accent } else { p.stroke },
        ))
        .corner_radius(egui::CornerRadius::same(9))
        .inner_margin(egui::Margin::symmetric(9, 5))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let (dot_rect, _) =
                    ui.allocate_exact_size(egui::vec2(9.0, 9.0), egui::Sense::hover());
                ui.painter()
                    .circle_filled(dot_rect.center(), 3.4, session_dot_color(summary, p));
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
                if chip_close_button(ui, p, "断开此会话（不影响其它会话）").clicked()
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

/// 紧凑的 ✕ 图标按钮（18×18 点击区，悬停变错误色并带浅底）：会话 chip 与切换菜单行尾共用。
fn chip_close_button(ui: &mut Ui, p: &Palette, tip: &str) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(18.0), egui::Sense::click());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(5), p.surface_alt);
    }
    let color = if resp.hovered() { p.err } else { p.text_weak };
    let icon_rect = egui::Rect::from_center_size(rect.center(), Vec2::splat(11.0));
    icons::paint(ui.painter(), icon_rect, Icon::Close, color, 1.6);
    resp.on_hover_text(tip)
}

/// 会话状态点颜色：活跃会话按延迟上色（与工具条同源），协商 / 建立中用警告色。
fn session_dot_color(summary: &SessionSummary, p: &Palette) -> Color32 {
    match summary.state {
        SessionState::Active => summary.latency_ms.map_or(p.ok, latency_color),
        SessionState::Negotiating | SessionState::Connecting => p.warn,
        SessionState::Ended => p.text_disabled,
    }
}

/// 断线自动重连提示条（与独立窗口里那条同源，这里给没打开窗口时的可见入口）。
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
            ui.label(RichText::new(note).size(13.0).color(p.text));
            if active {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if widgets::button(ui, "立即重试", None, ButtonKind::Secondary).clicked() {
                        if let Some(target) = v.reconnect.retry_now(Instant::now()) {
                            manager.request_connect(&target.client_name, target.mode);
                        }
                    }
                    if widgets::button(ui, "停止", None, ButtonKind::Subtle).clicked() {
                        v.reconnect.cancel();
                        v.reconnect_note = None;
                        v.reconnect_active = false;
                    }
                });
            }
        });
        ui.add_space(4.0);
    }
}

/// 被控期间的常驻横幅（醒目提示 + 一键中断）。
///
/// 由 `GuiApp` 在**所有 Tab 顶部**调用，确保被控时无论用户切到哪个页都能看到并随时中断。
/// 被控会话不一定在焦点上（多开时用户可能正看着自己控制别人的窗口），故从 `state.sessions`
/// 里找被控会话，并取**它自己**的快照显示延迟 / 路径 / 声音状态；中断也只中止这一条。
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
    widgets::info_bar_custom(ui, Tone::Err, |ui| {
        ui.horizontal(|ui| {
            let title = format!("正在被「{peer_name}」远程控制");
            // 标题限宽截断：按钮固定占右侧，窄窗口下标题不会压到按钮下面。
            let title_w = (ui.available_width() - 212.0).max(120.0);
            ui.allocate_ui_with_layout(
                egui::Vec2::new(title_w, 26.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(title)
                                .font(icons::heading_font(14.5))
                                .color(p.text),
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
                // 这同时写会话否决位（`audio_allowed`），被控端音频任务 20 ms 内停下。
                if state.audio_enabled
                    && widgets::button(ui, "停止转发声音", None, ButtonKind::Secondary).clicked()
                {
                    manager.set_audio_allowed(false);
                }
            });
        });
        // 声音转发状态单独一行小字：标题里塞「· 画面与声音」在窄窗会被截断。
        if state.audio_enabled {
            ui.label(
                RichText::new("系统声音与画面一起转发中")
                    .size(12.0)
                    .color(p.text_weak),
            );
        }
        // 延迟与数据面路径是被控方最关心的两项（卡不卡、走的直连还是中继）。
        // 关键帧请求速率是被控端**收到**的请求（控制方发起），这里的横幅不展示。
        show_latency(ui, &state, None);
        // 被控时明确告知对外共享的目录，让用户一眼看到别人能读到什么。
        if let Some(dir) = manager.share_dir() {
            ui.label(
                RichText::new(format!("对外共享目录：{}", dir.display()))
                    .size(12.0)
                    .color(p.text_weak),
            );
        }
    });
}

/// 会话摘要卡（画面与输入已迁到独立窗口，这里只留状态与动作）。
///
/// `role` 指定本 Tab 关心的是哪一种角色的会话：只有焦点会话属于该角色时才绘制摘要。
/// 没有焦点会话时若全局也已无任何会话，用引擎的 `session_end` 事件给出「会话已结束」提示
/// （旧实现靠视图里的 `take_closed` 消费关闭原因；多开后会话结束即回收槽位，改读引擎事件）。
fn show_session(
    ui: &mut Ui,
    sessions: &Arc<SessionViews>,
    manager: &Arc<RemoteManager>,
    state: &RemoteUiState,
    role: SessionRole,
) {
    if let Some(active) = state.active.as_ref().filter(|active| active.role == role) {
        widgets::card(ui, |ui| session_body(ui, sessions, manager, state, active));
        ui.add_space(10.0);
        return;
    }
    if state.sessions.is_empty() {
        if let Some((_, end)) = state.session_end.as_ref() {
            widgets::info_bar(ui, Tone::Warn, Some("会话已结束"), end.reason.as_str());
            ui.add_space(10.0);
        }
    }
}

/// 会话摘要的卡片内容（「控制中」与「被控中」共用）。
///
/// 独立的 [`show_session`] 把它包进一张卡片；「连接到其他设备」Tab 则把它直接画进
/// 「在线客户端」卡片里，让活动会话显示在客户端列表上方，不再单独占一张卡。
fn session_body(
    ui: &mut Ui,
    sessions: &Arc<SessionViews>,
    manager: &Arc<RemoteManager>,
    state: &RemoteUiState,
    active: &ActiveSessionInfo,
) {
    // 关键帧请求速率：管理面只累计计数，这里按「累计值差分」每秒结算一次（与帧率同款）。
    // 只有控制器会发关键帧请求；被控端保持 `None`，不显示这一项。多开后每个会话的视图各有
    // 自己的计数基线，只推进 active 会话对应的那个槽位视图。
    let keyframe_rate = (active.role == SessionRole::Controller).then(|| {
        let total = state
            .keyframe_requests
            .iter()
            .copied()
            .fold(0u32, u32::saturating_add);
        let Some(view) = sessions.slot_view(&active.session_id) else {
            return 0;
        };
        let mut v = lock(&view);
        v.poll_keyframe_rate(total, Instant::now());
        v.keyframe_rate
    });

    let p = palette(ui.style());
    // 注意与 [`show_session`] 的参数 `role`（筛选用）区分：这里是要显示的文案。
    let role_label = match active.role {
        SessionRole::Controller => "控制中",
        SessionRole::Controlled => "被控中",
    };
    ui.horizontal(|ui| {
        widgets::inline_title(
            ui,
            if active.role == SessionRole::Controller {
                Icon::Monitor
            } else {
                Icon::Shield
            },
            role_label,
        );
        widgets::badge(
            ui,
            state_label(active.state),
            state_tone(active.state),
            None,
        );
        ui.label(
            RichText::new(format!("对端：{}", active.peer_name))
                .size(11.5)
                .color(p.text_weak),
        );
    });
    ui.add_space(6.0);
    show_latency(ui, state, keyframe_rate);

    if active.role == SessionRole::Controlled {
        ui.add_space(4.0);
        ui.label(
            RichText::new("本机画面正发送给控制方；如需终止请点「中断会话」。")
                .size(12.0)
                .color(p.text_weak),
        );
    }

    ui.add_space(8.0);
    ui.horizontal(|ui| {
        // 控制器才有独立窗口：没打开（最小化 / 关窗后未结束）时给个召回入口。
        // 注意召回的是**这条会话**的窗口（按 `active.session_id` 定位槽位与 viewport）。
        if active.role == SessionRole::Controller {
            let window_open = sessions
                .slot_view(&active.session_id)
                .is_some_and(|view| lock(&view).window_open);
            if !window_open
                && widgets::button_sized(ui, "显示窗口", None, ButtonKind::Secondary, 28.0, 12.5)
                    .clicked()
            {
                sessions.activate(
                    ui.ctx(),
                    manager,
                    &active.session_id,
                    SessionRole::Controller,
                );
            }
        }
        if widgets::button_sized(ui, "中断会话", None, ButtonKind::Danger, 28.0, 12.5).clicked()
        {
            // 多开后只结束这一条（焦点会话），不动其它会话；要全停用各会话自己的 ✕ / 中断。
            manager.abort_session(&active.session_id);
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
            // 采集耗时用微秒上报、按毫秒显示一位小数：GPU 采集常 <1 ms，整数毫秒会恒显示 0。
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
            // 单个关键帧的平均大小：`累计关键帧字节 / 关键帧数 / 1024`。同为「关键帧 x kbps」时，
            // 大量小 IDR 与少量巨大 IDR 的观感完全不同，这个数才是带宽尖峰的真正尺度。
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
        // 控制器侧的关键帧请求速率：这一项说明「画面在靠补 IDR 恢复」的频率，配合上面的丢包
        // 读数可区分「对端没出帧」与「本端解码链反复断裂」。0/s 时不占版面。
        if let Some(rate) = keyframe_rate.filter(|n| *n > 0) {
            ui.label(RichText::new(format!("关键帧请求 {rate}/s")).weak().small());
        }
        // 控制器侧的补丁速率：补丁模式下画面靠脏矩形增量更新，全帧几乎不再出现，这一项说明
        // 增量通道在工作（与上面的关键帧请求同为弱化小字）。0/s 时不占版面。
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

/// 会话模式的中文说明。用户被要求交出的是键鼠控制权，故把「要什么权限」写清楚，
/// 「仅观看」与「完全控制」是性质不同的请求，不能只显示一个英文枚举名。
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
        egui::Vec2::new(ui.available_width(), 4.0),
        egui::Sense::hover(),
    );
    let radius = egui::CornerRadius::same(2);
    ui.painter().rect_filled(rect, radius, track);
    let width = rect.width() * fraction.clamp(0.0, 1.0);
    if width > 0.5 {
        let fill = egui::Rect::from_min_size(rect.min, egui::Vec2::new(width, rect.height()));
        ui.painter().rect_filled(fill, radius, color);
    }
}

/// 待确认的远程接入弹窗（安全提示，**必须在所有 Tab 之上**）。
///
/// 由 `GuiApp` 每帧调用（与 [`controlled_banner`] 同理）：请求到达时用户可能正在任何页面、
/// 窗口甚至已隐藏到托盘，安全提示绝不能只在「远程」Tab 可见。
///
/// 只展示 [`rust_tunnel_remote::PendingApproval`] 携带的字段——其中**不含**握手 token。
/// 倒计时随 `GuiApp::update` 的 `request_repaint_after` 自然刷新，无需额外唤醒。
///
/// `remember` 是「本次运行内不再询问该对端」的勾选态，由 `GuiApp` 持有（独立窗口后视图不再适合
/// 承载它——弹窗每帧都要可写，而视图已被共享给子窗口回调）。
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

    egui::Modal::new(egui::Id::new("remote_approval")).show(ctx, |ui| {
        let p = palette(ui.style());
        ui.set_width(400.0);
        // 右上角关闭与「拒绝」同义：安全提示弹窗的默认必须是**不放行**。
        if widgets::modal_title(ui, "远程接入请求") {
            manager.reject_pending(None);
            return;
        }
        ui.add_space(6.0);

        // 请求方主卡：谁、要什么权限、还剩多久，三件事一屏可辨。
        egui::Frame::new()
            .fill(p.surface_raised)
            .stroke(egui::Stroke::new(1.0_f32, p.stroke))
            .corner_radius(egui::CornerRadius::same(12))
            .inner_margin(egui::Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::Vec2::splat(44.0), egui::Sense::hover());
                    ui.painter()
                        .rect_filled(rect, egui::CornerRadius::same(12), p.accent_dim);
                    icons::paint(
                        ui.painter(),
                        egui::Rect::from_center_size(rect.center(), egui::Vec2::splat(22.0)),
                        Icon::Monitor,
                        p.accent,
                        1.6,
                    );
                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(format!("「{}」请求接入本机", pending.from_name))
                                .font(icons::heading_font(16.0))
                                .color(p.text),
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
                        if urgent { p.err } else { p.text_weak },
                    );
                    ui.label(
                        RichText::new(format!("{remaining} 秒后自动拒绝"))
                            .size(12.0)
                            .color(if urgent { p.err } else { p.text_weak }),
                    );
                });
                ui.add_space(5.0);
                countdown_bar(
                    ui,
                    remaining_fraction(pending.deadline_ms),
                    accent,
                    p.surface_alt,
                );
            });

        ui.add_space(10.0);
        // 三种模式的风险各不相同，都要写明白——「仅文件传输」听起来无害，实际是读共享目录
        // 全文并写入其中；「仅观看」也不等于没风险（对方能看到你的屏幕）。批准是知情同意，
        // 不能只显示一个英文枚举名让用户猜。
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
                 已信任的对端」中移除。请只信任你自己的设备。",
            )
            .size(12.0)
            .color(p.text_weak),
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

/// 在线客户端卡片：搜索、收藏 / 最近排序、可被远程控制的客户端列表 + 一键连接。
fn show_peers(
    ui: &mut Ui,
    state: &RemoteUiState,
    manager: &Arc<RemoteManager>,
    sessions: &Arc<SessionViews>,
    page: &mut RemotePage,
    highlights: PeerHighlights<'_>,
    actions: &mut RemoteTabActions,
) {
    widgets::card(ui, |ui| {
        ui.horizontal(|ui| {
            widgets::inline_title(ui, Icon::Monitor, "在线客户端");
            let count = state.peers.len().to_string();
            widgets::badge(ui, count.as_str(), Tone::Neutral, None);
        });
        ui.add_space(8.0);
        // 搜索框：按展示名 / 客户端名 / 平台过滤（大小写不敏感）；无匹配时显示空状态。
        ui.horizontal(|ui| {
            widgets::search_field(ui, &mut page.search, "搜索设备（名称 / 客户端名 / 平台）");
            if !page.search.is_empty()
                && widgets::button(ui, "清除", None, ButtonKind::Subtle).clicked()
            {
                page.search.clear();
            }
        });
        ui.add_space(8.0);
        // 控制中的会话摘要直接画在列表上方（同一张卡）：用户切到这个 Tab 时，先看到
        // 「我正在控制谁」，再看到还能连接哪些设备。会话结束后同一位置给出结束原因。
        if let Some(active) = state
            .active
            .as_ref()
            .filter(|active| active.role == SessionRole::Controller)
        {
            session_body(ui, sessions, manager, state, active);
            ui.add_space(8.0);
            widgets::divider(ui);
            ui.add_space(8.0);
        } else if !state
            .sessions
            .iter()
            .any(|summary| summary.role == SessionRole::Controller)
        {
            // 没有任何控制端会话在跑：若引擎留了最近一次会话结束事件，在原地给出原因。
            if let Some((_, end)) = state.session_end.as_ref() {
                widgets::info_bar(ui, Tone::Warn, Some("会话已结束"), end.reason.as_str());
                ui.add_space(8.0);
            }
        }
        if !state.capability {
            widgets::empty_state(
                ui,
                Icon::Server,
                "服务端未启用远程控制",
                "启用后会在这里列出可连接的在线客户端。",
            );
            return;
        }
        if state.peers.is_empty() {
            widgets::empty_state(
                ui,
                Icon::Monitor,
                "暂无开启被控的在线客户端",
                "对端需要打开「允许被远程控制」并连接到同一服务端。",
            );
            return;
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
            return;
        }
        for (idx, peer) in visible.iter().enumerate() {
            if idx > 0 {
                ui.add_space(4.0);
            }
            let is_favorite = highlights
                .favorites
                .iter()
                .any(|name| name == &peer.client_name);
            peer_row(
                ui,
                peer,
                sessions,
                manager,
                &state.sessions,
                is_favorite,
                actions,
            );
        }
    });
    ui.add_space(10.0);
}

/// 单个在线客户端行：浅抬升面卡片（图标砖 + 显示名 + 平台/屏数 + 收藏星标），右侧按钮按
/// 「该客户端当前是否已有控制器会话」二选一：
///
/// - **已有会话**（多开后同一对端可同时有多条，这里只认最早一条做展示）：状态点 + 状态标签
///   + 「切换」（切焦点并前置它自己的会话窗口）+「断开」（`abort_session`，只断这一条）；
/// - **没有会话**：原「连接 / 仅观看 / 文件」三按钮，点任一个发新的连接请求（多开语义：**不**
///   中止已有会话）。
#[expect(
    clippy::too_many_lines,
    reason = "一行里同时有图标砖、文本列、已连接时的状态+切换/断开、未连接时的三种连接按钮与星标；按条件拆分会重复传参"
)]
fn peer_row(
    ui: &mut Ui,
    peer: &RemotePeerInfo,
    sessions: &Arc<SessionViews>,
    manager: &Arc<RemoteManager>,
    session_list: &[SessionSummary],
    is_favorite: bool,
    actions: &mut RemoteTabActions,
) {
    let p = palette(ui.style());
    let existing = session_list.iter().find(|summary| {
        summary.role == SessionRole::Controller && summary.peer_client == peer.client_name
    });
    egui::Frame::new()
        .fill(p.surface_raised)
        .stroke(egui::Stroke::new(1.0_f32, p.stroke))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let (rect, _) =
                    ui.allocate_exact_size(egui::Vec2::splat(34.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(rect, egui::CornerRadius::same(9), p.accent_dim);
                icons::paint(
                    ui.painter(),
                    egui::Rect::from_center_size(rect.center(), egui::Vec2::splat(18.0)),
                    Icon::Monitor,
                    p.accent,
                    1.6,
                );
                ui.add_space(4.0);

                // 文本列给固定宽度：`ui.vertical` 在水平布局里会吃掉全部剩余宽度，
                // 不先算好宽度右侧按钮会被挤出卡片。三个紧凑按钮 + 星标约占 240px。
                let text_w = (ui.available_width() - 244.0).max(72.0);
                ui.allocate_ui_with_layout(
                    egui::Vec2::new(text_w, 36.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(text_w);
                        ui.label(
                            RichText::new(peer.display_name.as_str())
                                .font(icons::heading_font(14.5))
                                .color(p.text),
                        );
                        ui.add_space(1.0);
                        ui.label(RichText::new(peer_meta(peer)).size(11.5).color(p.text_weak));
                    },
                );

                widgets::right_row(ui, |ui| {
                    // 按钮做紧凑布局（高 28、字号 12.5、间距 4），避免窄窗口下被挤出卡片。
                    ui.spacing_mut().item_spacing.x = 4.0;
                    // 右对齐布局里先加的在最右。
                    if let Some(session) = existing {
                        if widgets::button_sized(ui, "切换", None, ButtonKind::Primary, 28.0, 12.5)
                            .on_hover_text("切到该会话并前置它的远程窗口")
                            .clicked()
                        {
                            sessions.activate(
                                ui.ctx(),
                                manager,
                                &session.session_id,
                                SessionRole::Controller,
                            );
                        }
                        if widgets::button_sized(
                            ui,
                            "断开",
                            None,
                            ButtonKind::Secondary,
                            28.0,
                            12.5,
                        )
                        .on_hover_text("只结束这条会话，不影响其它连接")
                        .clicked()
                        {
                            manager.abort_session(&session.session_id);
                        }
                        // 状态点 + 状态文案（在按钮左侧）：一眼看出这条会话是协商中还是已连接。
                        let (dot_rect, _) =
                            ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                        ui.painter().circle_filled(
                            dot_rect.center(),
                            3.4,
                            session_dot_color(session, &p),
                        );
                        ui.label(
                            RichText::new(state_label(session.state))
                                .size(11.5)
                                .color(p.text_weak),
                        );
                    } else {
                        // 「连接」在右、往左依次是「仅观看」「文件」、星标。
                        if widgets::button_sized(ui, "连接", None, ButtonKind::Primary, 28.0, 12.5)
                            .clicked()
                        {
                            connect(sessions, manager, &peer.client_name, RemoteMode::Control);
                            actions.connected_peer = Some(peer.client_name.clone());
                        }
                        if widgets::button_sized(
                            ui,
                            "仅观看",
                            None,
                            ButtonKind::Secondary,
                            28.0,
                            12.5,
                        )
                        .clicked()
                        {
                            connect(sessions, manager, &peer.client_name, RemoteMode::ViewOnly);
                            actions.connected_peer = Some(peer.client_name.clone());
                        }
                        if widgets::button_sized(
                            ui,
                            "文件",
                            None,
                            ButtonKind::Secondary,
                            28.0,
                            12.5,
                        )
                        .on_hover_text("仅传输文件，不传输画面")
                        .clicked()
                        {
                            connect(
                                sessions,
                                manager,
                                &peer.client_name,
                                RemoteMode::FileTransfer,
                            );
                            actions.connected_peer = Some(peer.client_name.clone());
                        }
                    }
                    let star_color = if is_favorite { p.warn } else { p.text_weak };
                    let tip = if is_favorite {
                        "取消收藏"
                    } else {
                        "收藏"
                    };
                    if widgets::icon_button_colored(ui, Icon::Star, tip, Some(star_color)).clicked()
                    {
                        actions.toggle_favorite = Some(peer.client_name.clone());
                    }
                });
            });
        });
}

/// 客户端副信息行：平台 · 显示器数。
fn peer_meta(peer: &RemotePeerInfo) -> String {
    let mut parts = vec![format!("平台 {}", platform_label(&peer.platform))];
    parts.push(format!("{} 个显示器", peer.displays));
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
    //! 在线客户端列表的纯逻辑单测（搜索过滤与收藏 / 最近排序）。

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
        assert!(visible_peers(&peers, "nonexistent", &[], &[]).is_empty());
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
