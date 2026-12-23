//! 设置页（v2 · 02 §2）：页头 + 纸面内子导航（200）+ 表单列（`min(A−224, 720)`，左对齐）。
//!
//! 五个分类把**不同后果**的设置分开：通用（偏好 + 只读信息）、连接（改了会重连）、远程
//! （本机被控操作态 + 影响下一次会话的编码策略）、无人值守（安装 SYSTEM 服务）、更新（替换本机 exe）。
//! 每分类独立滚动记忆（`id_salt(("settings_page", label))`），切分类不回顶。
//!
//! 两档响应式（02 §2.1）：可用宽 A ≥ 660 双栏（子导航 200 + gap 24 + 表单）；A < 660 子导航
//! 变顶部 `Underline` 页签（5 项、溢出横滚，无图标栏/分段）。设置行在行宽 < 520 时由左右
//! 改为上下堆叠（`widgets::settings_row`）。

use std::sync::Arc;

use egui::{CornerRadius, Pos2, Rect, Response, RichText, Sense, Ui, Vec2};
use rust_tunnel_client::ClientConfig;
use rust_tunnel_remote::{ApprovalPolicy, RemoteManager};

use super::icons::{self, Icon};
use super::theme::{self, palette};
use super::widgets::{self, ButtonKind, Tone};
use crate::prefs::{AccentSource, GuiPrefs, ThemePref};
use crate::service_ui::{
    host_config_advisory, host_config_path_display, host_config_presence, owner_label,
    presence_label, start_blocked_reason, HostSeed, ServiceOp, ServiceOps, SERVICE_SUPPORTED,
};
use crate::service_watch::ServicePresence;
use crate::{app::AppState, config_store};

/// 双栏布局的可用宽下限（02 §2.1：A ≥ 660）。
const TWO_COLUMN_MIN: f32 = 660.0;
/// 子导航宽（02 §0.2：`NAV_W = 200`）。
const SUBNAV_W: f32 = 200.0;
/// 子导航与表单列的间距。
const SUBNAV_GAP: f32 = 24.0;
/// 双栏布局占用（子导航 + gap = 224）。
const TWO_COLUMN_OVERHEAD: f32 = SUBNAV_W + SUBNAV_GAP;
/// 双栏表单列封顶宽（02 §0.2：`FORM_MAX_W = 720`）。
const FORM_MAX_W: f32 = 720.0;
/// 双栏表单列下限（窄档也不把表单压到 360 以下）。
const FORM_MIN_W: f32 = 360.0;
/// 表单列内组卡间距（02 §2.1：28）。
const CARD_GAP: f32 = 28.0;

/// 设置页响应式档位（02 §2.1 / §8.2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsLayout {
    /// A ≥ 660：左侧子导航 200 + gap 24 + 表单列 `min(A−224, 720)` 左对齐。
    TwoColumn,
    /// A < 660：顶部 Underline 页签（高 38，5 项，溢出横滚）。
    TopTabs,
}

impl SettingsLayout {
    /// 可用宽 `avail`（= 纸面宽 − 左右 padding 64）对应的档位。
    #[must_use]
    pub fn of(avail: f32) -> Self {
        if avail >= TWO_COLUMN_MIN {
            Self::TwoColumn
        } else {
            Self::TopTabs
        }
    }
}

/// 双栏右表单列宽：`min(A − 224, 720)`，下限 360（02 §8.2）。
#[must_use]
pub fn form_width(avail: f32) -> f32 {
    (avail - TWO_COLUMN_OVERHEAD).clamp(FORM_MIN_W, FORM_MAX_W)
}

/// 设置页的分类（子导航 / 顶部页签顺序）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsPage {
    /// 通用：外观（主题 / 强调色来源）与关于（版本 / 服务端地址 / 配置文件路径）。
    General,
    /// 连接：服务器地址 / 客户端名 / token 与传输安全。
    #[default]
    Connection,
    /// 远程控制：控制端编码偏好 + 被控端允许的上限（编码 / 连接 / 音频 / 诊断）。
    Remote,
    /// 无人值守被控端（Windows 服务）。
    Service,
    /// 客户端自更新。
    Update,
}

impl SettingsPage {
    /// 全部分类（顺序即子导航 / 顶部页签的顺序）。
    pub const ALL: [Self; 5] = [
        Self::General,
        Self::Connection,
        Self::Remote,
        Self::Service,
        Self::Update,
    ];

    /// 分类标签。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::General => "通用",
            Self::Connection => "连接",
            Self::Remote => "远程",
            Self::Service => "无人值守",
            Self::Update => "更新",
        }
    }

    /// 右列顶部的一行副标题（分类副标题，02 §2.1）。
    #[must_use]
    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::General => "外观与关于：主题、强调色来源、版本与路径",
            Self::Connection => "服务器地址、客户端身份与传输安全",
            Self::Remote => "本机被控、编码偏好与接入策略",
            Self::Service => "LocalSystem 服务 · 覆盖登录界面与提权窗口",
            Self::Update => "客户端自更新",
        }
    }

    /// 子导航图标。
    #[must_use]
    pub const fn icon(self) -> Icon {
        match self {
            Self::General => Icon::Info,
            Self::Connection => Icon::Server,
            Self::Remote => Icon::Monitor,
            Self::Service => Icon::Shield,
            Self::Update => Icon::Refresh,
        }
    }
}

/// 需要 `main` 代为执行的界面级动作（设置页自己不碰主题与全局样式）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsNav {
    /// 主题或强调色变了：重算全局样式（`apply_theme` + `apply_global_style`）。
    Restyle,
}

/// 设置页一帧的副作用。
#[derive(Default)]
pub struct SettingsOutcome {
    /// 偏好有变化（调用方负责 [`crate::prefs::save`]）。
    pub prefs_changed: bool,
    /// 更新动作（下载 / 跳过 / 清除错误…）。
    pub update_action: Option<crate::ui::update::UpdateAction>,
    /// 界面级动作（重算样式）。
    pub nav: Option<SettingsNav>,
    /// 本机被控（设置 › 远程 顶部卡片）的操作态动作：由 `main` 同步引擎 / 托盘并落盘。
    pub local_control: super::remote::LocalControlActions,
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "设置面板布尔开关组，拆为 enum 反而割裂布局"
)]
#[derive(Debug, Clone)]
pub struct SettingsState {
    pub server: String,
    pub name: String,
    pub password: String,
    pub save_to_keyring: bool,
    pub tls: bool,
    pub tls_insecure: bool,
    pub enable_agent: bool,
    pub status_msg: Option<String>,
    pub remember_password: bool,
}

