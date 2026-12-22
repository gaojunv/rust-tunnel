//! 设置页：页头 + 左分类栏 + 右滚动内容（Win11 Fluent 布局）。
//!
//! 五个分类的意义是把**不同后果的东西分开**：通用（不影响行为的偏好 + 只读信息）、连接（改了
//! 就重连）、远程编码（影响下一次会话）、无人值守（装一个 SYSTEM 服务，后果不可逆）、更新
//! （换掉本机 exe）。这五件事的失败模式差别极大，混在一列长表单里会让「装服务」和「改服务器
//! 地址」看起来同等轻重。
//!
//! 响应式三档（02 §3.1）：可用宽 ≥720 双栏（左 220）· 520–719 图标栏（左 56）· <520 顶部
//! `segmented`。三档共用同一份内容渲染与同一个 `id_salt`，所以拖窄再拖回来，滚动位置与选中
//! 分类都还在。

use std::sync::Arc;

use egui::{FontFamily, FontId, Pos2, Rect, Response, RichText, Sense, Stroke, Ui, Vec2};
use rust_tunnel_client::ClientConfig;
use rust_tunnel_remote::{ApprovalPolicy, RemoteManager};

use super::icons::{self, Icon};
use super::theme::palette;
use super::widgets::{self, ButtonKind, Tone};
use crate::prefs::{AccentSource, GuiPrefs, ThemePref};
use crate::service_ui::{
    host_config_advisory, host_config_path_display, host_config_presence, owner_label,
    presence_label, start_blocked_reason, HostSeed, ServiceOp, ServiceOps, SERVICE_SUPPORTED,
};
use crate::service_watch::ServicePresence;
use crate::{app::AppState, config_store};

/// 设置页的分类（左分类栏顺序）。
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
    /// 全部分类（顺序即左栏 / 顶部 Tab 的顺序）。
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

    /// 右栏顶部的一行副标题（就是原先 `page_header` 副标题按分类复用）。
    #[must_use]
    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::General => "外观与关于：主题、强调色来源、版本与路径",
            Self::Connection => "服务器地址、客户端身份与传输安全",
            Self::Remote => "控制端编码偏好与被控端策略",
            Self::Service => "LocalSystem 服务 · 覆盖登录界面与提权窗口",
            Self::Update => "客户端自更新",
        }
    }

    /// 左栏图标。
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

/// 需要 `main` 代为执行的界面级动作（设置页自己不碰主题与页签）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsNav {
    /// 主题或强调色变了：重算全局样式（`apply_theme` + `apply_global_style`）。
    Restyle,
    /// 「前往『远程』页」：切到远程页并落在「本机被控」。
    RemotePage,
}