impl Default for SettingsState {
    fn default() -> Self {
        Self {
            server: String::new(),
            name: String::new(),
            password: String::new(),
            save_to_keyring: true,
            tls: true,
            tls_insecure: true,
            enable_agent: false,
            status_msg: None,
            // 默认掩码显示密码（勾选"显示密码"才明文），防肩窥。
            remember_password: false,
        }
    }
}

impl SettingsState {
    #[must_use]
    pub fn from_config(cfg: &ClientConfig) -> Self {
        Self {
            server: cfg.server.clone(),
            name: cfg.name.clone().unwrap_or_default(),
            password: cfg.password.clone(),
            save_to_keyring: false,
            tls: cfg.tls,
            tls_insecure: cfg.tls_insecure,
            enable_agent: cfg.enable_agent,
            status_msg: None,
            remember_password: false,
        }
    }

    fn to_config(&self, prev: Option<&ClientConfig>) -> ClientConfig {
        let mut cfg = prev.cloned().unwrap_or_default();
        cfg.server.clone_from(&self.server);
        cfg.name = if self.name.is_empty() {
            None
        } else {
            Some(self.name.clone())
        };
        cfg.password.clone_from(&self.password);
        cfg.tls = self.tls;
        cfg.tls_insecure = self.tls_insecure;
        cfg.enable_agent = self.enable_agent;
        cfg
    }
}

/// 设置页入口：页头 + 两档响应式布局（子导航 + 表单滚动区）。
///
/// 返回 [`SettingsOutcome`]：调用方负责在 `prefs_changed` 为真时 [`crate::prefs::save`]、
/// 执行 `update_action`，并在 `nav` 非空时重算样式。
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "设置页是各子系统的汇合点（配置 / 偏好 / 远程引擎 / 服务 / 更新）；包一层结构体只是把同一份借用搬个位置"
)]
pub fn show(
    ui: &mut Ui,
    page: &mut SettingsPage,
    state: &mut SettingsState,
    app_state: &Arc<AppState>,
    prefs: &mut GuiPrefs,
    manager: Option<&Arc<RemoteManager>>,
    service: &mut ServiceOps,
    update: &crate::update::UpdateBridge,
) -> SettingsOutcome {
    let mut outcome = SettingsOutcome::default();

    // 页头不放服务端地址（单一信息源在 通用›关于，02 §7.1）。
    widgets::page_header(ui, "设置", "客户端、远程编码与无人值守", |_ui| {});

    let avail = ui.available_width();
    match SettingsLayout::of(avail) {
        SettingsLayout::TwoColumn => {
            let form_w = form_width(avail);
            let avail_h = ui.available_height();
            ui.horizontal_top(|ui| {
                // 固定 200 + 24 + 676 = 900 = A：不叠默认 item_spacing（否则右侧表单会越界 8px）。
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.allocate_ui_with_layout(
                    Vec2::new(SUBNAV_W, avail_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| subnav_list(ui, page),
                );
                ui.add_space(SUBNAV_GAP);
                ui.allocate_ui_with_layout(
                    Vec2::new(form_w, avail_h),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        subtitle_row(ui, *page);
                        scroll_content(
                            ui,
                            page,
                            state,
                            app_state,
                            prefs,
                            manager,
                            service,
                            update,
                            &mut outcome,
                        );
                    },
                );
            });
        }
        SettingsLayout::TopTabs => {
            let options: Vec<_> = SettingsPage::ALL
                .iter()
                .map(|item| (*item, item.label()))
                .collect();
            if let Some(next) = widgets::underline_tabs(ui, "settings_top_tabs", *page, &options) {
                *page = next;
            }
            ui.add_space(12.0);
            subtitle_row(ui, *page);
            scroll_content(
                ui,
                page,
                state,
                app_state,
                prefs,
                manager,
                service,
                update,
                &mut outcome,
            );
        }
    }

    outcome
}

/// 右列顶部的分类副标题（13 `text_2`，下 16，02 §2.1）。
fn subtitle_row(ui: &mut Ui, page: SettingsPage) {
    let p = palette(ui.style());
    ui.label(
        RichText::new(page.subtitle())
            .font(theme::font_body_s())
            .color(p.text_2),
    );
    ui.add_space(16.0);
}

/// 右列滚动内容（每个分类各自记住滚动位置：`id_salt` 带分类标签）。
#[expect(
    clippy::too_many_arguments,
    reason = "内容分派要把设置页的全部上下文原样交给五个子页；包结构体只是换个写法"
)]
fn scroll_content(
    ui: &mut Ui,
    page: &mut SettingsPage,
    state: &mut SettingsState,
    app_state: &Arc<AppState>,
    prefs: &mut GuiPrefs,
    manager: Option<&Arc<RemoteManager>>,
    service: &mut ServiceOps,
    update: &crate::update::UpdateBridge,
    outcome: &mut SettingsOutcome,
) {
    widgets::scroll_area(ui, ("settings_page", page.label()), |ui| {
        ui.add_space(2.0);
        match *page {
            SettingsPage::General => {
                general_page(ui, app_state, prefs, outcome);
            }
            SettingsPage::Connection => connection_page(ui, state, app_state),
            SettingsPage::Remote => {
                let changed =
                    remote_page(ui, prefs, manager, app_state, &mut outcome.local_control);
                outcome.prefs_changed |= changed;
            }
            SettingsPage::Service => service_page(ui, prefs, app_state, service),
            SettingsPage::Update => {
                let (changed, picked) = crate::ui::update::settings_section(ui, update, prefs);
                outcome.prefs_changed |= changed;
                outcome.update_action = picked;
            }
        }
        ui.add_space(8.0);
    });
}

/// 纸面内子导航（两档：宽窗 = 左侧 200 列；窄窗用 [`widgets::underline_tabs`]）。
fn subnav_list(ui: &mut Ui, page: &mut SettingsPage) {
    for (idx, item) in SettingsPage::ALL.iter().enumerate() {
        if idx > 0 {
            ui.add_space(4.0);
        }
        if category_item(ui, *item, *page == *item).clicked() {
            *page = *item;
        }
    }
}

/// 子导航单项（02 §2.1）：高 34、r10；图标 18 + 文字 13.5；选中 = `surface_2` 底 +
/// 2px×18 `accent` 竖条 + `accent` 图标 + `text_1`；悬停 `hover` 底 + `text_1`。
fn category_item(ui: &mut Ui, item: SettingsPage, selected: bool) -> Response {
    let p = palette(ui.style());
    let width = ui.available_width().max(80.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 34.0), Sense::click());
    let corner = CornerRadius::same(theme::R_MD);
    if selected {
        ui.painter().rect_filled(rect, corner, p.surface_2);
        let bar = Rect::from_min_size(
            Pos2::new(rect.left() + 6.0, rect.center().y - 9.0),
            Vec2::new(2.0, 18.0),
        );
        ui.painter()
            .rect_filled(bar, CornerRadius::same(1), p.accent);
    } else if resp.hovered() {
        ui.painter().rect_filled(rect, corner, p.hover);
    }
    let icon_color = if selected {
        p.accent
    } else if resp.hovered() {
        p.text_1
    } else {
        p.text_2
    };
    icons::paint(
        ui.painter(),
        Rect::from_min_size(
            Pos2::new(rect.left() + 18.0, rect.center().y - 9.0),
            Vec2::splat(18.0),
        ),
        item.icon(),
        icon_color,
        1.6,
    );
    let text_color = if selected || resp.hovered() {
        p.text_1
    } else {
        p.text_2
    };
    ui.painter().text(
        Pos2::new(rect.left() + 46.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        item.label(),
        theme::font_label(),
        text_color,
    );
    if resp.has_focus() {
        widgets::paint_focus_ring(ui.painter(), rect, theme::R_MD, &p);
    }
    if resp.hovered() {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// 分组卡内的行间分隔线（v2 §2.1：满宽，从卡片左缘画到右缘）。
fn row_divider(ui: &mut Ui) {
    widgets::divider(ui);
}

/// 分组卡内需要水平内边距的内容块（卡 padding 20）。
fn padded<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(20, 12))
        .show(ui, add)
        .inner
}

/// 卡片底部的说明文字（v2 §2.7：12 `text_3`）——只用于「生效时机」这类非必要信息。
fn card_caption(ui: &mut Ui, text: &str) {
    let p = palette(ui.style());
    egui::Frame::new()
        .inner_margin(egui::Margin {
            left: 20,
            right: 20,
            top: 4,
            bottom: 8,
        })
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(text)
                        .font(theme::font_caption())
                        .color(p.text_3),
                )
                .wrap(),
            );
        });
}

/// 只读值（设置行右列，13 `text_1`，省宽截断）。
fn value_label(ui: &mut Ui, value: &str) {
    let p = palette(ui.style());
    ui.add(
        egui::Label::new(
            RichText::new(value)
                .font(theme::font_body_s())
                .color(p.text_1),
        )
        .truncate(),
    );
}

/// 「通用」页（02 §2.2）：外观（主题 / 强调色）+ 关于（版本 / 服务端地址 / 配置文件路径）。
///
/// 主题与强调色在这里是**显式选择**（标题栏按钮是快切循环）；改完由 `main` 统一
/// `apply_theme` + `apply_global_style` 并落盘。
fn general_page(
    ui: &mut Ui,
    app_state: &Arc<AppState>,
    prefs: &mut GuiPrefs,
    outcome: &mut SettingsOutcome,
) {
    widgets::settings_group_card(ui, Some(Icon::Info), "外观", None, |ui| {
        widgets::settings_row(
            ui,
            "主题",
            Some("界面配色；『跟随系统』随 Windows / macOS 的深浅色切换"),
            |ui| {
                let options = [
                    (ThemePref::System, ThemePref::System.label()),
                    (ThemePref::Light, ThemePref::Light.label()),
                    (ThemePref::Dark, ThemePref::Dark.label()),
                ];
                if let Some(next) = widgets::segmented(ui, prefs.theme, &options) {
                    prefs.theme = next;
                    outcome.prefs_changed = true;
                    outcome.nav = Some(SettingsNav::Restyle);
                }
            },
        );
        row_divider(ui);
        widgets::settings_row(ui, "强调色来源", None, |ui| {
            let options: Vec<_> = AccentSource::ALL
                .iter()
                .map(|source| (*source, source.label()))
                .collect();
            if let Some(next) = widgets::segmented(ui, prefs.accent_source, &options) {
                prefs.accent_source = next;
                outcome.prefs_changed = true;
                outcome.nav = Some(SettingsNav::Restyle);
            }
        });
        card_caption(
            ui,
            "强调色只影响界面元素（主按钮 / 选中态 / 焦点环），不影响托盘图标与远程画面。",
        );
        card_caption(ui, "改动立即生效并自动保存");
    });
    ui.add_space(CARD_GAP);

    let server = app_state
        .config_snapshot()
        .map(|cfg| cfg.server)
        .filter(|server| !server.trim().is_empty())
        .unwrap_or_else(|| "未配置".to_owned());
    widgets::settings_group_card(ui, Some(Icon::Info), "关于", None, |ui| {
        widgets::settings_row(ui, "版本", None, |ui| {
            value_label(ui, env!("CARGO_PKG_VERSION"));
        });
        row_divider(ui);
        widgets::settings_row(ui, "服务端地址", None, |ui| {
            value_label(ui, &server);
        });
        row_divider(ui);
        widgets::settings_row(ui, "配置文件路径", None, |ui| {
            let path = config_store::default_path().display().to_string();
            let color = palette(ui.style()).text_1;
            ui.add(
                egui::Label::new(RichText::new(path).font(theme::font_num_s()).color(color)).wrap(),
            );
        });
    });
    ui.add_space(CARD_GAP);
}