/// 设置页一帧的副作用。
#[derive(Default)]
pub struct SettingsOutcome {
    /// 偏好有变化（调用方负责 [`crate::prefs::save`]）。
    pub prefs_changed: bool,
    /// 更新动作（下载 / 跳过 / 清除错误…）。
    pub update_action: Option<crate::ui::update::UpdateAction>,
    /// 界面级动作（重算样式 / 跳远程页）。
    pub nav: Option<SettingsNav>,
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

/// 设置页入口：页头 + 三档响应式布局（左分类栏 + 右滚动内容）。
///
/// 返回 [`SettingsOutcome`]：调用方负责在 `prefs_changed` 为真时 [`crate::prefs::save`]、
/// 执行 `update_action`，并在 `nav` 非空时重算样式或跳页。
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "设置页是各子系统的汇合点（配置 / 偏好 / 远程引擎 / 服务 / 更新）；包一层结构体只是把同一份借用搬个位置"
)]
#[expect(
    clippy::too_many_lines,
    reason = "三档响应式布局共用同一份内容渲染，扁平写在入口函数里最直观（再拆只是搬参数）"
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
    let p = palette(ui.style());

    widgets::page_header(
        ui,
        "设置",
        "客户端、远程编码与无人值守",
        |ui| {
            if let Some(cfg) = app_state.config_snapshot() {
                ui.label(RichText::new(cfg.server).size(12.0).color(p.text_weak));
            }
        },
    );

    // 三档响应式：判定用 `ui.available_width()`（不是 `ctx.screen_rect()`——设置页可能在
    // 嵌入/演示模式里）。三档共用 `content()` 与同一个 `id_salt`，降级/升级不丢滚动位置。
    let width = ui.available_width();
    if width >= 720.0 {
        let avail_h = ui.available_height();
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                Vec2::new(220.0, avail_h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| category_list(ui, page, false),
            );
            ui.add_space(16.0);
            let right_w = ui.available_width();
            ui.allocate_ui_with_layout(
                Vec2::new(right_w, avail_h),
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
    } else if width >= 520.0 {
        let avail_h = ui.available_height();
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                Vec2::new(56.0, avail_h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| category_list(ui, page, true),
            );
            ui.add_space(12.0);
            let right_w = ui.available_width();
            ui.allocate_ui_with_layout(
                Vec2::new(right_w, avail_h),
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
    } else {
        // 窄窗口：退回顶部分段（与左栏同一套分类，代码路径复用）。极窄（< 380，最小窗口
        // 480 宽时内容区只有 ~224）时 5 段分段控件本身会溢出，换成下拉保证不裁切。
        if width < 380.0 {
            let mut current = *page;
            egui::ComboBox::from_id_salt("settings_category_compact")
                .width((width - 8.0).clamp(120.0, 200.0))
                .selected_text(current.label())
                .show_ui(ui, |ui| {
                    for item in SettingsPage::ALL {
                        ui.selectable_value(&mut current, item, item.label());
                    }
                });
            *page = current;
        } else {
            let tabs: Vec<_> = SettingsPage::ALL
                .iter()
                .map(|tab| (*tab, tab.label()))
                .collect();
            if let Some(next) = widgets::segmented(ui, *page, &tabs) {
                *page = next;
            }
        }
        ui.add_space(10.0);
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

    outcome
}

/// 右栏顶部的分类副标题（12.5 `text_weak`）。
fn subtitle_row(ui: &mut Ui, page: SettingsPage) {
    let p = palette(ui.style());
    ui.label(RichText::new(page.subtitle()).size(12.5).color(p.text_weak));
    ui.add_space(8.0);
}

/// 右栏滚动内容（每个分类各自记住滚动位置：`id_salt` 带分类标签）。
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
    egui::ScrollArea::vertical()
        .id_salt(("settings_page", page.label()))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.add_space(2.0);
            match *page {
                SettingsPage::General => {
                    general_page(ui, app_state, prefs, outcome);
                }
                SettingsPage::Connection => connection_page(ui, state, app_state),
                SettingsPage::Remote => {
                    outcome.prefs_changed |= remote_page(ui, prefs, manager, outcome);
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

/// 左分类栏（`compact` = 图标栏：只有图标 18 砖 32，tooltip 给标签）。
fn category_list(ui: &mut Ui, page: &mut SettingsPage, compact: bool) {
    for (idx, item) in SettingsPage::ALL.iter().enumerate() {
        if idx > 0 {
            ui.add_space(4.0);
        }
        if category_item(ui, *item, *page == *item, compact).clicked() {
            *page = *item;
        }
    }
}

/// 左栏单项：高 52（图标栏 48）、圆角 10、图标砖 26/32；选中 = `accent_dim` 底 + 左缘 3px
/// 竖条 + 标题 strong + 图标 `accent`（02 §3.2）。
fn category_item(ui: &mut Ui, item: SettingsPage, selected: bool, compact: bool) -> Response {
    let p = palette(ui.style());
    let width = ui.available_width().max(if compact { 40.0 } else { 120.0 });
    let height = if compact { 48.0 } else { 52.0 };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let radius = egui::CornerRadius::same(10);
    if selected {
        ui.painter().rect_filled(rect, radius, p.accent_dim);
        // 左缘 3×24 竖条（与导航项同一套语言）。
        let bar = Rect::from_min_size(
            Pos2::new(rect.left(), rect.center().y - 12.0),
            Vec2::new(3.0, 24.0),
        );
        super::theme::brand_fill(ui.painter(), bar, 1.5, p.brand_from, p.brand_to);
    } else if resp.hovered() {
        ui.painter().rect_filled(rect, radius, p.surface_alt);
    }
    let tile = if compact { 32.0 } else { 26.0 };
    let tile_rect = if compact {
        Rect::from_center_size(
            Pos2::new(rect.center().x + 1.5, rect.center().y),
            Vec2::splat(tile),
        )
    } else {
        Rect::from_min_size(
            Pos2::new(rect.left() + 10.0, rect.center().y - tile / 2.0),
            Vec2::splat(tile),
        )
    };
    ui.painter()
        .rect_filled(tile_rect, egui::CornerRadius::same(8), p.accent_dim);
    icons::paint(
        ui.painter(),
        Rect::from_center_size(
            tile_rect.center(),
            Vec2::splat(if compact { 18.0 } else { 15.0 }),
        ),
        item.icon(),
        p.accent,
        1.6,
    );
    if !compact {
        let color = if selected { p.text } else { p.text_weak };
        let font = if selected {
            icons::heading_font(13.5)
        } else {
            FontId::new(13.5, FontFamily::Proportional)
        };
        ui.painter().text(
            Pos2::new(rect.left() + 46.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            item.label(),
            font,
            color,
        );
    }
    if resp.has_focus() {
        widgets::paint_focus_ring(ui.painter(), rect, 10, &p);
    }
    // 图标栏没有文字，tooltip 就是唯一的可读标签（色弱用户也不能只靠底色）。
    let resp = resp.on_hover_text(item.label());
    if resp.hovered() {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// 分组卡内的行间分隔线（左右各 inset 16）。
fn row_divider(ui: &mut Ui) {
    let p = palette(ui.style());
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(ui.available_width().max(1.0), 1.0),
        Sense::hover(),
    );
    ui.painter().line_segment(
        [
            Pos2::new(rect.left() + 16.0, rect.center().y),
            Pos2::new(rect.right() - 16.0, rect.center().y),
        ],
        Stroke::new(1.0_f32, p.divider),
    );
}

/// 分组卡内需要水平内边距的内容块（只读信息行、说明文字、动作行）。
fn padded<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(16, 8))
        .show(ui, add)
        .inner
}

/// 卡片底部的说明文字（11.5 `text_disabled`）：只用于「生效时机」这类非必要信息。
fn card_caption(ui: &mut Ui, text: &str) {
    let p = palette(ui.style());
    padded(ui, |ui| {
        ui.add(egui::Label::new(RichText::new(text).size(11.5).color(p.text_disabled)).wrap());
    });
}

/// 「通用」页：外观（主题 / 强调色来源）与关于（版本 / 服务端地址 / 配置文件路径）。
///
/// 主题与强调色在这里是**显式选择**（侧栏按钮是快切循环）；两处读写同一个 `prefs.theme`，
/// 改完由 `main` 统一 `apply_theme` + `apply_global_style` 并落盘。
fn general_page(
    ui: &mut Ui,
    app_state: &Arc<AppState>,
    prefs: &mut GuiPrefs,
    outcome: &mut SettingsOutcome,
) {
    let p = palette(ui.style());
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
                    // 主题变了：由 `main` 重算全局样式（并同步原生标题栏外观）。
                    outcome.nav = Some(SettingsNav::Restyle);
                }
            },
        );
        row_divider(ui);
        widgets::settings_row(
            ui,
            "强调色来源",
            Some("强调色只影响界面元素（主按钮 / 选中态 / 焦点环），不影响托盘图标与远程画面。"),
            |ui| {
                // 选项顺序取自 `AccentSource::ALL`：别处（如托盘/文档）引用同一份清单。
                let options: Vec<_> = AccentSource::ALL
                    .iter()
                    .map(|source| (*source, source.label()))
                    .collect();
                if let Some(next) = widgets::segmented(ui, prefs.accent_source, &options) {
                    prefs.accent_source = next;
                    outcome.prefs_changed = true;
                    outcome.nav = Some(SettingsNav::Restyle);
                }
            },
        );
        card_caption(ui, "改动立即生效并自动保存");
    });
    ui.add_space(12.0);

    // 关于：只读明细（版本 / 服务端地址 / 配置文件路径）。配置文件路径原先在「连接」卡末尾，
    // 移到这里以免同一路径出现两次（02 §2.2 A 表）。
    let server = app_state
        .config_snapshot()
        .map(|cfg| cfg.server)
        .filter(|server| !server.trim().is_empty())
        .unwrap_or_else(|| "未配置".to_owned());
    widgets::settings_group_card(ui, Some(Icon::Info), "关于", None, |ui| {
        padded(ui, |ui| {
            widgets::key_value(ui, "版本", env!("CARGO_PKG_VERSION"), false);
            ui.add_space(4.0);
            widgets::key_value(ui, "服务端地址", &server, false);
            ui.add_space(6.0);
            // 配置文件路径是长等宽串：`key_value` 是横向布局，长路径会把卡片撑破（实测在
            // 1000 宽窗口里路径末段直接溢出卡片右缘）。改为独立一行的可换行标签。
            ui.label(RichText::new("配置文件路径").size(12.0).color(p.text_weak));
            ui.add_space(2.0);
            ui.add(
                egui::Label::new(
                    RichText::new(config_store::default_path().display().to_string())
                        .monospace()
                        .size(12.0)
                        .color(p.text),
                )
                .wrap(),
            );
        });
    });
    ui.add_space(12.0);
}