/// 「连接」组（02 §2.3）：服务器身份与传输安全。
#[expect(
    clippy::too_many_lines,
    reason = "连接表单：三段输入 + 五个开关 + 逐字保留的保存流程，拆开会让「保存做了什么」散成几处"
)]
fn connection_page(ui: &mut Ui, state: &mut SettingsState, app_state: &Arc<AppState>) {
    let p = palette(ui.style());
    widgets::settings_group_card(ui, Some(Icon::Server), "服务器连接", None, |ui| {
        widgets::settings_row(ui, "服务器地址", None, |ui| {
            let w = ui.available_width();
            widgets::text_field(ui, &mut state.server, "", w);
        });
        row_divider(ui);
        widgets::settings_row(ui, "客户端名", None, |ui| {
            let w = ui.available_width();
            widgets::text_field(ui, &mut state.name, "", w);
        });
        row_divider(ui);
        widgets::settings_row(ui, "密码 / Token", None, |ui| {
            let w = ui.available_width();
            widgets::password_field(ui, &mut state.password, "", w, !state.remember_password);
        });
        row_divider(ui);
        widgets::switch_row(
            ui,
            "显示密码",
            Some("在界面上明文显示密码 / Token"),
            &mut state.remember_password,
        );
        row_divider(ui);
        widgets::switch_row(
            ui,
            "存入系统钥匙串",
            Some("密码交给系统钥匙串保管，配置文件里不再留明文"),
            &mut state.save_to_keyring,
        );
        row_divider(ui);
        widgets::switch_row(
            ui,
            "启用 TLS",
            Some("控制通道使用 TLS 加密（服务端为自签证书）"),
            &mut state.tls,
        );
        row_divider(ui);
        widgets::switch_row(
            ui,
            "跳过证书校验 (TOFU)",
            Some("首次连接即信任服务端证书；仅在服务端证书自签且无固定指纹时开启"),
            &mut state.tls_insecure,
        );
        row_divider(ui);
        widgets::switch_row(
            ui,
            "启用 Agent 执行器（远程命令/文件操作）",
            None,
            &mut state.enable_agent,
        );
        row_divider(ui);

        // 底部动作行：保存按钮 + 禁用提示 + 保存结果 inline InfoBar + 防错 caption。
        padded(ui, |ui| {
            let can_save = !state.server.trim().is_empty() && !state.password.trim().is_empty();
            // 禁用态由按钮自带外观表达（`disabled` 字色 + 中性底），**不降整体 opacity**。
            let save = ui
                .add_enabled_ui(can_save, |ui| widgets::primary_button(ui, "保存并重连"))
                .inner;
            if save.clicked() {
                let current = app_state.config_snapshot();
                let cfg = state.to_config(current.as_ref());
                if cfg.server.trim().is_empty() || cfg.password.trim().is_empty() {
                    state.status_msg = Some("服务器与密码必填".to_string());
                } else {
                    // 先写钥匙串：成功则落盘 TOML 不含明文密码（加载时自动回填）；
                    // 失败则明文落盘并显式告警。内存态始终保留真实密码供重连。
                    let mut disk_cfg = cfg.clone();
                    let mut keyring_stored = false;
                    let mut warn_msg: Option<String> = None;
                    let cname = cfg.name.as_deref().unwrap_or("").to_string();
                    if state.save_to_keyring {
                        match config_store::write_password_to_keyring(
                            &cfg.server,
                            &cname,
                            &cfg.password,
                        ) {
                            Ok(()) => {
                                keyring_stored = true;
                                disk_cfg.password.clear();
                            }
                            Err(e) => {
                                warn_msg = Some(format!("钥匙串写入失败（密码已明文落盘）: {e}"));
                            }
                        }
                    } else {
                        config_store::delete_password_from_keyring(&cfg.server, &cname);
                    }
                    match config_store::save_to_default_path(&disk_cfg) {
                        Ok(()) => {
                            let base = if let Some(w) = warn_msg {
                                format!("{w}，正在重连…")
                            } else if keyring_stored {
                                "已保存（密码存于钥匙串），正在重连…".to_string()
                            } else {
                                "已保存，正在重连…".to_string()
                            };
                            state.status_msg = Some(base);
                            // 更新内存态并触发控制链路重载（无需重启）
                            app_state.set_config(Some(cfg));
                            app_state
                                .reconnect_requested
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        Err(e) => state.status_msg = Some(format!("保存失败: {e}")),
                    }
                }
            }
            if !can_save {
                ui.label(
                    RichText::new("请填写服务器与密码后保存")
                        .font(theme::font_caption())
                        .color(p.text_2),
                );
            }
            if let Some(msg) = state.status_msg.clone() {
                ui.add_space(4.0);
                widgets::info_bar(ui, status_tone(&msg), None, &msg);
            }
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(
                    RichText::new("改动仅在点「保存并重连」后生效")
                        .font(theme::font_caption())
                        .color(p.text_3),
                )
                .wrap(),
            );
        });
    });
    ui.add_space(CARD_GAP);
}

/// 保存结果的语义色调：成功绿、失败红、钥匙串降级这类「成功但有代价」用警告色。
fn status_tone(message: &str) -> Tone {
    if message.contains("失败") {
        if message.contains("正在重连") {
            Tone::Warn
        } else {
            Tone::Err
        }
    } else if message.contains("必填") {
        Tone::Err
    } else {
        Tone::Ok
    }
}

/// 「远程」组（6 张卡）：本机被控（操作态，从「远程」页迁入）+ 控制端编码偏好、被控端策略、
/// 连接路径、音频与诊断。返回偏好是否变化（调用方负责落盘）。
///
/// 「本机被控」放第一张：它管「别的设备能不能连进来」，是被控侧最常改的开关；其余五张是
/// 控制端/被控端的偏好。操作态动作（允许被控 / 接入确认 / 自动锁屏 / 权限后重启）写进
/// `local_actions`，由 `main` 应用并同步引擎与托盘（不改 `changed`——那条路只负责 `prefs::save`）。
///
/// 所有编码偏好只影响**下一次**会话（引擎在会话建立时读取；运行中的会话不重建编码器）。
#[expect(
    clippy::too_many_lines,
    reason = "六组开关共用同一个 changed 标志与 tracing 风格；拆成六个函数只会把参数列表拉长"
)]
fn remote_page(
    ui: &mut Ui,
    prefs: &mut GuiPrefs,
    manager: Option<&Arc<RemoteManager>>,
    app_state: &Arc<AppState>,
    local_actions: &mut super::remote::LocalControlActions,
) -> bool {
    let mut changed = false;

    // ── 本机被控（操作态；原「远程」页同名区块，2026-12-24 迁入设置） ─────────
    if let Some(manager) = manager {
        if super::remote::local_control_notices(ui, app_state, local_actions) {
            ui.add_space(8.0);
        }
        let state = manager.snapshot();
        widgets::settings_group_card(
            ui,
            Some(Icon::Shield),
            "本机被控",
            Some("其他设备远程控制这台电脑：接入总开关、确认方式、自动锁屏与信任名单"),
            |ui| {
                super::remote::local_control_rows(ui, &state, manager, local_actions);
            },
        );
    } else {
        // 引擎未就绪（启动中 / 远程不可用）：不画半套开关，明说现状。
        widgets::settings_group_card(
            ui,
            Some(Icon::Shield),
            "本机被控",
            Some("其他设备远程控制这台电脑：接入总开关、确认方式、自动锁屏与信任名单"),
            |ui| {
                padded(ui, |ui| {
                    let p = palette(ui.style());
                    ui.label(
                        RichText::new("远程控制引擎尚未就绪，暂时无法读取或修改被控设置。")
                            .font(theme::font_caption())
                            .color(p.text_2),
                    );
                });
            },
        );
    }
    ui.add_space(CARD_GAP);

    // ── 画面与编码（控制端） ──────────────────────────────────────────────
    widgets::settings_group_card(
        ui,
        Some(Icon::Monitor),
        "画面与编码（控制端）",
        Some("本机远程其他设备时向对端请求的编码偏好；运行中修改在下次会话生效"),
        |ui| {
            // 优先 H.265/HEVC：环境变量强制关闭时**仍可拨**，只在副标题尾部追加警告说明
            // （置灰会让用户以为「这个功能坏了」）。
            let mut h265_on = prefs.remote_prefer_h265;
            let env_note = crate::remote::h265_disabled_by_env()
                .then_some("（当前被环境变量 RUST_TUNNEL_DISABLE_H265 强制关闭）");
            if widgets::switch_row_with_note(
                ui,
                "优先 H.265/HEVC",
                Some(
                    "双方硬件都支持时省 25–50% 码率；缺能力自动回退 H.264 → VP9。\
                     RUST_TUNNEL_DISABLE_H265=1 强制关闭，优先于本开关。",
                ),
                env_note,
                &mut h265_on,
            ) {
                prefs.remote_prefer_h265 = h265_on;
                if let Some(manager) = manager {
                    manager.set_controller_prefer_h265(crate::remote::effective_prefer_h265(
                        h265_on,
                        crate::remote::h265_disabled_by_env(),
                    ));
                }
                tracing::info!(
                    "控制端优先 H.265/HEVC：{}",
                    if h265_on { "开" } else { "关" }
                );
                changed = true;
            }
            row_divider(ui);

            // 文字优先（4:4:4）：请求对端用 4:4:4 编码（HEVC 4:4:4 硬件优先，否则 VP9）。
            let mut prefer_444 = prefs.remote_prefer_444;
            if widgets::switch_row(
                ui,
                "文字优先（4:4:4）",
                Some(
                    "请求对端用 4:4:4 编码（HEVC 4:4:4 硬件优先，否则 VP9 软件 4:4:4）。\
                     对端未允许 4:4:4 时自动回退；下次会话生效。",
                ),
                &mut prefer_444,
            ) {
                prefs.remote_prefer_444 = prefer_444;
                if let Some(manager) = manager {
                    manager.set_controller_prefer_444(prefer_444);
                }
                tracing::info!(
                    "控制端文字优先（4:4:4）：{}",
                    if prefer_444 { "开" } else { "关" }
                );
                changed = true;
            }
            card_caption(
                ui,
                "画质档、帧率上限、放大增强、缩放等在会话窗口的控制中心里调；那里的改动会记忆为下次默认。",
            );
            card_caption(ui, "以上编码偏好下次连接生效");
        },
    );
    ui.add_space(CARD_GAP);

    // ── 被控端策略 ────────────────────────────────────────────────────────
    widgets::settings_group_card(
        ui,
        Some(Icon::Shield),
        "被控端策略",
        Some("本机被远程控制时允许对端请求什么"),
        |ui| {
            let mut allow_native = prefs.remote_allow_native_resolution;
            if widgets::switch_row(
                ui,
                "允许对端请求原生分辨率（4K）",
                Some(
                    "仅硬件 H.264/H.265 且控制端显式选择『原生』画质档时生效；\
                     对端只支持 VP9 仍按 1080p。",
                ),
                &mut allow_native,
            ) {
                prefs.remote_allow_native_resolution = allow_native;
                if let Some(manager) = manager {
                    manager.set_allow_native_resolution(allow_native);
                }
                tracing::info!(
                    "允许对端请求原生分辨率（4K）：{}",
                    if allow_native { "开" } else { "关" }
                );
                changed = true;
            }
            row_divider(ui);

            let mut allow_444 = prefs.remote_allow_444;
            if widgets::switch_row(
                ui,
                "允许对端请求 4:4:4（文字优先）",
                Some("关闭后对端的 4:4:4 请求会被忽略并回退 H.265/H.264。"),
                &mut allow_444,
            ) {
                prefs.remote_allow_444 = allow_444;
                if let Some(manager) = manager {
                    manager.set_allow_444(allow_444);
                }
                tracing::info!(
                    "允许对端请求 4:4:4：{}",
                    if allow_444 { "开" } else { "关" }
                );
                changed = true;
            }
            // 操作态开关（允许被控 / 接入确认 / 自动锁屏）就在本页顶部「本机被控」，不再提示跨页。
            card_caption(ui, "以上编码偏好下次连接生效");
        },
    );
    ui.add_space(CARD_GAP);

    // ── 连接路径 ──────────────────────────────────────────────────────────
    widgets::settings_group_card(
        ui,
        Some(Icon::Route),
        "连接路径",
        Some("中继与 P2P 打洞策略（协议 v12 会话内迁移）"),
        |ui| {
            let mut p2p_upgrade = prefs.remote_p2p_upgrade;
            if widgets::switch_row(
                ui,
                "中继会话自动升级到 P2P",
                Some(
                    "中继会话每 30 秒尝试一次 UDP 打洞，成功后无缝换流，画面 / 文件 / 音频\
                     不中断；失败继续留在中继。强制中继或对称 NAT 时不尝试。",
                ),
                &mut p2p_upgrade,
            ) {
                prefs.remote_p2p_upgrade = p2p_upgrade;
                if let Some(manager) = manager {
                    manager.set_punch_migration(p2p_upgrade);
                }
                tracing::info!(
                    "中继会话自动升级 P2P：{}",
                    if p2p_upgrade { "开" } else { "关" }
                );
                changed = true;
            }
            row_divider(ui);

            let mut auto_reconnect = prefs.remote_auto_reconnect;
            if widgets::switch_row(
                ui,
                "断线自动重连",
                Some(
                    "会话因断线（非主动结束）时按退避自动重连；重连需要被控端再次确认接入\
                     （可在接入弹窗勾选「信任该对端」以免以后重复确认）。",
                ),
                &mut auto_reconnect,
            ) {
                prefs.remote_auto_reconnect = auto_reconnect;
                tracing::info!("断线自动重连：{}", if auto_reconnect { "开" } else { "关" });
                changed = true;
            }
            card_caption(ui, "改动立即生效并自动保存");
        },
    );
    ui.add_space(CARD_GAP);

    // ── 音频 ──────────────────────────────────────────────────────────────
    widgets::settings_group_card(
        ui,
        Some(Icon::Speaker),
        "音频",
        Some("被控时向对端转发本机系统声音"),
        |ui| {
            let mut audio_allowed = prefs.remote_audio_allowed;
            if widgets::switch_row(
                ui,
                "允许向对端转发系统声音",
                Some(
                    "只采集默认回放设备（不含麦克风）；接入被批准后才开始采集，控制端可\
                     随时静音。声音与画面共用同一条加密会话流。",
                ),
                &mut audio_allowed,
            ) {
                prefs.remote_audio_allowed = audio_allowed;
                if let Some(manager) = manager {
                    manager.set_audio_allowed(audio_allowed);
                }
                tracing::info!(
                    "允许转发系统声音：{}",
                    if audio_allowed { "开" } else { "关" }
                );
                changed = true;
            }
            card_caption(
                ui,
                "控制端本次会话的『声音』开关与播放音量在会话窗口控制中心里调。",
            );
            card_caption(ui, "改动立即生效并自动保存");
        },
    );
    ui.add_space(CARD_GAP);

    // ── 诊断 ──────────────────────────────────────────────────────────────
    widgets::settings_group_card(
        ui,
        Some(Icon::Gauge),
        "诊断",
        Some("排查卡顿 / 延迟时的分阶段耗时日志"),
        |ui| {
            let mut latency_on = prefs.remote_latency_log;
            let mut latency_frames = prefs.remote_latency_log_frames;
            let mut latency_changed = widgets::switch_row(
                ui,
                "延迟诊断日志（分阶段耗时）",
                Some("在两台机器上分别打开；运行中切换立即生效，无需重启。"),
                &mut latency_on,
            );
            row_divider(ui);
            ui.add_enabled_ui(latency_on, |ui| {
                latency_changed |=
                    widgets::switch_row(ui, "详细：每帧一行（量大）", None, &mut latency_frames);
            });
            padded(ui, |ui| {
                let p = palette(ui.style());
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "日志级别需 ≥ info。GUI 写入 %LOCALAPPDATA%\\rust-tunnel\\latency.log，\
                             无人值守实例写入 %ProgramData%\\rust-tunnel\\instance.log。",
                        )
                        .font(theme::font_caption())
                        .color(p.text_2),
                    )
                    .wrap(),
                );
            });
            if latency_changed {
                prefs.remote_latency_log = latency_on;
                prefs.remote_latency_log_frames = latency_frames;
                let mode = if !latency_on {
                    rust_tunnel_remote::latency::Mode::Off
                } else if latency_frames {
                    rust_tunnel_remote::latency::Mode::Frames
                } else {
                    rust_tunnel_remote::latency::Mode::Summary
                };
                rust_tunnel_remote::latency::set_mode(mode);
                tracing::info!("延迟诊断日志：{mode:?}");
                changed = true;
            }
            card_caption(ui, "改动立即生效并自动保存");
        },
    );
    changed
}