/// 「连接」组：服务器身份与传输安全。
#[expect(
    clippy::too_many_lines,
    reason = "连接表单：三段输入 + 五个开关 + 逐字保留的保存流程，拆开会让「保存做了什么」散成几处"
)]
fn connection_page(ui: &mut Ui, state: &mut SettingsState, app_state: &Arc<AppState>) {
    let p = palette(ui.style());
    widgets::settings_group_card(ui, Some(Icon::Server), "服务器连接", None, |ui| {
        widgets::settings_row(ui, "服务器地址", None, |ui| {
            widgets::text_field(ui, &mut state.server, "", 320.0);
        });
        row_divider(ui);
        widgets::settings_row(ui, "客户端名", None, |ui| {
            widgets::text_field(ui, &mut state.name, "", 320.0);
        });
        row_divider(ui);
        widgets::settings_row(ui, "密码 / Token", None, |ui| {
            widgets::password_field(ui, &mut state.password, "", 320.0, !state.remember_password);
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

        // 底部动作行：保存按钮 + 禁用提示 + 保存结果 info_bar + 防错 caption。
        padded(ui, |ui| {
            let can_save = !state.server.trim().is_empty() && !state.password.trim().is_empty();
            // 禁用态用透明度弱化：`primary_button` 在 disabled 的 `Ui` 里不会响应点击，
            // 但强调色填充仍然抢眼，看不出「现在不能点」。
            let save = ui
                .add_enabled_ui(can_save, |ui| {
                    if !can_save {
                        ui.set_opacity(0.45);
                    }
                    widgets::primary_button(ui, "保存并重连")
                })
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
                        .size(11.5)
                        .color(p.text_weak),
                );
            }
            if let Some(msg) = state.status_msg.clone() {
                ui.add_space(4.0);
                widgets::info_bar(ui, status_tone(&msg), None, &msg);
            }
            // 这一行是本规范新增的唯一「防错」文案：一次消除「我改了怎么没生效」的误解。
            ui.label(
                RichText::new("改动仅在点「保存并重连」后生效")
                    .size(11.5)
                    .color(p.text_disabled),
            );
        });
    });
    ui.add_space(12.0);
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

/// 「远程」组：控制端编码偏好、被控端策略、连接路径、声音与诊断选项。返回偏好是否变化
/// （调用方负责落盘）。
///
/// 每个子主题一张卡（图标头 + 开关行）：原先一列长表单里六段大段说明文字把主开关埋到了
/// 屏幕外；拆卡 + 把说明压进副标题后，一屏能扫完「有什么可调」。
///
/// 编码偏好按**角色**分卡：控制端「本机远程其他设备时向对端请求什么」与被控端「本机被
/// 远程控制时允许对端请求什么」是两套语义，混在一张卡里会让人以为两边都得开。所有编码
/// 开关都只影响**下一次**会话（引擎在会话建立时读取；运行中的会话不重建编码器、不插 IDR）。
#[expect(
    clippy::too_many_lines,
    reason = "五组开关共用同一个 changed 标志与 tracing 风格；拆成五个函数只会把参数列表拉长"
)]
fn remote_page(
    ui: &mut Ui,
    prefs: &mut GuiPrefs,
    manager: Option<&Arc<RemoteManager>>,
    outcome: &mut SettingsOutcome,
) -> bool {
    let mut changed = false;

    // ── 画面与编码（控制端） ──────────────────────────────────────────────
    widgets::settings_group_card(
        ui,
        Some(Icon::Monitor),
        "画面与编码（控制端）",
        Some("本机远程其他设备时向对端请求的编码偏好；运行中修改在下次会话生效"),
        |ui| {
            // 优先 H.265/HEVC：双方都支持时省 25–50% 码率；任一侧缺能力则自动回退。
            // 环境变量强制关闭时**仍可拨**（值要落盘，供以后去掉环境变量时生效），只在副标题
            // 尾部追加警告说明——置灰会让用户以为「这个功能坏了」（02 §2.4 第 4 条）。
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
                    // 环境变量禁用仍优先：与启动装配处同一口径（`effective_prefer_h265`）。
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

            // 文字优先（4:4:4）：请求对端用 4:4:4 编码（HEVC 4:4:4 硬件优先，否则 VP9）；
            // 对端未允许 4:4:4 时由对端忽略并自动回退。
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
            // 画质档 / 帧率上限 / 放大增强等不在这里：它们在会话窗口的控制中心里（3C）。
            card_caption(
                ui,
                "画质档、帧率上限、放大增强、缩放等在会话窗口的控制中心里调；那里的改动会记忆为下次默认。",
            );
            card_caption(ui, "以上编码偏好下次连接生效");
        },
    );
    ui.add_space(12.0);

    // ── 被控端策略 ────────────────────────────────────────────────────────
    widgets::settings_group_card(
        ui,
        Some(Icon::Shield),
        "被控端策略",
        Some("本机被远程控制时允许对端请求什么"),
        |ui| {
            // 允许对端请求原生分辨率（4K）：仅硬件 H.264/H.265 且控制端显式选「原生」档时生效。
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

            // 允许对端请求 4:4:4：关闭后对端的 4:4:4 请求被忽略，回退 H.265/H.264。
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
            // 三项操作态开关只留在「远程」页（那里才是「现在是否允许别人连我」的地方），
            // 这里只说明数据同源，避免用户以为有两份设置。
            card_caption(
                ui,
                "「允许被远程控制」「接入确认」「自动锁屏」是操作态开关，在「远程」页的本机被控里切换——两处读写同一份设置。",
            );
            padded(ui, |ui| {
                if widgets::button(ui, "前往「远程」页", None, ButtonKind::Secondary).clicked()
                {
                    outcome.nav = Some(SettingsNav::RemotePage);
                }
            });
            card_caption(ui, "以上编码偏好下次连接生效");
        },
    );
    ui.add_space(12.0);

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

            // 断线自动重连：`GuiApp::update` 每帧从 prefs 读取并喂给 `RemoteView::reconcile`，
            // 所以这里改完 `changed = true` 落盘即立即生效（无需重启）。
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
    ui.add_space(12.0);

    // ── 音频 ──────────────────────────────────────────────────────────────
    widgets::settings_group_card(
        ui,
        Some(Icon::Speaker),
        "音频",
        Some("被控时向对端转发本机系统声音"),
        |ui| {
            // 控制端的「本次会话是否开声 / 音量」在会话工具条上，由 `RemoteView` 镜像并
            // 自动落盘（设置页与它共享同一字段会互相覆盖）。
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
            card_caption(ui, "改动立即生效并自动保存");
        },
    );
    ui.add_space(12.0);

    // ── 诊断 ──────────────────────────────────────────────────────────────
    widgets::settings_group_card(
        ui,
        Some(Icon::Gauge),
        "诊断",
        Some("排查卡顿 / 延迟时的分阶段耗时日志"),
        |ui| {
            // 延迟诊断日志：进程内可变，勾选立即生效（见 `rust_tunnel_remote::latency`）。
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
                        .size(11.5)
                        .color(p.text_weak),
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
                        .color(p.text_weak),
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
                    ui.label(RichText::new("服务状态").size(12.0).color(p.text_weak));
                    ui.label(
                        RichText::new(presence_label(presence))
                            .size(12.5)
                            .color(p.text),
                    );
                    ui.add_space(10.0);
                    ui.label(RichText::new("客户端身份").size(12.0).color(p.text_weak));
                    ui.label(
                        RichText::new(owner_label(app_state.service_owner()))
                            .size(12.5)
                            .color(p.text),
                    );
                });
                ui.label(
                    RichText::new(format!("配置文件：{}", host_config_path_display()))
                        .monospace()
                        .size(11.5)
                        .color(p.text_weak),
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
                        if !install_enabled {
                            ui.set_opacity(0.45);
                        }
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
                        if !start_enabled {
                            ui.set_opacity(0.45);
                        }
                        if widgets::button(ui, "启动服务", Some(Icon::Play), ButtonKind::Secondary)
                            .clicked()
                        {
                            service.spawn_op(ServiceOp::Start);
                        }
                    });
                    let manage_enabled = busy.is_none() && installed;
                    ui.add_enabled_ui(manage_enabled, |ui| {
                        if !manage_enabled {
                            ui.set_opacity(0.45);
                        }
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
                                .color(p.text_weak),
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
                                .color(p.text_weak),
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
                    ui.label(RichText::new(note).size(12.0).color(p.text_weak));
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
                    ui.label(RichText::new(message).size(12.0));
                }
            });

            row_divider(ui);
            // 风险说明默认折叠：内容完整保留、点开即读，但不再常年占掉半屏。
            padded(ui, |ui| {
                egui::CollapsingHeader::new(RichText::new(RISK_TITLE).size(12.5).color(p.warn))
                    .id_salt("unattended_risk_notes")
                    .default_open(false)
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(risk_body()).size(12.0).color(p.text_weak),
                            )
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

    use super::{risk_body, SettingsPage, RISK_NOTES, RISK_TITLE};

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