/// 启用无人值守被控端前的**必读风险**（纯文案常量，机械锁见本文件单测）。
///
/// 这不是装饰：这几种后果用户无法从界面上自行推断，而每一条都是**不可逆或难以察觉**的
/// （接入被静默拒掉、本窗口悄悄失去能力、一条本机提权原语、SAS 注入不了、token 要手工写）。
/// 所以它们必须原样出现在按钮旁边，而不是塞进文档等人去翻。
const RISK_NOTES: &str = "\
⚠ 启用前必读

1) 「每次询问（Confirm）」在无人值守下等于拒掉一切：服务实例没有人能点确认弹窗，每个接入请求
   都会在 45 秒后超时被拒（remote 的 APPROVAL_TIMEOUT）。要无人值守可用，只能在 host.toml 里写
   approval = \"Auto\"——注意它对任何对端都自动放行，没有「只放行名单里的对端」这种模式。

2) 服务运行期间本窗口不再承载被控身份（本机被控由服务实例按 host.toml 处理），
   但会以「仅控制端」身份保持在线，仍可远程其他设备；本窗口的接入确认弹窗不再出现。

3) 服务实例以 SYSTEM 完整性注入输入——这正是它能驱动登录界面与 UAC 同意对话框的原因，但同一
   能力也构成一条「管理员 → SYSTEM」的本机提权原语。并且在代码里无法区分「驱动 UAC 同意对话框」
   与「驱动登录界面」：两者都在安全桌面上。

4) SAS（Ctrl+Alt+Del）无法被合成注入，所以别指望完全接管登录流程。

5) host.toml 含服务端全局 token：GUI 的「安装并启用」会用当前客户端配置自动生成它，
   手工安装时仍需运维手工写入；路径见上方「配置文件」。";

/// [`RISK_NOTES`] 的首行标题（信息条把它画成 Fluent 的警告标题）。
const RISK_TITLE: &str = "⚠ 启用前必读";

/// 风险正文：去掉 [`RISK_NOTES`] 首行标题后的原文。
///
/// **常量本身一字未改**（单测的机械锁盯着它），这里只是把首行拆出来给 Fluent 信息条当标题，
/// 避免同一个标题在卡片里显示两遍。
fn risk_body() -> &'static str {
    RISK_NOTES
        .split_once("\n\n")
        .map_or(RISK_NOTES, |(_head, body)| body)
}

/// 「无人值守」组：服务状态、装/卸/启/停与**必读风险**。
///
/// 文案与按钮判定条件一字未改（`RISK_NOTES` / `RISK_TITLE` / `risk_body()` 有单测锁），
/// 这里只把容器换成 `settings_group_card`。
#[allow(
    clippy::too_many_lines,
    reason = "服务一节：状态 + 按钮 + 必读风险，拆散会割裂「看懂后果」这条主线"
)]
fn service_page(
    ui: &mut Ui,
    prefs: &GuiPrefs,
    app_state: &Arc<AppState>,
    service: &mut ServiceOps,
) {
    let p = palette(ui.style());
    if !SERVICE_SUPPORTED {
        // 非 Windows 上这一整套都不成立：没有 Windows 服务、没有安全桌面、没有 UAC。
        widgets::settings_group_card(
            ui,
            Some(Icon::Shield),
            "无人值守被控端（Windows 服务）",
            None,
            |ui| {
                padded(ui, |ui| {
                    ui.label(
                        RichText::new(
                            "此功能仅在 Windows 上可用：它靠一个以 LocalSystem 运行的 Windows 服务，\
                             把被控实例拉进控制台会话，从而覆盖登录界面与提权窗口（如任务管理器）。",
                        )
                        .size(13.0)
                        .color(p.text_2),
                    );
                });
            },
        );
        return;
    }

    let presence = service.presence();
    widgets::settings_group_card(
        ui,
        Some(Icon::Shield),
        "无人值守被控端（Windows 服务）",
        Some("LocalSystem 服务 · 覆盖登录界面与提权窗口"),
        |ui| {
            padded(ui, |ui| {
                // 状态两行压成一行：状态胶囊 + 身份归属 + 配置文件路径放到下一行弱色小字。
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("服务状态").size(12.0).color(p.text_2));
                    ui.label(
                        RichText::new(presence_label(presence))
                            .font(theme::font_body_s())
                            .color(p.text_1),
                    );
                    ui.add_space(10.0);
                    ui.label(RichText::new("客户端身份").size(12.0).color(p.text_2));
                    ui.label(
                        RichText::new(owner_label(app_state.service_owner()))
                            .font(theme::font_body_s())
                            .color(p.text_1),
                    );
                });
                ui.label(
                    RichText::new(format!("配置文件：{}", host_config_path_display()))
                        .font(theme::font_num_s())
                        .color(p.text_2),
                );

                ui.add_space(6.0);
                let busy = service.in_flight();
                // 「安装并启用」需要的当前客户端配置快照。拿不到时退化成老流程（只安装，
                // host.toml 由用户手工写）——不要因为配置没读出来就把安装按钮整个藏掉。
                let seed = app_state
                    .config_snapshot()
                    // 空配置（用户还没填完/没保存）不能生成 host.toml：否则服务起来后
                    // 注册必然失败，而用户看到的是「服务在跑」。
                    .filter(|config| {
                        !config.server.trim().is_empty() && !config.password.is_empty()
                    })
                    .map(|config| {
                        let approval = app_state
                            .remote()
                            .map_or(ApprovalPolicy::Confirm, |manager| manager.approval_policy());
                        let auto_lock = app_state
                            .remote()
                            .is_some_and(|manager| manager.auto_lock_on_disconnect());
                        // 被控端上限是**本机偏好**：装服务时原样带进 host.toml，否则用户在设置里
                        // 关掉它、装完的实例却仍然允许对端请求 4K（或反过来）。
                        let allow_native_resolution = app_state
                            .remote()
                            .is_some_and(|manager| manager.allow_native_resolution());
                        // 是否允许对端请求 4:4:4 同理：原样带进 host.toml，由实例按该上限协商。
                        let allow_444 = app_state
                            .remote()
                            .is_some_and(|manager| manager.allow_444());
                        HostSeed::from_config(
                            &config,
                            approval,
                            auto_lock,
                            allow_native_resolution,
                            allow_444,
                            prefs.remote_audio_allowed,
                            prefs.remote_latency_log,
                            prefs.remote_latency_log_frames,
                        )
                    });
                // `Absent` = 确定没装；其余（含 `Unknown`）按「已装」处理，多给几个按钮总比
                // 在查询偶发失败时把「卸载」藏起来强。
                let installed = presence != ServicePresence::Absent;
                // 服务已停止时允许重新安装：它是修「host.toml 写错了 / token 换了 / 审批策略
                // 要改」的唯一 GUI 路径。**Running 时不放开**——`--install` 会先停服务，等于
                // 掐断正在进行的远程会话。
                let can_reinstall = presence == ServicePresence::Stopped;
                let install_enabled = busy.is_none() && (!installed || can_reinstall);
                // 三态：只有**确定**缺失才拦（`Unknown` 放行——本窗口多半读不到那个目录，
                // 见 `HostConfigPresence`）。
                let config_presence = host_config_presence();
                let blocked = start_blocked_reason(config_presence);
                let advisory = host_config_advisory(config_presence);
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled_ui(install_enabled, |ui| {
                        // 有配置快照时是「安装 + 写 host.toml + 启动」三合一，只弹一次 UAC。
                        let label = if installed {
                            "重新安装并启用"
                        } else if seed.is_some() {
                            "安装并启用（推荐）"
                        } else {
                            "安装服务"
                        };
                        if widgets::primary_button(ui, label).clicked() {
                            service.spawn_install(seed.clone());
                        }
                    });
                    // 「启动」在 host.toml **确定**缺失时禁用：服务一起来本窗口就转被动，
                    // 而实例读不到配置也注册不了——整机就此失去身份（见 start_blocked_reason）。
                    // `Unknown` 放行：读不到目录不等于文件不存在（见 HostConfigPresence）。
                    let start_enabled = busy.is_none() && installed && blocked.is_none();
                    ui.add_enabled_ui(start_enabled, |ui| {
                        if widgets::button(ui, "启动服务", Some(Icon::Play), ButtonKind::Secondary)
                            .clicked()
                        {
                            service.spawn_op(ServiceOp::Start);
                        }
                    });
                    let manage_enabled = busy.is_none() && installed;
                    ui.add_enabled_ui(manage_enabled, |ui| {
                        if widgets::button(ui, "停止服务", Some(Icon::Stop), ButtonKind::Secondary)
                            .clicked()
                        {
                            service.spawn_op(ServiceOp::Stop);
                        }
                        if widgets::button(ui, "卸载服务", Some(Icon::Trash), ButtonKind::Danger)
                            .clicked()
                        {
                            service.spawn_op(ServiceOp::Uninstall);
                        }
                    });
                });
                if !installed || can_reinstall {
                    ui.add_space(2.0);
                    match seed.as_ref() {
                        Some(seed) => {
                            ui.label(
                                RichText::new(
                                    "「安装并启用」会用当前客户端配置自动生成 host.toml 并立即启动服务。",
                                )
                                .size(12.0)
                                .color(p.text_2),
                            );
                            if seed.approval() == ApprovalPolicy::Confirm {
                                ui.label(
                                    RichText::new(
                                        "⚠ 当前接入确认为「需要确认」：无人值守下无人点弹窗，\
                                         接入会在 45 秒后超时被拒；请先在「远程」Tab 切到「自动接受」。",
                                    )
                                    .size(12.0)
                                    .color(p.warn),
                                );
                            }
                        }
                        None => {
                            ui.label(
                                RichText::new(
                                    "还没有可用的客户端配置，无法自动生成 host.toml：请先填写服务器\
                                     与 token，或安装后手工写 host.toml。",
                                )
                                .size(12.0)
                                .color(p.text_2),
                            );
                        }
                    }
                }
                if let Some(reason) = blocked {
                    ui.add_space(2.0);
                    ui.label(RichText::new(reason).size(12.0).color(p.warn));
                }
                // `Unknown` 的补充说明是**信息**不是警告：它是「本窗口读不到那个目录」这件事
                // 的解释，不是「你做错了什么」。故用弱色而非警告色。
                if let Some(note) = advisory {
                    ui.add_space(2.0);
                    ui.label(RichText::new(note).size(12.0).color(p.text_2));
                }
                if let Some(op) = busy {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(format!(
                            "正在{}…（界面保持可用，完成后结果显示在这里）",
                            op.label()
                        ));
                    });
                }
                if let Some(message) = service.last_message() {
                    ui.add_space(4.0);
                    ui.label(RichText::new(message).size(12.0).color(p.text_2));
                }
            });

            row_divider(ui);
            // 风险说明默认折叠：内容完整保留、点开即读，但不再常年占掉半屏。
            padded(ui, |ui| {
                egui::CollapsingHeader::new(RichText::new(RISK_TITLE).size(13.0).color(p.warn))
                    .id_salt("unattended_risk_notes")
                    .default_open(false)
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(risk_body()).size(12.0).color(p.text_2))
                                .wrap(),
                        );
                    });
            });
        },
    );
}

#[cfg(test)]
mod tests {
    //! 纯文案的机械锁：这五条风险是**要求的内容**，删掉或改淡都是回归。

    use super::{form_width, risk_body, SettingsLayout, SettingsPage, RISK_NOTES, RISK_TITLE};
    use crate::ui::widgets::settings_rows_stacked;

    #[test]
    fn risk_notes_state_every_required_consequence() {
        for needle in [
            // 1) Confirm 在无人值守下拒掉一切，超时值 45s。
            "45",
            "Auto",
            "Confirm",
            // 2) 本窗口不再承载被控身份，但仍以仅控制端在线可远程其他设备。
            "不再承载被控身份",
            "仅控制端",
            "仍可远程其他设备",
            // 3) SYSTEM 完整性 = 管理员→SYSTEM 提权原语，且与登录界面不可区分。
            "SYSTEM",
            "提权原语",
            "无法区分",
            // 4) SAS 注入不了。
            "Ctrl+Alt+Del",
            // 5) host.toml 含全局 token（GUI 可自动生成，手工安装仍要写）。
            "host.toml",
            "全局 token",
            "手工写入",
        ] {
            assert!(RISK_NOTES.contains(needle), "风险说明里缺 {needle}");
        }
    }

    /// 风险正文必须来自常量本身（标题只拆首行，不得另写一份会漂移的副本）。
    #[test]
    fn risk_body_is_the_constant_without_its_title_line() {
        assert_eq!(risky_head(), RISK_TITLE);
        assert!(
            risk_body().starts_with("1)"),
            "正文应保留编号列表：{}",
            risk_body()
        );
        assert!(RISK_NOTES.contains(risk_body()), "正文必须是常量的一部分");
    }

    fn risky_head() -> &'static str {
        RISK_NOTES
            .split_once("\n\n")
            .map_or(RISK_NOTES, |(head, _body)| head)
    }

    /// 两档响应式断点（02 §8.1）：A ≥ 660 双栏、A < 660 顶部页签；行宽 < 520 堆叠。
    #[test]
    fn settings_layout_tier_breakpoints() {
        assert_eq!(SettingsLayout::of(660.0), SettingsLayout::TwoColumn);
        assert_eq!(SettingsLayout::of(900.0), SettingsLayout::TwoColumn);
        assert_eq!(SettingsLayout::of(659.9), SettingsLayout::TopTabs);
        assert_eq!(SettingsLayout::of(420.0), SettingsLayout::TopTabs);
        assert!(!settings_rows_stacked(520.0), "A=520 仍左右两列");
        assert!(settings_rows_stacked(519.9), "A<520 上下堆叠");
    }

    /// 双栏表单列宽：`min(A−224, 720)`，下限 360（02 §8.1 数值断言）。
    #[test]
    fn settings_form_column_caps_at_720() {
        assert!((form_width(900.0) - 676.0).abs() < 1e-6, "W=1200 → 676");
        assert!((form_width(1100.0) - 720.0).abs() < 1e-6, "超宽封顶 720");
        assert!((form_width(684.0) - 460.0).abs() < 1e-6);
        assert!((form_width(520.0) - 360.0).abs() < 1e-6, "下限 360");
    }

    /// 五个分类齐全、标签与副标题互不相同、默认落在「连接」。
    #[test]
    fn settings_pages_cover_every_group() {
        assert_eq!(SettingsPage::default(), SettingsPage::Connection);
        assert_eq!(SettingsPage::ALL.len(), 5);
        let mut labels = [
            SettingsPage::General.label(),
            SettingsPage::Connection.label(),
            SettingsPage::Remote.label(),
            SettingsPage::Service.label(),
            SettingsPage::Update.label(),
        ];
        labels.sort_unstable();
        for pair in labels.windows(2) {
            assert_ne!(pair[0], pair[1], "分类标签不得重复");
        }
        let mut subtitles = [
            SettingsPage::General.subtitle(),
            SettingsPage::Connection.subtitle(),
            SettingsPage::Remote.subtitle(),
            SettingsPage::Service.subtitle(),
            SettingsPage::Update.subtitle(),
        ];
        subtitles.sort_unstable();
        for pair in subtitles.windows(2) {
            assert_ne!(pair[0], pair[1], "分类副标题不得重复");
        }
    }
}
