//! rust-tunnel 桌面托盘客户端（winit + tray-icon + eframe）。

#![allow(clippy::missing_docs_in_private_items, reason = "GUI 二进制")]
// 单测豁免（与各 lib crate 的 `lib.rs` 头部一致）：restriction 组在测试里放宽。
// 本 crate 是 bin，没有 lib.rs，故这行放在这里。
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]
// Release 构建在 Windows 上隐藏控制台窗口（双击启动仅显示 GUI）
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod app_menu;
mod autostart;
mod backdrop;
mod config_store;
mod fonts;
mod instance;
mod login_agent;
mod mem;
mod notify;
mod prefs;
mod preview;
mod remote;
mod service_ui;
mod service_watch;
mod tray;
mod tray_icon;
mod tray_menu;
mod tray_worker;
mod ui;
mod update;
mod win_frame;
mod window_policy;

use std::path::PathBuf;
use std::sync::{atomic::AtomicBool, Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;

use rust_tunnel_client::{ClientConfig, ClientStatus, LogBuffer, ReconnectPolicy};
use rust_tunnel_remote::{
    ApprovalPolicy, EncodeOptions, RemoteManager, RemoteManagerConfig, RemoteUiState,
};

use service_watch::IdentityOwner;

/// GUI 进程 tokio 运行时的 worker 线程数（见 `spawn_runtime`）。
///
/// 与 `instance.rs` 的 `INSTANCE_WORKER_THREADS` 同值同理：这只跑控制通道 / 隧道转发 /
/// 远程引擎 / 更新这些等 I/O 的活，采集/编码/注入在 `spawn_blocking` 池上按需增长；
/// 默认按核数（本机 20）起 worker 纯属白占线程栈与调度器状态。
const GUI_WORKER_THREADS: usize = 4;

pub(crate) fn load_window_icon() -> Option<std::sync::Arc<egui::IconData>> {
    let bytes: &[u8] = include_bytes!("../icons/icon.png");
    let Some((rgba, w, h)) = tray::load_icon_rgba(bytes) else {
        tracing::warn!("窗口图标解码失败，回退为系统默认图标");
        return None;
    };
    Some(std::sync::Arc::new(egui::IconData {
        rgba,
        width: w,
        height: h,
    }))
}
/// 启动时选中的 Tab。`RUST_TUNNEL_GUI_START_TAB=0..4` 仅供截图评审/自动化使用，
/// 正常启动恒为 0（状态页）。
fn initial_tab() -> usize {
    std::env::var("RUST_TUNNEL_GUI_START_TAB")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map_or(0, |tab| tab.min(4))
}

/// 映射页初始状态：演示数据下展开第一条规则，截图评审能一次看到「监听 → 路径 → 后端」链路。
fn initial_map_state() -> ui::mappings::MapState {
    let mut state = ui::mappings::MapState::default();
    if preview::enabled() {
        state.expanded.insert("rule_7f3a".to_owned());
    }
    state
}

/// 设置页初始分类；`RUST_TUNNEL_GUI_SETTINGS_PAGE=general|remote|service|update` 仅供截图评审。
fn initial_settings_page() -> ui::settings::SettingsPage {
    match std::env::var("RUST_TUNNEL_GUI_SETTINGS_PAGE")
        .ok()
        .as_deref()
    {
        Some("general") => ui::settings::SettingsPage::General,
        Some("remote") => ui::settings::SettingsPage::Remote,
        Some("service") => ui::settings::SettingsPage::Service,
        Some("update") => ui::settings::SettingsPage::Update,
        _ => ui::settings::SettingsPage::default(),
    }
}

/// 「远程」页初始状态；`RUST_TUNNEL_GUI_REMOTE_TAB=other` 是首屏**滚动锚点**
/// （02 §3.1：取消顶部 Tab 后语义从「选 Tab」改为「定位区块」；`other` → 在线设备，缺省滚顶）。
/// `remote`/`local` 是旧值：本机被控已迁到「设置 › 远程」，这两个值不再定位任何区块。仅供截图评审。
fn initial_remote_page() -> ui::remote::RemotePage {
    ui::remote::RemotePage {
        search: String::new(),
        anchor: ui::remote::parse_remote_anchor(
            std::env::var("RUST_TUNNEL_GUI_REMOTE_TAB").ok().as_deref(),
        ),
    }
}


struct GuiApp {
    app_state: Arc<app::AppState>,
    settings: ui::settings::SettingsState,
    selected_tab: usize,
    /// 托盘句柄（保持 `TrayIcon` 生命周期，随窗口同生共死）。
    tray: Option<tray::TrayHandle>,
    /// 托盘事件线程与 GUI 之间的桥：托盘线程负责窗口级操作，这里每帧取走它留给
    /// UI 的结果（切 Tab、设置分类、被控开关镜像）。
    tray_bridge: Arc<tray_worker::TrayBridge>,
    /// 上次写入托盘的 tooltip（变化才写，避免每帧 IPC）。
    last_tray_tooltip: Option<String>,
    /// 演示/截图（`RUST_TUNNEL_GUI_DEMO_TRAY=1`）：到点自动弹一次卡片。
    tray_demo_at: Option<Instant>,
    tray_demo_opened: bool,
    /// 上次已写入托盘的图标状态 `(连接态, 待确认)`。
    ///
    /// 与文案签名分开判：`set_icon` 走 IPC，每帧调一次会让 Windows 托盘闪烁，而且图标的
    /// 变化与文案并不总是同步（比如 pending 只改红点、状态文案可能恰好没变）。
    last_tray_icon: Option<(tray::TrayState, bool)>,
    /// GUI 偏好（主题等），切换时落盘 gui.toml。
    prefs: prefs::GuiPrefs,
    /// 多会话视图容器：每个控制端会话一份 `RemoteView`（各自的纹理 / 输入门控 / 展示态）与帧通道工厂。
    /// 共享给独立会话窗口回调与引擎线程的帧工厂，故用 `Arc`；临界区必须短，且绝不在持锁时
    /// 注册 deferred viewport（规则见 `remote::sessions` 模块文档）。
    sessions: Arc<remote::sessions::SessionViews>,
    /// 接入确认弹窗的「本次运行内不再询问该对端」勾选态。放在这里而非 `RemoteView`：弹窗每帧都要
    /// 可写，而视图已共享给子窗口回调，不该再承载与画面无关的弹窗状态。
    approval_remember: bool,
    /// 上一帧待确认请求的会话 ID。用于检测 `None → Some` 跳变，仅在**首次出现**时
    /// 强制显示并聚焦窗口（见 `update`），避免每帧与用户抢焦点。
    last_pending_approval: Option<String>,
    /// 无人值守被控端的操作与状态（在途操作 / 最近结果 / 服务状态缓存），跨帧存活。
    service_ui: service_ui::ServiceOps,
    /// 上一帧看到的「可用更新版本」。用于检测新版本首次出现时强制显示并聚焦窗口
    /// （窗口可能已隐藏到托盘，更新提示不能只在后台）。
    last_update_version: Option<String>,
    /// 自更新替换任务（后台线程）的结果通道。`Some` = 正在更新（先服务、后客户端）。
    ///
    /// 替换要提权跑一次服务安装器并等它结束（UAC + 复制 + 停服务），放 UI 线程上就是
    /// 「界面无响应」，所以走后台线程、每帧轮询。
    apply_rx: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
    /// 已下载待安装的更新包。替换失败（例如用户取消 UAC）后保留，供「重试」直接再装，
    /// 不必重新下载一遍——两端都不更新是刻意的策略，用户点重试就该接着装同一个包。
    retry_staged: Option<update::StagedUpdate>,
    /// 日志页的本地筛选状态（等级/关键词/暂停自动滚动）。
    logs_state: ui::logs::LogsState,
    /// 映射页的本地状态（搜索词 + 已展开规则）。
    map_state: ui::mappings::MapState,
    /// 状态页的秒级趋势采样（RTT / 活跃隧道）。
    status_history: ui::status::StatusHistory,
    /// 设置页当前选中的二级分组。
    settings_page: ui::settings::SettingsPage,
    /// 「远程」页的跨帧 UI 状态（在线设备搜索词 + 一次性滚动锚点）。
    remote_page: ui::remote::RemotePage,
    /// 上一帧渲染的页签下标（检测切页以触发 120ms 内容区 fade）。
    last_shown_tab: usize,
    /// 切页 fade 的起始时刻（`ctx.input(|i| i.time)`，秒）；`None` = 无动画。
    page_fade_start: Option<f64>,
    /// 会话窗口子进程桥（拆分模式：子进程生命周期、帧槽路由、状态推送；进程内模式下空闲）。
    window_host: remote::window_bridge::WindowHost,
}

impl GuiApp {
    fn new(
        app_state: Arc<app::AppState>,
        tray: Option<tray::TrayHandle>,
        tray_bridge: Arc<tray_worker::TrayBridge>,
        prefs: prefs::GuiPrefs,
        wgpu_target_format: Option<egui_wgpu::wgpu::TextureFormat>,
    ) -> Self {
        let settings = app_state
            .config_snapshot()
            .as_ref()
            .map_or_default(ui::settings::SettingsState::from_config);
        // 会话视图容器一开始就带上偏好与渲染格式：引擎线程的帧工厂为新会话建视图时只能从这里
        // 取（拿不到 `GuiApp::prefs`）。
        let sessions = Arc::new(remote::sessions::SessionViews::new(
            prefs.clone(),
            wgpu_target_format,
        ));
        Self {
            app_state,
            settings,
            selected_tab: initial_tab(),
            tray,
            tray_bridge,
            last_tray_tooltip: None,
            tray_demo_at: None,
            tray_demo_opened: false,
            last_tray_icon: None,
            prefs,
            sessions,
            approval_remember: false,
            last_pending_approval: None,
            service_ui: service_ui::ServiceOps::default(),
            last_update_version: None,
            apply_rx: None,
            retry_staged: None,
            logs_state: ui::logs::LogsState::default(),
            map_state: initial_map_state(),
            status_history: ui::status::StatusHistory::default(),
            settings_page: initial_settings_page(),
            remote_page: initial_remote_page(),
            last_shown_tab: initial_tab(),
            page_fade_start: None,
            window_host: remote::window_bridge::WindowHost::new(),
        }
    }

    /// 应用「允许被远程控制」的新状态：同步到引擎、托盘勾选与偏好文件。
    ///
    /// 托盘与 UI 两处入口都收敛到这里，避免两处各写一份导致引擎/托盘脱节。
    fn apply_allow_remote(&mut self, on: bool) {
        self.prefs.allow_remote = on;
        if let Some(manager) = self.app_state.remote() {
            manager.set_enabled(on);
        }
        self.tray_bridge.set_allow_remote(on);
        if let Err(e) = prefs::save(&self.prefs) {
            tracing::warn!("被控开关保存失败：{e}");
        }
        tracing::info!("允许被远程控制：{}", if on { "开" } else { "关" });
    }

    /// 应用「会话结束后自动锁定本机屏幕」的新状态：同步到引擎并落盘 gui.toml。
    ///
    /// 引擎里写的是原子位，被控端会话收尾守卫**实时读取**——会话进行中打开此设置，
    /// 那一场结束时就会锁屏。
    fn apply_auto_lock_on_disconnect(&mut self, on: bool) {
        self.prefs.remote_auto_lock_on_disconnect = on;
        if let Some(manager) = self.app_state.remote() {
            manager.set_auto_lock_on_disconnect(on);
        }
        if let Err(e) = prefs::save(&self.prefs) {
            tracing::warn!("自动锁屏设置保存失败：{e}");
        }
        tracing::info!("会话结束后自动锁屏：{}", if on { "开" } else { "关" });
    }

    /// 应用接入确认策略的新状态：同步到引擎并落盘 gui.toml。
    fn apply_approval_policy(&mut self, policy: ApprovalPolicy) {
        self.prefs.remote_approval = policy;
        if let Some(manager) = self.app_state.remote() {
            manager.set_approval_policy(policy);
        }
        if let Err(e) = prefs::save(&self.prefs) {
            tracing::warn!("接入确认策略保存失败：{e}");
        }
        tracing::info!(
            "接入确认策略：{}",
            match policy {
                ApprovalPolicy::Auto => "自动接受",
                ApprovalPolicy::Confirm => "需要确认",
            }
        );
    }

    /// 执行更新 UI 上的动作（弹窗与设置页共用）。
    fn apply_update_action(&mut self, action: ui::update::UpdateAction, ctx: &egui::Context) {
        match action {
            ui::update::UpdateAction::Download => {
                // 已经下载过（上一次替换失败，例如取消 UAC）：直接重装同一个包，
                // 不再走一遍几十 MB 的下载。
                if let Some(staged) = self.retry_staged.clone() {
                    self.app_state.update.clear_error();
                    self.begin_apply(staged);
                } else if let Err(e) = self.app_state.update.start_download() {
                    self.app_state.update.fail(e);
                }
            }
            ui::update::UpdateAction::Dismiss => self.app_state.update.dismiss(),
            ui::update::UpdateAction::Skip(version) => {
                tracing::info!("跳过客户端版本 {version}");
                self.app_state.update.set_skipped(Some(version.clone()));
                self.prefs.update_skipped_version = Some(version);
                if let Err(e) = prefs::save(&self.prefs) {
                    tracing::warn!("跳过版本偏好保存失败：{e}");
                }
                self.app_state.update.dismiss();
            }
            ui::update::UpdateAction::CancelSkip => {
                self.app_state.update.set_skipped(None);
                self.app_state.update.undismiss();
                self.prefs.update_skipped_version = None;
                if let Err(e) = prefs::save(&self.prefs) {
                    tracing::warn!("取消跳过版本保存失败：{e}");
                }
            }
            ui::update::UpdateAction::CheckNow => {
                if let Err(e) = self.app_state.update.check_now() {
                    self.app_state.update.fail(e);
                }
            }
            ui::update::UpdateAction::ClearError => self.app_state.update.clear_error(),
        }
        ctx.request_repaint();
    }

    /// 起后台任务执行整包替换（Windows 上先提权更新无人值守服务，再替换 GUI）。
    ///
    /// 结果由 [`eframe::App::update`] 每帧轮询：成功就退出本进程（updater 会重启新版本），
    /// 失败则把错误显示在更新弹窗里，并保留 `retry_staged` 供重试。
    fn begin_apply(&mut self, staged: update::StagedUpdate) {
        self.app_state.update.mark_applying();
        self.retry_staged = Some(staged.clone());
        self.apply_rx = Some(update::spawn_apply(staged));
    }
}

/// 按当前状态构造托盘图标（Windows 彩色四态 / macOS 模板图）。
///
/// 返回 `None` 表示构造失败——调用方保留旧图标即可，不要让整个托盘挂掉。
///
/// 尺寸：Windows 按系统 DPI 取 `tray_icon::tray_px_for`（100%→16、125%→20、150%→24、
/// 175%→28、200%→32）——正好对上系统槽位，系统不必再缩放（旧 16/32 二档在 125% 上是放大糊）。
/// macOS 恒 36（18pt @2x 模板图）。`dark_taskbar` 只在 Windows 有意义（macOS 由系统反相）。
fn tray_icon_for(
    state: tray::TrayState,
    pending: bool,
    ctx: &egui::Context,
) -> Option<::tray_icon::Icon> {
    #[cfg(target_os = "macos")]
    {
        let _ = ctx;
        let rgba = tray_icon::template_rgba_for(state, pending, 36);
        ::tray_icon::Icon::from_rgba(rgba, 36, 36).ok()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let size = tray_icon::tray_px_for(ctx.pixels_per_point());
        let dark_taskbar = !system_uses_light_taskbar();
        let rgba = tray_icon::rgba_for(state, pending, size, dark_taskbar);
        ::tray_icon::Icon::from_rgba(rgba, size, size).ok()
    }
}

/// 任务栏是否为浅色（决定 Windows 离线态图标的底色）。
///
/// 读 `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize\SystemUsesLightTheme`
/// （DWORD，1 = 浅色任务栏）。**读不到 / 值异常时按浅色任务栏处理**（`dark_taskbar = false`），
/// 因为浅色底上的离线线稿 `#5B6472` 比深色底上的 `#9AA0AE` 更稳妥地落进「深色任务栏用亮灰」的
/// 对称关系里（03 §3.2：浅色任务栏用深灰、深色任务栏用亮灰）。
///
/// **只在真正要 `set_icon` 时调用**（`refresh_tray` 的图标分支），不要每帧读注册表。
#[cfg(target_os = "windows")]
fn system_uses_light_taskbar() -> bool {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let subkey = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
    let value = wide("SystemUsesLightTheme");
    // 初值取 1（浅色）：读失败时原样返回，即「异常按浅色处理」。
    let mut data: u32 = 1;
    let mut size = u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4);
    let mut kind: u32 = 0;
    // SAFETY: 所有指针都指向本函数栈上的有效存储；`size` 以字节为单位且与 `data` 匹配。
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::addr_of_mut!(kind),
            std::ptr::addr_of_mut!(data).cast(),
            std::ptr::addr_of_mut!(size),
        )
    };
    if status != 0 {
        return true;
    }
    data != 0
}

/// 非 Windows：托盘图标不走深浅任务栏分支（macOS 用模板图），恒按浅色返回。
#[cfg(not(target_os = "windows"))]
#[cfg_attr(
    target_os = "macos",
    allow(
        dead_code,
        reason = "macOS 用模板图、不读任务栏深浅；保留函数以保持 cfg 对称"
    )
)]
fn system_uses_light_taskbar() -> bool {
    true
}

/// 应用主题偏好：强调色来源 + egui 绘制 + 原生标题栏外观。
///
/// 主题切换后必须**重新落一遍 Fluent 样式**：`set_theme` 只切主题，不会把自定义令牌
/// 带过去；`all_styles_mut` 会把浅色/深色两份都按当前偏好重算。
///
/// 强调色来源写在这里而不是调用点：`palette()` 每帧读 `ACCENT_SOURCE` 原子，写漏一处就会
/// 出现「设置页说品牌蓝青、界面还是系统色」的错位。
fn apply_theme(ctx: &egui::Context, pref: prefs::ThemePref, source: prefs::AccentSource) {
    ui::accent::set_source(source);
    ctx.set_theme(pref.to_egui());
    let native = match pref {
        prefs::ThemePref::System => egui::SystemTheme::SystemDefault,
        prefs::ThemePref::Light => egui::SystemTheme::Light,
        prefs::ThemePref::Dark => egui::SystemTheme::Dark,
    };
    ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(native));
    ui::theme::apply_global_style(ctx);
}

impl GuiApp {
    /// 关闭拦截：点 × 仅隐藏到托盘，不退出进程；仅托盘"退出"置 should_exit 后才真正关闭。
    /// 返回 true 表示已消费关闭请求，调用方直接 return。
    fn intercept_close(&self, ctx: &egui::Context) -> bool {
        if !ctx.input(|i| i.viewport().close_requested()) {
            return false;
        }
        let should_exit = self
            .app_state
            .should_exit
            .load(std::sync::atomic::Ordering::SeqCst);
        if should_exit {
            return false;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        true
    }

    /// 取走托盘线程留给 UI 的 Tab 切换请求。
    ///
    /// 托盘事件本身由 [`tray_worker`] 的独立线程消费——**不能**在这里轮询：窗口隐藏后
    /// 没有帧，这份 `update` 根本不会运行（见该模块文档）。
    fn apply_pending_tray_tab(&mut self) {
        if let Some(tab) = self.tray_bridge.take_pending_tab() {
            // 上限保护：桥里的值只由本 crate 写入，越界说明有人加了 Tab 却漏改这里。
            self.selected_tab = tab.min(4);
        }
        // 「无人值守服务…」额外带一份设置分类（`SettingsPage::Service`）；「设置…」不带，
        // 保持上次分类（04 §4.4）。
        if let Some(page) = self.tray_bridge.take_pending_settings_page() {
            self.settings_page = page;
        }
    }

    /// 把托盘侧的被控开关镜像（托盘线程翻转 / 托盘卡片开关都写这里）回写到内存偏好。
    fn sync_allow_remote_from_tray(&mut self) {
        self.prefs.allow_remote = self.tray_bridge.allow_remote();
    }

    /// 托盘图标与 tooltip 随连接态刷新（逐字段比较，仅写入变化字段）。
    ///
    /// v6 F3 起托盘菜单改为自绘「托盘卡片」（`tray_menu`），状态 / 开关 / 服务行都在卡片
    /// 模型里每帧现算，这里只负责托盘图标（四态 + 待确认角标）与 tooltip。
    fn refresh_tray(&mut self, ctx: &egui::Context, status: &ClientStatus, pending_approval: bool) {
        let owner = self.app_state.service_owner();
        let state = tray::TrayState::from_status_with_service(status, owner);
        if self.last_tray_icon != Some((state, pending_approval)) {
            if let Some(handle) = self.tray.as_ref() {
                if let Some(icon) = tray_icon_for(state, pending_approval, ctx) {
                    if let Err(e) = handle.icon.set_icon(Some(icon)) {
                        tracing::warn!("托盘图标更新失败：{e}");
                    }
                }
                // macOS：`set_icon` 换掉的是新的 NSImage，模板标记要重新置上（tray-icon 0.19
                // 提供 `set_icon_as_template`），否则系统会按彩色图渲染、在浅色菜单栏上发白。
                #[cfg(target_os = "macos")]
                handle.icon.set_icon_as_template(true);
            }
            self.last_tray_icon = Some((state, pending_approval));
        }
        let tooltip = if pending_approval {
            "rust-tunnel — 有远程接入请求待确认".to_owned()
        } else {
            tray::tooltip_text_with_service(status, owner)
        };
        if self.last_tray_tooltip.as_deref() != Some(tooltip.as_str()) {
            if let Some(handle) = self.tray.as_ref() {
                if let Err(e) = handle.icon.set_tooltip(Some(tooltip.clone())) {
                    tracing::warn!("托盘 tooltip 更新失败：{e}");
                }
            }
            self.last_tray_tooltip = Some(tooltip);
        }
    }

    /// 自绘标题栏（v2 §5.2 / §5.3）：44 高、`nav` 底，全宽横跨标题栏 + 侧栏。
    ///
    /// 左品牌区（mark 24 + 名称 15 Semibold）、中拖拽区、右主题按钮 +（Windows）三个自绘
    /// 窗口控制按钮。动作由 [`ui::widgets::TitleBarAction`] 带回这里落成 `ViewportCommand`
    /// 或偏好修改——widgets 层不碰全局主题与窗口状态。
    ///
    /// 关闭按钮与原生 X 同义（`intercept_close`）：**隐藏到托盘**，不退出进程。
    fn show_title_bar(&mut self, ctx: &egui::Context) {
        let cur = self.prefs.theme;
        let effective = match ctx.theme() {
            egui::Theme::Dark => "深色",
            egui::Theme::Light => "浅色",
        };
        let icon = match cur {
            prefs::ThemePref::System => ui::icons::Icon::Monitor,
            prefs::ThemePref::Light => ui::icons::Icon::Sun,
            prefs::ThemePref::Dark => ui::icons::Icon::Moon,
        };
        let tip = format!("主题：{}（当前生效：{effective}）· 点击切换", cur.label());
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        // v6 F3：顶栏透明，左胶囊里的「当前页 chip」跟随 `selected_tab`。
        let pages = [
            (ui::icons::Icon::Pulse, "状态"),
            (ui::icons::Icon::Route, "映射"),
            (ui::icons::Icon::Monitor, "远程"),
            (ui::icons::Icon::Settings, "设置"),
            (ui::icons::Icon::List, "日志"),
        ];
        let (page_icon, page_label) = pages
            .get(self.selected_tab)
            .copied()
            .unwrap_or((ui::icons::Icon::Pulse, "状态"));
        let mut action = ui::widgets::TitleBarAction::None;
        egui::TopBottomPanel::top("app_title_bar")
            .exact_height(ui::theme::TITLE_BAR_H)
            .frame(egui::Frame::new())
            .show(ctx, |ui| {
                // v6 F3 极光背景：每个面板各自用同一个整屏矩形画一遍（各自被面板层裁到
                // 自己的区域），拼起来就是无缝的整窗背景——比独立 Background 层靠谱
                // （面板本身就在 Background 层，独立层可能盖住面板）。
                let bg_p = ui::theme::palette(ui.style());
                ui::theme::paint_main_backdrop(ui.painter(), ctx.screen_rect(), &bg_p);
                action = if cfg!(target_os = "macos") {
                    ui::widgets::title_bar_macos(ui, ctx, icon, &tip, page_icon, page_label)
                } else {
                    ui::widgets::title_bar_windows(
                        ui,
                        ctx,
                        maximized,
                        icon,
                        &tip,
                        page_icon,
                        page_label,
                    )
                };
            });
        match action {
            ui::widgets::TitleBarAction::None => {}
            ui::widgets::TitleBarAction::ToggleTheme => {
                let next = cur.next();
                self.prefs.theme = next;
                apply_theme(ctx, next, self.prefs.accent_source);
                if let Err(e) = prefs::save(&self.prefs) {
                    tracing::warn!("GUI 偏好保存失败：{e}");
                }
            }
            ui::widgets::TitleBarAction::Minimize => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
            ui::widgets::TitleBarAction::ToggleMaximize => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
            }
            ui::widgets::TitleBarAction::Close => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
        }
    }

    /// 悬浮玻璃活动栏（v6 F3）：左 16、顶 62、宽 208、r24 的玻璃栏（自绘 `Area`，不再用
    /// `SidePanel`），内含分组标签 + 5 个导航项（项高 40、左 28×28 图标砖）+ 底部状态迷你卡。
    ///
    /// `selected_tab` 的 0..=4 语义保持不变（托盘菜单与 `apply_pending_tray_tab` 都依赖它）。
    /// 返回活动栏右缘 x（保留给调用方 / 测试；主流程不再画发丝线）。
    fn show_nav(
        &mut self,
        ctx: &egui::Context,
        status: &ClientStatus,
        owner: service_watch::IdentityOwner,
    ) -> f32 {
        let items = [
            (ui::icons::Icon::Pulse, "状态"),
            (ui::icons::Icon::Route, "映射"),
            (ui::icons::Icon::Monitor, "远程"),
            (ui::icons::Icon::Settings, "设置"),
            (ui::icons::Icon::List, "日志"),
        ];
        // 分组顺序必须等于 `selected_tab` 下标顺序：键盘 ↑↓、托盘跳转与眼睛看到的次序要一致
        // （02 §1.1）。系统组里「设置」在上、「日志」在下。
        let groups: [(&str, &[usize]); 3] =
            [("概览", &[0, 1]), ("远程会话", &[2]), ("系统", &[3, 4])];
        let state = tray::TrayState::from_status_with_service(status, owner);
        let p = ui::theme::palette(ctx.style().as_ref());
        let screen = ctx.screen_rect();
        let rail_rect = egui::Rect::from_min_max(
            egui::pos2(
                screen.left() + ui::theme::RAIL_LEFT,
                screen.top() + ui::theme::RAIL_TOP,
            ),
            egui::pos2(
                screen.left() + ui::theme::RAIL_LEFT + ui::theme::RAIL_W,
                screen.bottom() - ui::theme::RAIL_BOTTOM,
            ),
        );
        let mut selected = self.selected_tab;
        egui::Area::new(egui::Id::new("app_nav_rail"))
            .order(egui::Order::Middle)
            .fixed_pos(rail_rect.min)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(rail_rect.size(), egui::Sense::hover());
                // 玻璃栏：投影 + 半透明玻璃填充 + 1px 边 + 顶缘高光（与顶栏胶囊同族）。
                ui::theme::paint_glass_capsule(
                    ui.painter(),
                    rect,
                    ui::theme::RAIL_R,
                    p.glass_chrome,
                    &p,
                );
                let inner = rect.shrink2(egui::vec2(10.0, 10.0));
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(inner)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                let ui = &mut child;
                // 列表区先占「面板高 − 底部迷你卡」，卡永远贴底；窗口压到最小高度时列表自己滚动。
                let bottom_h = 72.0 + 8.0;
                let list_h = (ui.available_height() - bottom_h).max(0.0);
                egui::ScrollArea::vertical()
                    .id_salt("app_nav_list")
                    .auto_shrink([false, false])
                    .max_height(list_h)
                    .show(ui, |ui| {
                        for (group_idx, (label, indices)) in groups.iter().enumerate() {
                            ui::widgets::nav_group_label(ui, label, group_idx == 0);
                            for &idx in *indices {
                                let (icon, text) = items[idx];
                                if ui::widgets::nav_item(ui, icon, text, selected == idx).clicked()
                                {
                                    selected = idx;
                                }
                                ui.add_space(2.0);
                            }
                        }
                    });
                let dot = match state {
                    tray::TrayState::Connected => p.ok,
                    tray::TrayState::Reconnecting => p.warn,
                    tray::TrayState::Offline => p.disabled,
                    tray::TrayState::ServiceOwned => p.teal,
                };
                let label = match state {
                    tray::TrayState::Connected => "已连接",
                    tray::TrayState::Reconnecting => "重连中",
                    tray::TrayState::Offline => "离线",
                    tray::TrayState::ServiceOwned => "无人值守中",
                };
                let detail = format!("{} 活跃", status.active_tunnels);
                // RTT 毫秒为非负小数：四舍五入到 u32 只用于展示（状态卡 `12 ms`）。
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "RTT 毫秒为非负且远小于 u32 上限"
                )]
                let rtt = status.rtt_ms.map(|ms| ms.round() as u32);
                // 整卡可点 → 状态页（唯一的「现在怎样」总览）。
                if ui::widgets::nav_status_card(ui, dot, label, rtt, &status.server, &detail).clicked()
                {
                    selected = 0;
                }
            });
        self.selected_tab = selected;
        rail_rect.right()
    }

    /// 把会话菜单面板里改过的展示档位（缩放 / 窗口尺寸 / 角标简洁或详细 / 剪贴板同步 /
    /// 帧率上限 / 控制端编码偏好）回写 `gui.toml`。
    ///
    /// 这些字段在 [`remote::RemoteView`] 上是运行时镜像——改动发生在 deferred viewport 的回调里
    /// （与 `update` 不在同一时刻），只能靠每帧比对把差异落盘。`save` 只在确有变化时才写。
    fn sync_display_prefs(&mut self) {
        // 多开后每条会话视图各持一份「持久化展示档位」镜像（`remote::ViewPrefs`）。改动发生
        // 在 deferred viewport 回调里（与 `update` 不在同一时刻），所以：
        // 1) 找出第一个与 `self.prefs` 不一致的视图（**焦点会话的槽位优先**）——那就是用户刚在
        //    某个窗口里改过的值，把它收编进 `self.prefs` 并落盘；
        // 2) 把收编后的档位广播给所有其它视图，避免切到另一个窗口时看到过期的档位；
        // 3) 把最新快照交给 `SessionViews`，供帧工厂之后新建的会话直接继承。
        // 每帧都把不一致的视图归位，所以新出现的分歧一定来自本帧回调里的用户操作。
        let current = remote::ViewPrefs::from_prefs(&self.prefs);
        let views = self.sessions.ordered_views();
        let mut changed = false;
        for view in &views {
            let mirror = view
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .view_prefs();
            if mirror != current {
                mirror.write_to_prefs(&mut self.prefs);
                changed = true;
                break;
            }
        }
        if changed {
            if let Err(e) = prefs::save(&self.prefs) {
                tracing::warn!("GUI 偏好保存失败：{e}");
            }
            // 会话设置里的控制端编码偏好（优先 H.265 / 文字优先 4:4:4）同样只在这里收编：
            // 落盘的同时下发给引擎，与设置页同一口径（H.265 仍与环境变量禁用合成生效值），
            // 引擎在**下一次会话**开始时读取。`changed` 每帧最多命中一次且收编后归位，
            // 不会每帧重复写盘或重复下发。
            if let Some(manager) = self.app_state.remote() {
                manager.set_controller_prefer_h265(remote::effective_prefer_h265(
                    self.prefs.remote_prefer_h265,
                    remote::h265_disabled_by_env(),
                ));
                manager.set_controller_prefer_444(self.prefs.remote_prefer_444);
            }
        }
        let target = remote::ViewPrefs::from_prefs(&self.prefs);
        for view in &views {
            let mut guard = view
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.view_prefs() != target {
                guard.apply_view_prefs(&target);
            }
        }
        self.sessions.update_prefs(&self.prefs);
    }
}

/// 主窗口的会话切换快捷键（`Ctrl+Tab` / `Ctrl+Shift+Tab` / `Ctrl+PageDown`·`PageUp` /
/// `Ctrl+1…9`）：与独立会话窗口里的那套共用 [`ui::session_window::consume_switch_shortcut`] 的
/// 键位口径，只是「当前会话」取引擎焦点。
///
/// 只在主窗口有焦点、没控件吃键盘（搜索框 / 文本框）时生效；会话窗口获得焦点时由子窗口
/// 自己的回调处理（各自消费自己 viewport 的按键）。
fn handle_main_switch_shortcuts(
    ctx: &egui::Context,
    sessions: &Arc<remote::sessions::SessionViews>,
    manager: &Arc<RemoteManager>,
    state: &RemoteUiState,
) {
    if state.sessions.len() < 2 || ctx.wants_keyboard_input() {
        return;
    }
    let current = state.sessions.iter().position(|summary| summary.focused);
    if let Some(idx) =
        ui::session_window::consume_switch_shortcut(ctx, current, state.sessions.len())
    {
        let target = &state.sessions[idx];
        sessions.activate(
            ctx,
            &|id| manager.focus_session(id),
            &target.session_id,
            target.role,
        );
    }
}

impl eframe::App for GuiApp {
    /// 清屏色：全透明（α=0）。
    ///
    /// 主窗口是不透明交换链（`with_transparent(false)`），alpha 通道被合成器忽略，等价于清成
    /// 黑色（各面板的实底会盖满整窗）；远程会话窗口是透明交换链（`with_transparent(true)`）+
    /// 系统模糊背景（DWM Acrylic / NSVisualEffectView），顶栏透明区必须让出 alpha，才能透出
    /// 系统磨砂的桌面（见 `backdrop` 与 `ui::session_window` 的 v5 顶栏）。
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    #[expect(
        clippy::too_many_lines,
        reason = "每帧编排：托盘、远程会话、自更新、弹窗与重绘节奏都在这里收敛，拆分只会把共享状态再传一遍"
    )]
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // macOS：首帧把 winit 的极简英文默认菜单换成中文完整菜单栏（幂等），并处理菜单动作
        //（「设置…」复用托盘入口；编辑动作注入 egui 事件给焦点输入框）。其它平台空操作。
        app_menu::install_once(ctx);
        for action in app_menu::take_actions() {
            match action {
                app_menu::MenuAction::Settings => tray_worker::handle_action(
                    &self.tray_bridge,
                    &self.app_state,
                    tray::TrayAction::Settings,
                ),
                app_menu::MenuAction::Edit(edit) => app_menu::apply_edit(ctx, edit),
            }
        }
        // macOS：有可见窗口（主窗口 / 会话窗口）时临时切 Regular 激活策略，让原生全屏、
        // 绿色按钮与 Dock 图标按系统标准工作；全部隐藏回托盘后切回 Accessory（见模块文档）。
        window_policy::sync();
        // v6 F3：托盘卡片是独立 viewport，由 `tray_menu::card_ui` 自己驱动（不经过本函数，
        // 主窗口隐藏时也照常弹出）。这里只兜一道：非根视口不跑主窗口 UI（面板按
        // `ctx.screen_rect()` 排版，在 332×389 的卡片屏里会被压成负高度）。
        if ctx.viewport_id() != egui::ViewportId::ROOT {
            return;
        }
        // 无边框窗口（主窗 + 动态创建/销毁的会话窗）每帧补挂最大化边界子类：幂等，已挂过的
        // 窗口只做一次 `GetWindowSubclass` 判重。否则最大化外框会比工作区大一圈（溢出 13px@200%）。
        win_frame::ensure_maximize_bounds();
        if self.intercept_close(ctx) {
            // 关窗收进托盘这一帧也必须重新声明一次卡片视口：本函数提前返回就轮不到下面的
            // `show_viewport`，而 egui 会回收「本趟没声明过」的子视口并销毁它的隐藏窗口——
            // 主窗口一隐藏，卡片窗口就没了，右键托盘再也弹不出东西（只剩先开主界面重建它）。
            tray_menu::keep_alive(ctx, ctx.input(|i| i.viewport().monitor_size));
            return;
        }
        self.apply_pending_tray_tab();
        self.sync_allow_remote_from_tray();
        // 抽干服务操作的结果通道：一次 --install 要跑约二十秒，结果只能在后续帧里看到。
        self.service_ui.poll();

        // 自更新：到点自动检查；已校验完成的包在后台线程执行替换（先服务、后客户端）。
        self.app_state
            .update
            .maybe_check(self.prefs.update_auto_check);
        if self.apply_rx.is_none() {
            if let Some(staged) = self.app_state.update.take_staged() {
                self.begin_apply(staged);
            }
        }
        // 先把接收端取出来再 match：否则 `rx` 的可变借用会挡住下面改 `self.apply_rx`。
        if let Some(rx) = self.apply_rx.take() {
            match rx.try_recv() {
                Ok(Ok(())) => {
                    let version = self
                        .retry_staged
                        .as_ref()
                        .map_or("", |staged| staged.version.as_str());
                    tracing::info!(version, "更新已就绪，正在重启应用");
                    self.app_state
                        .should_exit
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
                Ok(Err(e)) => {
                    self.app_state.update.clear_applying();
                    tracing::error!("应用更新失败：{e}");
                    self.app_state.update.fail(e);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.apply_rx = Some(rx);
                    // 提权对话框 / 复制 exe 都要时间：保持重绘，别让弹窗停在旧帧上。
                    ctx.request_repaint_after(std::time::Duration::from_millis(200));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.app_state.update.clear_applying();
                    self.app_state
                        .update
                        .fail("更新任务异常结束，请重试".to_owned());
                }
            }
        }

        let status = self.app_state.status_rx.borrow().clone();
        // 趋势线每秒采样一次（页面只读采样结果，不自己计时）。
        self.status_history.sample(&status, Instant::now());

        // 远程引擎就绪后安装帧通道（幂等）；引擎由后台运行时线程注入 AppState。
        let remote_manager = self.app_state.remote();
        // 一帧只取一次远程状态快照：托盘 tooltip、会话生命周期收敛与重连都基于它。
        let remote_state = remote_manager.as_ref().map(|m| m.snapshot());
        // 信任名单同步：引擎是运行时事实来源（审批弹窗勾选 / 移除 / 全部清除都改它），
        // 这里把变化回写 `gui.toml`。启动时 `spawn_runtime` 已先把 prefs 里的名单种回引擎，
        // 故首帧两边一致、不会把持久化数据清空。演示模式的合成状态不写偏好文件。
        if let Some(state) = remote_state.as_ref() {
            if !preview::enabled() && self.prefs.remote_trusted_peers != state.trusted_peers {
                self.prefs
                    .remote_trusted_peers
                    .clone_from(&state.trusted_peers);
                if let Err(e) = prefs::save(&self.prefs) {
                    tracing::warn!("信任对端列表保存失败：{e}");
                }
            }
        }
        let pending_id = remote_state
            .as_ref()
            .and_then(|s| s.pending_approval.as_ref().map(|p| p.session_id.clone()));
        self.refresh_tray(ctx, &status, pending_id.is_some());

        // ── v6 F3 托盘卡片：打开态 / 交互 / 动作入队都在 `tray_menu` 里自管（卡片由托盘
        //    线程直接唤起、由自己的视口回调渲染与入队，不靠本函数转交）；这里只负责把每帧的
        //    模型快照喂给它并保持隐藏的卡片 viewport 存活。
        // 演示 / 截图：到点自动弹一次卡片（锚点取屏幕右下角任务栏位置）。
        if crate::preview::demo_tray() {
            let at = *self
                .tray_demo_at
                .get_or_insert_with(|| Instant::now() + Duration::from_millis(1200));
            if Instant::now() >= at && !self.tray_demo_opened && !tray_menu::is_open() {
                self.tray_demo_opened = true;
                let ppp = ctx.pixels_per_point();
                // 显示器尺寸是逻辑点；模拟托盘图标在右下角（任务栏高度约 40 点）。
                let mon = ctx
                    .input(|i| i.viewport().monitor_size)
                    .unwrap_or(egui::vec2(1920.0, 1080.0));
                let x = (mon.x - 96.0) * ppp;
                let y = (mon.y - 36.0) * ppp;
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "演示锚点是屏幕内正数（0..约 8000），转 i32 不越界"
                )]
                let anchor = [
                    x as i32,
                    y as i32,
                    (24.0 * ppp) as i32,
                    (24.0 * ppp) as i32,
                ];
                tray_menu::request_open(anchor);
            }
        }
        {
            let owner_card = self.app_state.service_owner();
            let card_model = tray_menu::TrayCardModel {
                state: tray::TrayState::from_status_with_service(&status, owner_card),
                server: if status.server.is_empty() {
                    "未配置服务器".to_owned()
                } else {
                    status.server.clone()
                },
                client_name: status.client_name.clone(),
                active_tunnels: status.active_tunnels,
                rtt_ms: status.rtt_ms,
                allow_remote: self.tray_bridge.allow_remote(),
                allow_enabled: !owner_card.is_service(),
                service_text: service_ui::service_menu_text(self.service_ui.presence()),
                configured: !status.server.trim().is_empty(),
                pending_approval: pending_id.is_some(),
            };
            let monitor = ctx.input(|i| i.viewport().monitor_size);
            tray_menu::show_viewport(ctx, &card_model, monitor);
        }

        // 顶部 54px 自绘玻璃胶囊顶栏（v6 F3）+ 无边框窗口的 8 向缩放热区。
        self.show_title_bar(ctx);
        ui::widgets::window_resize_handles(ctx);
        // 悬浮玻璃活动栏（v6 F3；底部迷你卡要读连接态与服务归属）。
        self.show_nav(ctx, &status, self.app_state.service_owner());

        // 待确认请求首次出现：窗口可能已隐藏到托盘（见 `intercept_close`），安全提示绝不能
        // 静默超时，故强制显示并聚焦。仅在 None→Some 跳变时做，避免每帧与用户抢焦点。
        if pending_id.is_some() && self.last_pending_approval != pending_id {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            // 用户可能不在电脑前 / 窗口藏在托盘：除系统通知外再补一声短促提示音。
            if let Some(pending) = remote_state
                .as_ref()
                .and_then(|state| state.pending_approval.as_ref())
            {
                notify::alert(
                    "rust-tunnel — 有远程接入请求",
                    &format!(
                        "「{}」请求接入本机；45 秒内未确认将自动拒绝。",
                        pending.from_name
                    ),
                );
            }
        }
        self.last_pending_approval = pending_id;

        // 可用更新首次出现：与接入确认同理，窗口可能已隐藏到托盘，更新提示不能被
        // 静默错过。仅在版本变化时抢一次焦点，避免每帧与用户抢。
        let update_snapshot = self.app_state.update.snapshot();
        let offered_version = update_snapshot
            .available
            .as_ref()
            .map(|available| available.version.clone());
        if let Some(version) = offered_version.as_deref() {
            let skipped = self.prefs.update_skipped_version.as_deref() == Some(version);
            let first_time = self.last_update_version.as_deref() != Some(version);
            if first_time && !skipped && !update_snapshot.dismissed {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
        }
        self.last_update_version = offered_version;

        // 远程会话的每帧收敛（父窗口负责，因为它必须每帧都跑，而子窗口回调只在窗口存在时才跑）：
        // 安装按会话的帧通道工厂、槽位与会话列表对齐（开窗 / 关窗 / 断线重连 / 回收）、剪贴板
        // 同步与帧率结算。全部经 `SessionViews` 按 `session_id` 分槽，互不串台。
        let now = Instant::now();
        if let (Some(manager), Some(state)) = (remote_manager.as_ref(), remote_state.as_ref()) {
            if remote::window_bridge::split_enabled() {
                // 拆分模式：帧写入共享内存槽交给会话窗口子进程（不在本进程建会话视图纹理）。
                self.sessions
                    .install_external_factory(manager, self.window_host.sink_factory());
            } else {
                self.sessions.install_factory(ctx, manager);
            }
            let alerts = self
                .sessions
                .sync(manager, state, self.prefs.remote_auto_reconnect, now);
            // 自动重连次数用尽：每条放弃的槽位各提醒一次（状态机同帧回收槽位，不会重复弹）。
            for note in &alerts {
                notify::alert("rust-tunnel — 自动重连已放弃", note);
            }
        }
        // 演示模式下的会话窗口界面预设（正常启动为空操作）：只作用于焦点会话的视图。
        if let Some(active) = remote_state
            .as_ref()
            .and_then(|state| state.active.as_ref())
        {
            if let Some(view) = self.sessions.slot_view(&active.session_id) {
                let mut guard = view
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                preview::apply_view_flags(&mut guard);
            }
        }
        // 主窗口的会话切换快捷键（Ctrl+Tab 等）：与独立会话窗口里的那套共用键位口径。
        if let (Some(manager), Some(state)) = (remote_manager.as_ref(), remote_state.as_ref()) {
            handle_main_switch_shortcuts(ctx, &self.sessions, manager, state);
        }

        // 切页 fade（120ms，v2 §7）：检测页签变化 → 记下起始时刻，内容区 0.6→1.0 透明度。
        // 只在变化那一帧起动画；动画结束后清掉起始时刻，静止时不再重绘。
        let now_time = ctx.input(|i| i.time);
        if self.last_shown_tab != self.selected_tab {
            self.last_shown_tab = self.selected_tab;
            self.page_fade_start = Some(now_time);
        }
        let fade_t = self.page_fade_start.map_or(1.0, |start| {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "fade 进度落在 0..=1，转 f32 精度足够且不越界"
            )]
            let t = ((now_time - start) / f64::from(ui::motion::dur::HOVER)).clamp(0.0, 1.0) as f32;
            t
        });
        if self.page_fade_start.is_some() {
            if fade_t >= 1.0 {
                self.page_fade_start = None;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(16));
            }
        }

        let mut remote_actions = ui::remote::RemoteTabActions::default();
        let mut status_quick: Option<ui::status::QuickAction> = None;
        let mut local_control = ui::remote::LocalControlActions::default();
        let mut update_action: Option<ui::update::UpdateAction> = None;
        let mut settings_nav: Option<ui::settings::SettingsNav> = None;
        let settings = &mut self.settings;
        let service_ui = &mut self.service_ui;
        let logs_state = &mut self.logs_state;
        let map_state = &mut self.map_state;
        let settings_page = &mut self.settings_page;
        let remote_page = &mut self.remote_page;
        let prefs_mut = &mut self.prefs;
        let status_history = &self.status_history;
        let sessions_ui = Arc::clone(&self.sessions);
        let app_state = &self.app_state;
        egui::CentralPanel::default()
            .frame(ui::theme::page_frame(ctx.style().as_ref()))
            .show(ctx, |ui| {
                // v6 F3 极光背景（与标题栏同一函数同一整屏矩形；被本面板层裁剪）。
                let bg_p = ui::theme::palette(ui.style());
                ui::theme::paint_main_backdrop(ui.painter(), ctx.screen_rect(), &bg_p);
                // v6 F3：内容区从活动栏右侧起（左 240 / 右 16 / 底 16 / 顶 8）。
                let panel = ui.max_rect();
                let inner = egui::Rect::from_min_max(
                    egui::pos2(
                        panel.left() + ui::theme::CONTENT_LEFT,
                        panel.top() + ui::theme::CONTENT_TOP_GAP,
                    ),
                    egui::pos2(
                        panel.right() - ui::theme::CONTENT_RIGHT,
                        panel.bottom() - ui::theme::CONTENT_BOTTOM,
                    ),
                );
                let mut content = ui.new_child(egui::UiBuilder::new().max_rect(inner));
                let ui = &mut content;
                if fade_t < 1.0 {
                    ui.set_opacity(ui::motion::lerp(0.6, 1.0, fade_t));
                }
                // 被控横幅常驻所有 Tab 顶部：无论用户切到哪个页都能看到并随时中断。
                ui::remote::controlled_banner(ui, remote_manager.as_ref());
                match self.selected_tab {
                    0 => ui::status::show(
                        ui,
                        &status,
                        app_state.service_owner(),
                        status_history,
                        &mut status_quick,
                    ),
                    1 => ui::mappings::show(ui, &status, map_state),
                    2 => {
                        remote_actions = ui::remote::show(
                            ui,
                            &sessions_ui,
                            remote_manager.as_ref(),
                            remote_page,
                            ui::remote::PeerHighlights {
                                favorites: &prefs_mut.remote_favorite_peers,
                                recent: &prefs_mut.remote_recent_peers,
                            },
                        );
                    }
                    3 => {
                        // 设置页自带「页头 + 左分类栏 + 滚动内容」，调用方不再包 ScrollArea。
                        let outcome = ui::settings::show(
                            ui,
                            settings_page,
                            settings,
                            app_state,
                            prefs_mut,
                            remote_manager.as_ref(),
                            service_ui,
                            app_state.update.as_ref(),
                        );
                        if outcome.prefs_changed {
                            if let Err(e) = prefs::save(prefs_mut) {
                                tracing::warn!("GUI 偏好保存失败：{e}");
                            }
                        }
                        if outcome.update_action.is_some() {
                            update_action = outcome.update_action;
                        }
                        // 本机被控（设置 › 远程 顶部卡片）的操作态动作：统一由 `main` 应用。
                        local_control = outcome.local_control;
                        // 主题 / 强调色由 `main` 统一应用（设置页不碰全局样式）。
                        settings_nav = outcome.nav;
                    }
                    4 => ui::logs::show(ui, &app_state.log_buffer, logs_state),
                    _ => {}
                }
            });
        // 快捷操作（状态页页头玻璃药丸）带回的动作。
        if let Some(action) = status_quick {
            match action {
                ui::status::QuickAction::Reconnect => {
                    self.app_state
                        .reconnect_requested
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                ui::status::QuickAction::Remote => self.selected_tab = 2,
                ui::status::QuickAction::Settings => self.selected_tab = 3,
                ui::status::QuickAction::Logs => self.selected_tab = 4,
            }
        }
        // 「远程」页页头的「被控设置」入口：跳 设置 › 远程（本机被控卡片所在页）。
        if remote_actions.open_local_settings {
            self.selected_tab = 3;
            self.settings_page = ui::settings::SettingsPage::Remote;
        }
        // 本机被控（设置 › 远程 顶部卡片）的操作态动作：同步引擎 / 托盘并落盘。
        if let Some(on) = local_control.allow_remote {
            self.apply_allow_remote(on);
        }
        // 设置页带回来的界面级动作：主题 / 强调色变化要重算全局样式。
        if let Some(nav) = settings_nav {
            match nav {
                ui::settings::SettingsNav::Restyle => {
                    apply_theme(ctx, self.prefs.theme, self.prefs.accent_source);
                }
            }
            // 样式在本帧已经画完之后才换：立刻重绘一帧，别让用户看到一帧旧配色。
            ctx.request_repaint();
        }
        if let Some(policy) = local_control.approval_policy {
            self.apply_approval_policy(policy);
        }
        if let Some(on) = local_control.auto_lock_on_disconnect {
            self.apply_auto_lock_on_disconnect(on);
        }
        if let Some(peer) = remote_actions.toggle_favorite.take() {
            prefs::toggle_favorite_peer(&mut self.prefs.remote_favorite_peers, &peer);
            if let Err(e) = prefs::save(&self.prefs) {
                tracing::warn!("收藏对端保存失败：{e}");
            }
        }
        if let Some(peer) = remote_actions.connected_peer.take() {
            prefs::note_recent_peer(&mut self.prefs.remote_recent_peers, &peer);
            if let Err(e) = prefs::save(&self.prefs) {
                tracing::warn!("最近连接记录保存失败：{e}");
            }
        }
        // macOS 授权后的「立即重启」：以原参数拉起新进程后退出当前进程。拉起失败只记日志、
        // 不置 should_exit——当前窗口保持可用，用户还能手动退出再打开。
        if local_control.restart_app {
            match relaunch_current_app() {
                Ok(()) => {
                    tracing::info!("授权后立即重启应用");
                    self.app_state
                        .should_exit
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Err(err) => tracing::warn!(error = %err, "重启应用失败"),
            }
        }
        // 更新弹窗与接入确认一样常驻所有 Tab 之上；设置页里的按钮优先于弹窗。
        let modal_action = ui::update::modal(
            ctx,
            self.app_state.update.as_ref(),
            self.prefs.update_skipped_version.as_deref(),
        );
        if let Some(action) = update_action.take().or(modal_action) {
            self.apply_update_action(action, ctx);
        }
        // 接入确认弹窗常驻所有 Tab 之上（与 `controlled_banner` 同理）。
        ui::remote::approval_modal(ctx, &mut self.approval_remember, remote_manager.as_ref());

        // 独立会话窗口本体：拆分模式下由子进程桥（`WindowHost::tick`）拉起/驱动独立进程的
        // wgpu 会话窗口；进程内模式（macOS / `RUST_TUNNEL_SESSION_WINDOW=inline`）仍在本进程
        // 注册延迟视口。
        if remote::window_bridge::split_enabled() {
            if let (Some(manager), Some(state)) = (remote_manager.as_ref(), remote_state.as_ref()) {
                self.window_host.tick(ctx, &self.sessions, state, manager);
            }
        } else if let Some(manager) = remote_manager.as_ref() {
            ui::session_window::show(ctx, &self.sessions, &remote::frontend::ui_state_source(manager));
        }

        self.sync_display_prefs();

        // 主窗口**不做固定节拍重绘**（macOS 上持续呈现会把 Metal 呈现池钉在 ~90 MB 脏内存）。
        // 后台状态变化由 `ui-wake` 线程调 `ctx.request_repaint()` 叫醒（见 `spawn_ui_wake_pump`），
        // 交互/动画由 egui 自身请求重绘；这里只在**有界在途操作**期间做短周期轮询。
        let update_snapshot = self.app_state.update.snapshot();
        if update_snapshot.download.is_some() {
            // 下载进度要连续刷新（有界：下载结束即停）。
            ctx.request_repaint_after(Duration::from_millis(120));
        } else {
            // 自动更新检查是 6 小时级的慢定时：只排**下一次到期**的单次唤醒（一帧，不构成
            // 周期轮询），到点 `maybe_check` 才会发检查请求；空闲期间不产生持续帧。
            if self.prefs.update_auto_check && update_snapshot.supported {
                ctx.request_repaint_after(update::UPDATE_CHECK_INTERVAL);
            }
            if self.service_ui.in_flight().is_some() {
                // 服务操作（--install 等）在途：结果要靠 `poll` 才被看到（有界：操作结束即停）。
                ctx.request_repaint_after(Duration::from_millis(300));
            }
        }
    }
}

/// 构造远程控制引擎的选项。
///
/// GUI 与无头实例（`--instance`）的开关、平台实现与目录来源都不同，故集中在这里传入，
/// 免得 `build_remote_manager` 的形参表越拉越长。
#[expect(
    clippy::struct_excessive_bools,
    reason = "这些开关一一对应 `GuiPrefs` / `host.toml` 的键，拆成状态机只会让调用点更难读"
)]
struct ManagerOptions {
    /// 初始是否允许被远程控制。
    enabled: bool,
    /// 接入确认策略。
    approval_policy: ApprovalPolicy,
    /// 被控端会话结束后是否自动锁定屏幕（GUI 取自 `GuiPrefs`，实例取自 `host.toml`）。
    auto_lock_on_disconnect: bool,
    /// 被控端是否允许对端请求原生分辨率（4K）编码（仅硬件 H.264/H.265 生效）。
    allow_native_resolution: bool,
    /// 控制端：是否优先协商 H.265/HEVC（会话开始时读取）；不可用则自动回退 H.264/VP9。
    controller_prefer_h265: bool,
    /// 控制端：是否优先请求 4:4:4（文字优先）；优先级高于 `controller_prefer_h265`。
    controller_prefer_444: bool,
    /// 被控端：是否允许对端请求 4:4:4（关闭后对端请求被忽略，回退 H.265/H.264）。
    allow_444: bool,
    /// 中继会话是否自动尝试升级到 P2P 打洞（协议 v12 会话内路径迁移）。
    ///
    /// GUI 取自偏好；无人值守实例恒 `true`（它不发起会话，只在对端请求时配合）。
    punch_migration: bool,
    /// 平台实现模式（**必须在构造期选定**，见 [`remote::PlatformMode`]）。
    platform_mode: remote::PlatformMode,
    /// 被控端共享目录（`None` = 不接受文件请求）。
    share_dir: Option<PathBuf>,
    /// 控制器下载文件的落盘目录。
    download_dir: PathBuf,
    /// 控制端会话开始时是否请求转发声音（GUI 取自偏好；实例没有控制器，恒 `false`）。
    audio_enabled: bool,
    /// 被控端是否允许转发声音（GUI 取自偏好；实例取自 `host.toml`）。
    audio_allowed: bool,
    /// 控制端本地播放音量（0–100）。
    audio_volume: u8,
}

/// 构造远程控制引擎（配置就绪后调用一次）。
///
/// `displays` 传 1 只是安装平台实现前的占位——[`remote::install_platform`] 之后
/// 引擎以 `ScreenSource::displays()` 为准。`approval_policy` 取自持久化偏好（GUI）或
/// `host.toml`（实例），决定被控端是直接接受还是每次弹窗确认。
///
/// 返回引擎本身与会话收尾钩子（仅实例模式有；GUI 为 `None`）。
fn build_remote_manager(
    config: &ClientConfig,
    opts: ManagerOptions,
) -> (Arc<RemoteManager>, Option<Arc<dyn remote::SessionRelease>>) {
    let establisher = Arc::new(remote::LazyTransport::new(config.server.clone()));
    // Windows 上探测 NVENC/MFT 的 H.264 与 H.265 编解码器；缺失的组合让协商按
    // H.265 → H.264 → VP9 逐级回退。其他平台四个都是 `None`。
    //
    // **解码器一律不在启动时探测**：能力探测会真实创建 `MSH264DecoderMFT` /
    // `MSH265DecoderMFT` 再丢弃，Intel 驱动下这份内存不回收（实测两者叠加约 43 MB
    // working set，占实例启动占用的绝大部分）。无人值守实例永远不发起控制、根本用不到；
    // GUI 则改为**惰性**——由引擎在第一次构造控制器会话配置时才调一次
    // `lazy_decoder_factories`（见 `RemoteManager::controller_decoder_factories`），
    // 纯被控用户因此完全不付这份钱。编码器探测照旧（被控端需要 H.264/H.265 编码）。
    let remote::HardwareFactories {
        h264_encoder: h264_encoder_factory,
        h264_decoder: _,
        h265_encoder: h265_encoder_factory,
        h265_decoder: _,
    } = remote::hardware_factories_with_decoders(false);
    let lazy_decoder_factories = if matches!(
        opts.platform_mode,
        remote::PlatformMode::Instance | remote::PlatformMode::LoginWindow
    ) {
        None
    } else {
        Some(remote::lazy_decoder_probe())
    };
    let audio = remote::audio_endpoints();
    let manager = RemoteManager::new(RemoteManagerConfig {
        server_host: config.server.clone(),
        self_client_name: config.name.clone().unwrap_or_default(),
        platform: remote::platform_name().to_owned(),
        displays: 1,
        enabled: opts.enabled,
        approval_policy: opts.approval_policy,
        establisher,
        allow_native_resolution: opts.allow_native_resolution,
        encode: EncodeOptions::default(),
        share_dir: opts.share_dir,
        download_dir: opts.download_dir,
        // Windows 硬件编解码实现由 `remote::win_video` 注入；其他平台保持 VP9。
        h264_encoder_factory,
        // 解码器工厂启动时恒为 `None`，由 `lazy_decoder_factories` 在首次控制会话时填充。
        h264_decoder_factory: None,
        h265_encoder_factory,
        h265_decoder_factory: None,
        lazy_decoder_factories,
        // 控制端请求（会话开始时读取）：H.265 优先；任一侧缺能力或环境变量禁用则回退 H.264/VP9。
        controller_prefer_h265: opts.controller_prefer_h265,
        // 控制端请求（会话开始时读取）：文字优先请求 4:4:4；对端未允许/能力不足时自动回退。
        controller_prefer_444: opts.controller_prefer_444,
        // 被控端上限：关闭后忽略对端的 4:4:4 请求，照常协商 H.265/H.264。
        allow_444: opts.allow_444,
        // 音频：Windows 上同时注入采集源与播放器；其它平台为空（引擎会向对端上报不可用）。
        // 是否真的开始转发由控制端 `SetAudioEnabled` 驱动，构造这里不打开设备。
        audio_source: audio.source,
        audio_sink: audio.sink,
        audio_enabled: opts.audio_enabled,
        audio_allowed: Arc::new(AtomicBool::new(opts.audio_allowed)),
        // 会话内路径迁移：中继会话后台尝试打洞，成功后无缝换流（见 `crates/remote` 的
        // `migrate` 模块）。`always_use_relay` 时建立器自己会拒绝，不必在这里判断。
        punch_migration: opts.punch_migration,
    });
    // 自动锁屏偏好不在 `RemoteManagerConfig` 里（那个结构是数据面/平台参数），构造后单独设置。
    manager.set_auto_lock_on_disconnect(opts.auto_lock_on_disconnect);
    // 播放音量同理：它是本地增益，直接作用于已注入的 AudioSink。
    manager.set_audio_volume(u32::from(opts.audio_volume));
    // 平台实现在这里**一次性**选定：引擎受理会话时就把 `Arc<dyn ScreenSource>` /
    // `Arc<dyn InputSink>` 克隆走了，之后 `install_platform` 再覆盖对已建立的会话无效。
    let release = remote::install_platform(&manager, opts.platform_mode);
    (manager, release)
}

/// GUI 路径的引擎选项：共享目录固定为「下载」目录下的 `rust-tunnel-share`——可见、易找，
/// 且与用户的个人目录隔离（用户要换目录只需在这里改一处）。
#[expect(
    clippy::fn_params_excessive_bools,
    clippy::too_many_arguments,
    reason = "参数与 `GuiPrefs` 的开关一一对应，打包成结构体只会让调用点多一层样板"
)]
fn gui_manager_options(
    enabled: bool,
    approval_policy: ApprovalPolicy,
    auto_lock_on_disconnect: bool,
    allow_native_resolution: bool,
    controller_prefer_h265: bool,
    controller_prefer_444: bool,
    allow_444: bool,
    punch_migration: bool,
    audio_enabled: bool,
    audio_allowed: bool,
    audio_volume: u8,
) -> ManagerOptions {
    ManagerOptions {
        enabled,
        approval_policy,
        auto_lock_on_disconnect,
        allow_native_resolution,
        controller_prefer_h265,
        controller_prefer_444,
        allow_444,
        punch_migration,
        platform_mode: remote::PlatformMode::Gui,
        share_dir: Some(remote::share_dir()),
        download_dir: remote::download_dir(),
        // 偏好接线：控制端是否请求声音、被控端是否允许采集。
        audio_enabled,
        audio_allowed,
        audio_volume,
    }
}

#[allow(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    clippy::items_after_statements,
    clippy::map_unwrap_or,
    reason = "GUI 托盘启动编排，一次性初始化链路拆分无益；开关参数与 prefs 一一对应"
)]
fn spawn_runtime(
    app_state: Arc<app::AppState>,
    status_tx: Arc<tokio::sync::watch::Sender<ClientStatus>>,
    log_buffer: Arc<LogBuffer>,
    reconnect_flag: Arc<AtomicBool>,
    initial_allow_remote: bool,
    initial_approval: ApprovalPolicy,
    initial_auto_lock: bool,
    initial_allow_native_resolution: bool,
    initial_controller_prefer_h265: bool,
    initial_controller_prefer_444: bool,
    initial_allow_444: bool,
    initial_punch_migration: bool,
    initial_audio_enabled: bool,
    initial_audio_allowed: bool,
    initial_audio_volume: u8,
    initial_trusted_peers: Vec<String>,
) {
    std::thread::spawn(move || {
        // 显式钉住 worker 数（与 `instance.rs` 的 `INSTANCE_WORKER_THREADS` 同一个理由）：
        // 默认按核数起线程（20 核机器 = 20 个 worker + 各自栈与调度器状态）。这里的工作
        // （控制通道、隧道转发、远程控制引擎、更新）几乎全是等 I/O，采集/编码/注入都在
        // `spawn_blocking` 池上（按需增长）。4 个 worker 足够覆盖同时活跃的会话。
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(GUI_WORKER_THREADS)
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                tracing::error!("无法创建 tokio 运行时: {e}");
                return;
            }
        };
        // GUI 初始化：先把磁盘配置写入 AppState.config 供状态面板"服务器/客户端名"即时回显
        fn fill_keyring(c: &mut ClientConfig) {
            if c.password.is_empty() {
                let cname = c.name.as_deref().unwrap_or("");
                if let Some(pw) = config_store::read_password_from_keyring(&c.server, cname) {
                    c.password = pw;
                }
            }
        }
        let mut bootstrap = config_store::load_effective();
        if let Some(ref mut c) = bootstrap {
            fill_keyring(c);
            app_state.set_config(Some(c.clone()));
            let mut s = app_state.status_rx.borrow().clone();
            s.server.clone_from(&c.server);
            s.client_name = c.name.clone().unwrap_or_default();
            s.version = env!("CARGO_PKG_VERSION").to_string();
            let _ = app_state.status_tx.send(s);
        }
        // GUI 全局日志初始化：立即可见（否则日志面板在首次连接前为空）
        {
            use rust_tunnel_client::log_buffer::LogBuffer as LB;
            use rust_tunnel_common::init_logging_with_layers;
            use tracing_subscriber::filter::filter_fn;
            use tracing_subscriber::Layer as _;
            let lb: Arc<LB> = log_buffer.clone();
            // 必须用进程级共享 layer 注册：run_client_inner 内部复用同一实例做
            // sender 热替换（日志上报服务端）；另建实例会导致其收不到事件、
            // 且每次重连泄漏一个日志转发任务。
            let layer = rust_tunnel_client::control::shared_log_layer();
            layer.set_log_buffer(lb);
            // 用当前 log 级别（若有配置否则 info）初始化；重复 init 内部 try_init 会静默忽略
            let lvl = bootstrap.as_ref().map(|c| c.log.as_str()).unwrap_or("info");
            // 延迟诊断专用文件 sink：普通 GUI 只有 stdout + 500 条环形缓冲（会被正常日志滚掉），
            // 故把 `target == "latency"` 的行另存一份。**首次写入才创建文件**——没开延迟日志
            // 时不会留下一个空文件。
            let latency_layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(LatencyFileWriter::new(
                    latency_log_path(),
                )))
                .with_filter(filter_fn(|meta| meta.target() == "latency"));
            init_logging_with_layers(lvl, layer, latency_layer);
            tracing::info!("GUI 已启动");
            tracing::info!("配置路径: {}", config_store::default_path().display());
        }
        rt.block_on(async move {
            // 自更新桥接：控制通道读循环把 `ClientUpdate*` 交给它；GUI 侧从 AppState 读同一份。
            let update_bridge = Arc::clone(&app_state.update);
            // 初始配置：优先 GUI 默认路径，其次 CLI env/TOML
            let mut config = if let Some(c) = config_store::load_from_default_path() {
                c
            } else if let Some(c) = config_store::load_cli_fallback() {
                c
            } else {
                tracing::warn!("no config: waiting for settings");
                // 无配置时保持离线，等待用户在设置 Tab 保存
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if reconnect_flag.load(std::sync::atomic::Ordering::SeqCst) {
                        reconnect_flag.store(false, std::sync::atomic::Ordering::SeqCst);
                        if let Some(c) = config_store::load_from_default_path() {
                            break c;
                        }
                        if let Some(c) = config_store::load_cli_fallback() {
                            break c;
                        }
                    }
                }
            };

            // 钥匙串回填：若密码为空且钥匙串有值则回填
            if config.password.is_empty() {
                let cname = config.name.as_deref().unwrap_or("");
                if let Some(pw) = config_store::read_password_from_keyring(&config.server, cname) {
                    config.password = pw;
                }
            }

            // 远程控制引擎：配置就绪后构造一次，安装平台实现（截屏/注入），注入 AppState
            // 供 GUI 读取，桥接交给控制通道。构造在此（而非 main）是因为 server_host /
            // 客户端名要等磁盘配置加载完；无配置时上面的循环会先等到配置。
            let (remote_manager, _release) = build_remote_manager(
                &config,
                gui_manager_options(
                    initial_allow_remote,
                    initial_approval,
                    initial_auto_lock,
                    initial_allow_native_resolution,
                    initial_controller_prefer_h265,
                    initial_controller_prefer_444,
                    initial_allow_444,
                    initial_punch_migration,
                    initial_audio_enabled,
                    initial_audio_allowed,
                    initial_audio_volume,
                ),
            );
            // 把持久化的信任名单种回引擎——必须在 `set_remote` **之前**：GUI 首帧就会拿引擎
            // 快照回写 prefs，若引擎此时还是空名单，会把用户持久化的信任清空。
            for name in initial_trusted_peers {
                remote_manager.trust_peer(name);
            }
            app_state.set_remote(Arc::clone(&remote_manager));

            // 身份归属监督：Windows 服务在跑时本进程**不注册**（服务端按客户端名唯一，
            // 同名注册会互相踢，表现为「远程控制每隔几秒掉一次」）。非 Windows 上
            // `start_watch` 恒返回 `None`，下面的循环退化为今天的「一次 run_client_loop」。
            let owner_rx = service_watch::start_watch(Arc::clone(&app_state.service_owner_tx));
            // 「是否已因服务接管而被动」：只在**进入**被动时广播一次状态。UI 的 watch 接收端
            // 会保留最后一次值，一次就够——每 2 秒 tick 都 send 只会白白刷屏。
            let mut passive = false;
            loop {
                let owner = owner_rx
                    .as_ref()
                    .map_or(IdentityOwner::Gui, |rx| *rx.borrow());
                if owner.is_service() {
                    if !passive {
                        // 服务实例承载本机被控身份：本窗口切到「仅控制端」模式，
                        // 用独立身份继续在线（仍可远程其他机器）。
                        remote_manager.set_controller_only(true);
                        publish_passive_status(&status_tx);
                        passive = true;
                    }
                    match run_client_loop(
                        config.clone(),
                        Some(Arc::clone(&status_tx)),
                        Some(Arc::clone(&log_buffer)),
                        Some(Arc::clone(&reconnect_flag)),
                        Arc::clone(&remote_manager),
                        Some(Arc::clone(&update_bridge)),
                        owner_rx.clone(),
                        LoopMode::Controller,
                    )
                    .await
                    {
                        // 控制端连接不可重连（如服务端拒绝）：稍后重试，不退出整个运行时。
                        LoopExit::Unrecoverable => {
                            tracing::warn!("控制端连接不可重连，5 秒后重试");
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                        // 服务停止／被卸载：回到外层重新评估归属，恢复本窗口正常身份。
                        LoopExit::YieldedToService => {}
                    }
                    continue;
                }
                // 服务已停（或从没装）：本窗口重新接管，恢复正常身份再注册。
                if passive {
                    passive = false;
                    remote_manager.set_controller_only(false);
                }
                match run_client_loop(
                    config.clone(),
                    Some(Arc::clone(&status_tx)),
                    Some(Arc::clone(&log_buffer)),
                    Some(Arc::clone(&reconnect_flag)),
                    Arc::clone(&remote_manager),
                    Some(Arc::clone(&update_bridge)),
                    owner_rx.clone(),
                    LoopMode::Client,
                )
                .await
                {
                    // 注册被拒等不可重连的失败：就此停下，不再进循环（避免热重试）。
                    LoopExit::Unrecoverable => break,
                    LoopExit::YieldedToService => {
                        // 服务接管：通知一次。本函数只被 GUI 路径调用，通知有人看得到。
                        notify::send("rust-tunnel", "无人值守模式已开启，本窗口转为控制端在线");
                        tracing::warn!("无人值守后台实例已接管本机被控身份，本窗口转为仅控制端");
                    }
                }
            }
        });
    });
}

/// 主窗口重绘唤醒泵：后台状态变化 → `ctx.request_repaint()`（事件驱动，替代固定节拍重绘）。
///
/// # 为什么必须事件驱动
///
/// macOS 上只要主窗口按固定节拍持续呈现（哪怕 1 秒才一帧），Metal 呈现池就会常驻约
/// 90 MB 脏内存（`Owned physical footprint (unmapped) (graphics)`）——最小 eframe 空窗口
/// 实测：不重绘 82 MB、每秒重绘 176 MB。主窗口因此**不再定时轮询**，改由本线程在状态
/// 真正变化时叫醒：状态广播 / 身份归属 / 日志环 / 远程引擎快照 / 更新桥接。
///
/// 后台以 150 ms 粒度做廉价检查（watch `has_changed`、原子版本号、小快照比较），
/// 只有确有变化才请求重绘；空闲时窗口不出帧，系统会回收呈现池。
fn spawn_ui_wake_pump(app_state: &Arc<app::AppState>) {
    let state = Arc::clone(app_state);
    let spawned = std::thread::Builder::new()
        .name("ui-wake".to_owned())
        .spawn(move || {
            let mut status_rx = state.status_rx.clone();
            let mut owner_rx = state.service_owner_rx.clone();
            // 初始值视为「已看过」：启动首帧由 eframe 自己绘制。
            let _ = status_rx.borrow_and_update();
            let _ = owner_rx.borrow_and_update();
            let mut remote_rx: Option<tokio::sync::watch::Receiver<RemoteUiState>> = None;
            let mut last_logs = state.log_buffer.revision();
            let mut last_update = state.update.snapshot();
            loop {
                std::thread::sleep(Duration::from_millis(150));
                let mut dirty = false;
                if status_rx.has_changed().unwrap_or(false) {
                    let _ = status_rx.borrow_and_update();
                    dirty = true;
                }
                if owner_rx.has_changed().unwrap_or(false) {
                    let _ = owner_rx.borrow_and_update();
                    dirty = true;
                }
                if remote_rx.is_none() {
                    let attached = state.remote().map(|manager| manager.status());
                    if let Some(mut rx) = attached {
                        // 订阅起点记为已读；引擎就绪本身也是 UI 要看的（能力/被控开关/
                        // 信任名单首帧回显），因此立刻叫醒一次。
                        let _ = rx.borrow_and_update();
                        remote_rx = Some(rx);
                        dirty = true;
                    }
                }
                if let Some(rx) = remote_rx.as_mut() {
                    if rx.has_changed().unwrap_or(false) {
                        let _ = rx.borrow_and_update();
                        dirty = true;
                    }
                }
                let logs = state.log_buffer.revision();
                if logs != last_logs {
                    last_logs = logs;
                    dirty = true;
                }
                let update = state.update.snapshot();
                if update != last_update {
                    last_update = update;
                    dirty = true;
                }
                if dirty {
                    state.request_repaint();
                }
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("UI 唤醒线程启动失败（状态变化可能不会立即刷新）：{e}");
    }
}

/// 控制通道循环的退出原因（见 [`run_client_loop`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopExit {
    /// 不可重连的失败（注册被拒等）——调用方应停止，不要再进循环。
    Unrecoverable,
    /// 身份归属切换：普通模式表示服务接管（让出身份），仅控制端模式表示服务停止
    /// （交还身份）。调用方重新评估归属即可。
    YieldedToService,
}

/// 控制通道注册模式（[`LoopMode`]）：普通客户端，或以「仅控制端」身份接入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoopMode {
    /// 普通客户端：承载本机客户端身份。
    Client,
    /// 仅控制端：不占用客户端身份，只收发远控信令（服务实例承载被控身份期间）。
    Controller,
}

/// 服务接管身份时广播一次过渡状态：连接置为断开，等控制端连接建立后由控制循环写回已连接。
///
/// 状态面板与托盘都读这条 `watch`。不再写 `last_error`——服务接管不是错误，
/// 状态页顶部有专门的归属说明横幅。
fn publish_passive_status(status_tx: &tokio::sync::watch::Sender<ClientStatus>) {
    let mut s = status_tx.borrow().clone();
    s.connected = false;
    s.last_error = None;
    let _ = status_tx.send(s);
}

/// 等到身份归属进入期望的一侧（普通模式等「服务接管」；仅控制端模式等「服务停止」）。
///
/// 供 [`run_client_loop`] 的 `select!` 用：控制通道是一条长命 future，归属变化时必须能
/// 立刻把它打断，而不是等它自己断线。
///
/// **发送端被丢弃时永不 resolve**：那意味着监督方没了，而不是归属变化——若让它 resolve，
/// 一次通道关闭就会被误判成让出，本进程会永远停在错误状态。故用 `pending()` 挂住。
async fn wait_for_owner(rx: &mut tokio::sync::watch::Receiver<IdentityOwner>, want_service: bool) {
    loop {
        // 先 `borrow_and_update` 再 `changed`：watch 的经典用法——否则会立刻被当前值唤醒成
        // 「已变化」，而其实什么都没变。
        if rx.borrow_and_update().is_service() == want_service {
            return;
        }
        if rx.changed().await.is_err() {
            // 发送端已丢弃：挂住，永不 resolve（见上）。
            std::future::pending::<()>().await;
        }
    }
}

/// 控制通道重连循环（**GUI 与无头实例共用**）。
///
/// GUI 传 `status_tx` / `log_buffer` / `reconnect_flag` 三者；无头实例（`--instance`）三者
/// 全传 `None`——没有状态面板、没有托盘「重连」按钮，也不需要把日志塞进环形缓冲。
///
/// **`status_tx` 是否为 `Some` 同时充当「GUI 模式」判据**：只有 GUI 才弹系统通知
/// （SYSTEM 会话里的通知没人看得到，且 `notify-rust` 在无桌面上下文下会失败）。
///
/// `service_owner` 是服务状态轮询任务的接收端：`Some` 时本循环在**连接期间**与
/// **退避等待期间**都会盯着它。`LoopMode::Client` 下服务接管就立刻返回
/// [`LoopExit::YieldedToService`] 把身份让给服务实例；`LoopMode::Controller` 下
/// 服务停止就返回（交还身份）。无头实例与非 Windows 传 `None`，行为与从前逐字节一致。
#[allow(
    clippy::too_many_lines,
    reason = "重连状态机（成功 / 不可重连 / 可重连 + 可中断退避 + 服务让出）整体可读性优于拆散"
)]
#[allow(
    clippy::too_many_arguments,
    reason = "GUI 启动编排的既有形态：循环所需句柄虽多，但都是同一生命周期的共享状态"
)]
pub(crate) async fn run_client_loop(
    mut config: ClientConfig,
    status_tx: Option<Arc<tokio::sync::watch::Sender<ClientStatus>>>,
    log_buffer: Option<Arc<LogBuffer>>,
    reconnect_flag: Option<Arc<AtomicBool>>,
    remote_manager: Arc<RemoteManager>,
    update_bridge: Option<Arc<update::UpdateBridge>>,
    mut service_owner: Option<tokio::sync::watch::Receiver<IdentityOwner>>,
    mode: LoopMode,
) -> LoopExit {
    let gui = status_tx.is_some();
    let mut policy = ReconnectPolicy::new();
    // 是否成功连上过：决定失败时要不要弹「已断开」系统通知。启动即连不上时不弹——
    // 否则既骚扰用户（本来就没连上，何来「断开」），又会触发 macOS XProtect 扫通知脚本
    // 常驻十几 MB 的规则缓存。由独立任务盯 `status_tx.connected` 置位（连接期间本循环在
    // `await`，自己看不到状态翻转）。
    let ever_connected = Arc::new(AtomicBool::new(false));
    if let Some(tx) = &status_tx {
        let mut rx = tx.subscribe();
        let flag = Arc::clone(&ever_connected);
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                if rx.borrow_and_update().connected {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
        });
    }
    // 普通模式等「服务接管」就立刻让出；仅控制端模式等「服务停止」交还身份。
    let wait_service = mode == LoopMode::Client;

    loop {
        let cfg = config.clone();
        // 控制通道读循环把远程变体交给引擎，上行经桥接回写同一条通道。
        let bridge = Some(remote_manager.bridge());
        // 自更新桥接：重连时由控制循环热替换上行发送端；无头实例传 `None`。
        let update: Option<Arc<dyn rust_tunnel_common::ClientUpdateBridge>> = update_bridge
            .as_ref()
            .map(|bridge| Arc::clone(bridge) as Arc<dyn rust_tunnel_common::ClientUpdateBridge>);
        // 连接期间与「归属变化」竞速：服务一起来/一停就立刻让出，不等控制通道自己断。
        // 无 `service_owner`（非 Windows / 无头实例）时走原来的纯 await 路径。
        let mut yielded = false;
        let run = async {
            match mode {
                LoopMode::Client => {
                    rust_tunnel_client::control::run_client_with_status(
                        cfg,
                        status_tx.clone(),
                        log_buffer.clone(),
                        bridge,
                        update,
                    )
                    .await
                }
                LoopMode::Controller => {
                    rust_tunnel_client::control::run_controller_with_status(
                        cfg,
                        status_tx.clone(),
                        log_buffer.clone(),
                        bridge,
                        update,
                    )
                    .await
                }
            }
        };
        let res = match &mut service_owner {
            Some(rx) => {
                tokio::select! {
                    r = run => r,
                    () = wait_for_owner(rx, wait_service) => {
                        yielded = true;
                        Ok(())
                    }
                }
            }
            None => run.await,
        };

        if yielded {
            if wait_service {
                tracing::warn!("服务已接管客户端身份，控制通道让出");
            } else {
                tracing::info!("服务已停止，控制端连接让出以恢复本窗口身份");
            }
            return LoopExit::YieldedToService;
        }

        match res {
            Ok(()) => {
                policy.reset();
                tracing::warn!("控制通道已关闭，准备重连");
            }
            Err(e) if !ReconnectPolicy::should_reconnect(&e) => {
                tracing::error!("注册被拒（不可重连）：{e}");
                if gui {
                    notify::send("rust-tunnel", &format!("注册被拒：{e}"));
                }
                // 标记错误到 status 供面板展示
                if let Some(tx) = &status_tx {
                    let mut s = tx.borrow().clone();
                    s.last_error = Some(e.to_string());
                    let _ = tx.send(s);
                }
                // 不可重连：就此停下，交由调用方决定（GUI 路径据此不再进循环）。
                break;
            }
            Err(e) => {
                tracing::warn!("连接错误：{e}");
                if let Some(tx) = &status_tx {
                    let mut s = tx.borrow().clone();
                    s.connected = false;
                    s.last_error = Some(e.to_string());
                    let _ = tx.send(s);
                }
                if ever_connected.swap(false, std::sync::atomic::Ordering::SeqCst) && gui {
                    notify::send("rust-tunnel", &format!("已断开：{e}"));
                }
            }
        }

        let backoff = policy.next_backoff();
        tracing::info!("{backoff}s 后重连…");

        // 可中断的退避等待：托盘「重连」立即打断；无头实例没有这个入口，纯退避。
        let mut waited = 0u64;
        while waited < backoff {
            tokio::time::sleep(Duration::from_secs(1)).await;
            // 服务在这一秒里起来/停了就立刻让出——绝不空等完 60 秒退避。
            if service_owner
                .as_ref()
                .is_some_and(|rx| rx.borrow().is_service() == wait_service)
            {
                if wait_service {
                    tracing::warn!("服务已接管客户端身份，中断退避等待");
                } else {
                    tracing::info!("服务已停止，中断控制端重连退避");
                }
                return LoopExit::YieldedToService;
            }
            let Some(flag) = &reconnect_flag else {
                waited += 1;
                continue;
            };
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                flag.store(false, std::sync::atomic::Ordering::SeqCst);
                if let Some(c) = config_store::load_effective() {
                    // 钥匙串回填
                    let mut c2 = c;
                    if c2.password.is_empty() {
                        let cn = c2.name.as_deref().unwrap_or("");
                        if let Some(pw) = config_store::read_password_from_keyring(&c2.server, cn) {
                            c2.password = pw;
                        }
                    }
                    config = c2;
                }
                policy.reset();
                break;
            }
            waited += 1;
        }
    }
    LoopExit::Unrecoverable
}

/// 启动模式（由命令行决定）。
#[derive(Debug)]
enum LaunchMode {
    /// 常规 GUI：托盘 + eframe 主窗口。无参数时。
    Gui,
    /// 无头实例：服务主机用 `CreateProcessAsUserW` 拉起（见 `--instance`）。
    Instance(instance::InstanceOptions),
    /// 单 exe 集成的服务主机入口：SCM 以 SYSTEM 拉起本 exe 时走这里（见 `--service-run`）。
    ServiceRun,
    /// 提权助手：开启无人值守模式（写 host.toml、复制 exe、注册并启动服务）。
    UnattendedInstall {
        /// 由 GUI 生成的临时 `host.toml` 路径。
        host_config: Option<PathBuf>,
    },
    /// 提权助手：关闭无人值守模式（停服务并删除登记）。
    UnattendedUninstall,
    /// 自更新收尾：等待旧进程退出后把当前 exe 复制到目标路径并重启
    /// （Windows 专用；由 `update::apply_and_restart` 以内建参数拉起）。
    ApplyUpdate(PathBuf),
    /// 登录窗口只读 agent（macOS，由 LaunchAgent 以 `--login-agent` 拉起）。
    LoginAgent(login_agent::LoginAgentOptions),
    /// 安装登录窗口 LaunchAgent（macOS，需要 root）。
    InstallLoginAgent {
        /// 要安装的 host.toml；`None` = 使用 root-only 默认路径。
        config: Option<PathBuf>,
    },
    /// 卸载登录窗口 LaunchAgent（macOS，需要 root）。
    UninstallLoginAgent,
    /// 会话窗口子进程（内部模式）：由主进程以 `--session-window <port> --session-shm <name>`
    /// 拉起，跑独立 eframe + wgpu 的远程会话窗口，帧走共享内存、命令/状态走回环 IPC。
    SessionWindow {
        /// 主进程回环 IPC 端口。
        port: u16,
        /// 帧槽共享内存区名字。
        shm: String,
    },
}

/// 解析命令行。
///
/// 手写而不用 `clap`：本 crate 是 **GUI-subsystem** 的，`clap` 的 help/报错走 stdout/stderr，
/// 在 GUI-subsystem 下**没有输出**；而这里要的就是「参数写错时能看见一条人话」。
///
/// **未知参数一律报错，不静默忽略**——静默忽略会让「命令行写错」表现成「装上了但行为不对」
/// （服务侧拼错一个 `--share`，实例照跑，只是共享目录落到了别处）。
///
/// # Errors
///
/// 未知参数、缺参数值、多个模式同时出现、或 `--config` 未与支持它的模式同用时返回错误文本。
#[expect(
    clippy::too_many_lines,
    reason = "闭环的命令行解析：所有模式、参数与互斥校验放在一处才便于一眼核对"
)]
fn parse_launch_mode<I: IntoIterator<Item = String>>(args: I) -> Result<LaunchMode, String> {
    let mut instance = false;
    let mut service_run = false;
    let mut unattended_install = false;
    let mut unattended_uninstall = false;
    let mut login_agent = false;
    let mut install_login_agent = false;
    let mut uninstall_login_agent = false;
    let mut config_path: Option<PathBuf> = None;
    let mut host_config_path: Option<PathBuf> = None;
    let mut share_dir: Option<PathBuf> = None;
    let mut download_dir: Option<PathBuf> = None;
    let mut apply_update: Option<PathBuf> = None;
    let mut session_window_port: Option<String> = None;
    let mut session_shm: Option<String> = None;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--instance" => instance = true,
            "--service-run" => service_run = true,
            "--unattended-install" => unattended_install = true,
            "--unattended-uninstall" => unattended_uninstall = true,
            "--login-agent" => login_agent = true,
            "--install-login-agent" => install_login_agent = true,
            "--uninstall-login-agent" => uninstall_login_agent = true,
            "--session-window" | "--session-shm" => {
                let Some(value) = iter.next() else {
                    return Err(format!("{arg} 需要一个参数\n\n{USAGE}"));
                };
                if arg == "--session-window" {
                    session_window_port = Some(value);
                } else {
                    session_shm = Some(value);
                }
            }
            "--config" | "--host-config" | "--share" | "--download" | "--apply-update" => {
                let Some(value) = iter.next() else {
                    return Err(format!("{arg} 需要一个路径参数\n\n{USAGE}"));
                };
                let slot = match arg.as_str() {
                    "--config" => &mut config_path,
                    "--host-config" => &mut host_config_path,
                    "--share" => &mut share_dir,
                    "--apply-update" => &mut apply_update,
                    _ => &mut download_dir,
                };
                *slot = Some(PathBuf::from(value));
            }
            other => return Err(format!("未知参数：{other}\n\n{USAGE}")),
        }
    }

    let mode_count = u8::from(instance)
        + u8::from(service_run)
        + u8::from(unattended_install)
        + u8::from(unattended_uninstall)
        + u8::from(login_agent)
        + u8::from(install_login_agent)
        + u8::from(uninstall_login_agent)
        + u8::from(apply_update.is_some())
        + u8::from(session_window_port.is_some() || session_shm.is_some());
    if mode_count > 1 {
        return Err(format!(
            "--instance / --service-run / --unattended-install / --unattended-uninstall / \
             --login-agent / --install-login-agent / --uninstall-login-agent / --apply-update \
             不能同时使用\n\n{USAGE}"
        ));
    }

    if let Some(target) = apply_update {
        if config_path.is_some()
            || host_config_path.is_some()
            || share_dir.is_some()
            || download_dir.is_some()
        {
            return Err(format!(
                "--apply-update 是内部自更新模式，不能与其他参数一起用\n\n{USAGE}"
            ));
        }
        return Ok(LaunchMode::ApplyUpdate(target));
    }
    if service_run {
        if config_path.is_some()
            || host_config_path.is_some()
            || share_dir.is_some()
            || download_dir.is_some()
        {
            return Err(format!("--service-run 不接受其它参数\n\n{USAGE}"));
        }
        return Ok(LaunchMode::ServiceRun);
    }
    if unattended_install {
        if config_path.is_some() || share_dir.is_some() || download_dir.is_some() {
            return Err(format!(
                "--unattended-install 只接受可选的 --host-config\n\n{USAGE}"
            ));
        }
        return Ok(LaunchMode::UnattendedInstall {
            host_config: host_config_path,
        });
    }
    if unattended_uninstall {
        if config_path.is_some()
            || host_config_path.is_some()
            || share_dir.is_some()
            || download_dir.is_some()
        {
            return Err(format!("--unattended-uninstall 不接受其它参数\n\n{USAGE}"));
        }
        return Ok(LaunchMode::UnattendedUninstall);
    }
    if host_config_path.is_some() {
        return Err(format!(
            "--host-config 只能与 --unattended-install 一起用\n\n{USAGE}"
        ));
    }
    if instance {
        return Ok(LaunchMode::Instance(instance::InstanceOptions::resolve(
            config_path,
            share_dir,
            download_dir,
        )));
    }
    if login_agent {
        if share_dir.is_some() || download_dir.is_some() {
            return Err(format!(
                "--share / --download 与 --login-agent 无关\n\n{USAGE}"
            ));
        }
        return Ok(LaunchMode::LoginAgent(login_agent::LoginAgentOptions {
            config_path: config_path.unwrap_or_else(login_agent::default_config_path),
        }));
    }
    if install_login_agent {
        if share_dir.is_some() || download_dir.is_some() {
            return Err(format!(
                "--share / --download 与 --install-login-agent 无关\n\n{USAGE}"
            ));
        }
        return Ok(LaunchMode::InstallLoginAgent {
            config: config_path,
        });
    }
    if uninstall_login_agent {
        if config_path.is_some() || share_dir.is_some() || download_dir.is_some() {
            return Err(format!(
                "--uninstall-login-agent 不接受 --config / --share / --download\n\n{USAGE}"
            ));
        }
        return Ok(LaunchMode::UninstallLoginAgent);
    }
    if config_path.is_some() || share_dir.is_some() || download_dir.is_some() {
        return Err(format!(
            "--config / --share / --download 只能与 --instance / --login-agent / \
             --install-login-agent 一起用\n\n{USAGE}"
        ));
    }
    if session_window_port.is_some() || session_shm.is_some() {
        if config_path.is_some()
            || host_config_path.is_some()
            || share_dir.is_some()
            || download_dir.is_some()
        {
            return Err(format!("--session-window 不接受其它参数\n\n{USAGE}"));
        }
        let Some(port_text) = session_window_port else {
            return Err(format!("--session-window 需要端口参数\n\n{USAGE}"));
        };
        let Some(shm) = session_shm else {
            return Err(format!("--session-window 需要 --session-shm <名字>\n\n{USAGE}"));
        };
        let Ok(port) = port_text.parse::<u16>() else {
            return Err(format!("--session-window 端口非法：{port_text}\n\n{USAGE}"));
        };
        return Ok(LaunchMode::SessionWindow { port, shm });
    }
    Ok(LaunchMode::Gui)
}

/// 命令行用法（模块级常量，避免 `parse_launch_mode` 因嵌入长字符串触发 `too_many_lines`）。
const USAGE: &str = "\
用法：
  rust-tunnel-client-gui
      启动桌面托盘客户端（默认）。

  rust-tunnel-client-gui --instance [--config <host.toml>] [--share <dir>] [--download <dir>]
      无头实例：由 Windows 服务拉进控制台会话运行，无窗口、承载客户端身份、
      采集与注入跟随输入桌面。仅 Windows 可用。

    --config <path>    host.toml 路径（含服务端地址 + 客户端 token + 审批策略）。
                       默认 %ProgramData%\\rust-tunnel\\host.toml
    --share <dir>      被控端对外共享的目录。默认 %ProgramData%\\rust-tunnel\\share
    --download <dir>   控制端下载文件的落盘目录。默认 %ProgramData%\\rust-tunnel\\download
                       （三者也可用环境变量 RUST_TUNNEL_HOST_CONFIG / RUST_TUNNEL_SHARE_DIR /
                       RUST_TUNNEL_DOWNLOAD_DIR 覆盖）

  rust-tunnel-client-gui --apply-update <target>
      自更新收尾（内部使用）：等待 target 被释放后复制当前 exe 过去并重启。
      由新版客户端在替换 Windows 上正在运行的程序时自动拉起，不要手工调用。

  rust-tunnel-client-gui --service-run
      服务主机模式（内部使用，由 Windows SCM 以 SYSTEM 拉起）：监督控制台会话里的
      无头实例。与常规 GUI 是同一个 exe——不再需要额外的服务程序。

  rust-tunnel-client-gui --unattended-install [--host-config <host.toml>]
      提权助手（内部使用）：开启无人值守模式——把当前 exe 复制到
      %ProgramFiles%\\rust-tunnel\\，写 host.toml，注册并启动服务。由设置页开关拉起。

  rust-tunnel-client-gui --unattended-uninstall
      提权助手（内部使用）：关闭无人值守模式——停服务并删除登记。由设置页开关拉起。

  rust-tunnel-client-gui --login-agent [--config <host.toml>]
      登录窗口只读 agent（macOS）：由 /Library/LaunchAgents 在 LoginWindow 会话拉起。
      只接受「仅观看」；完全控制与文件传输会被拒绝。

  rust-tunnel-client-gui --install-login-agent [--config <host.toml>]
      安装登录窗口 LaunchAgent（macOS，需要 sudo）。--config 省略时使用
      /Library/Application Support/rust-tunnel/host.toml（它已是目标则校验后原地加固）。

  rust-tunnel-client-gui --uninstall-login-agent
      卸载登录窗口 LaunchAgent（macOS，需要 sudo）。";

/// 启动期诊断：把 panic/启动错误写到 `%LOCALAPPDATA%\rust-tunnel\gui-startup.log`。
///
/// GUI 是 windows 子系统二进制，没有控制台；现场「点开即闪退」时这是唯一能拿到的
/// 证据。每次启动截断写一行版本/路径，panic 与启动错误追加。
fn install_startup_diagnostics() -> Option<std::path::PathBuf> {
    let dir = directories::BaseDirs::new().map_or_else(std::env::temp_dir, |base| {
        base.data_local_dir().join("rust-tunnel")
    });
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("gui-startup.log");
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let cpus = std::thread::available_parallelism().map_or(0, std::num::NonZero::get);
    let header = format!(
        "\n=== rust-tunnel-client-gui {} starting ===\nexe: {:?}\nargs: {:?}\nprofile: {profile}, debug_assertions: {}, cpus: {cpus}",
        env!("CARGO_PKG_VERSION"),
        std::env::current_exe(),
        std::env::args().collect::<Vec<_>>(),
        cfg!(debug_assertions),
    );
    // 追加而不是截断：Glow 失败后会用 wgpu 重启自身，两次启动的证据都要保留。
    append_startup_log(&path, &header);
    let hook_path = path.clone();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write as _;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&hook_path)
        {
            let _ = writeln!(
                file,
                "\n=== panic ===\n{info}\n{}",
                std::backtrace::Backtrace::force_capture()
            );
        }
        // **绝不在这里弹模态框**（曾经调用 `show_startup_error_dialog` → `MessageBoxW`）：
        // 恐慌钩子跑在出事的线程上、先于 unwinding，若出事的是 UI 事件循环线程，模态框
        // 会把 Windows 消息泵整个卡住 → 系统判定「未响应」（WER 记 AppHangB1）；
        // 而 wgpu/eframe 的多数恐慌发生在持有 eframe `shared: RefCell` 借用或 egui 内部
        // 状态时，模态框自己泵消息又会重入 `update`/`paint` → 再次恐慌 → 嵌套弹框，彻底
        // 卡死。这里只落盘日志（ghost 窗口下这是唯一现场），进程仍由后续流程正常退出/恢复。
        previous(info);
    }));
    Some(path)
}

/// 普通 GUI 的延迟诊断日志路径：`%LOCALAPPDATA%\rust-tunnel\latency.log`。
///
/// 与 [`install_startup_diagnostics`] 用同一个目录（`data_local_dir()/rust-tunnel`）。
fn latency_log_path() -> std::path::PathBuf {
    let dir = directories::BaseDirs::new().map_or_else(std::env::temp_dir, |base| {
        base.data_local_dir().join("rust-tunnel")
    });
    let _ = std::fs::create_dir_all(&dir);
    dir.join("latency.log")
}

/// 只收 `target == "latency"` 的追加文件 sink（**首次写入时才打开文件**）。
///
/// 普通 GUI 没有日志文件：stdout 在窗口程序里丢失，日志面板只有 500 条环形缓冲，而延迟诊断
/// 每秒会写若干行、很容易被正常日志冲掉。这个 writer 让现场可以直接把文件发给开发者。
/// 没开延迟日志时不会有任何事件写进来，也就不会创建空文件。
struct LatencyFileWriter {
    /// 目标路径。
    path: std::path::PathBuf,
    /// 惰性打开的文件句柄（首次 `write` 才 `create + append`）。
    file: Mutex<Option<std::fs::File>>,
}

impl LatencyFileWriter {
    /// 建一个惰性 writer（此刻不碰磁盘）。
    fn new(path: std::path::PathBuf) -> Self {
        Self {
            path,
            file: Mutex::new(None),
        }
    }
}

impl std::io::Write for LatencyFileWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut guard = self
            .file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_none() {
            if let Some(parent) = self.path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            *guard = Some(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)?,
            );
        }
        if let Some(file) = guard.as_mut() {
            file.write_all(buf)?;
            // 逐行落盘：诊断日志的价值在「进程被杀/断电后还在」，缓冲没有意义。
            file.flush()?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut guard = self
            .file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(file) = guard.as_mut() {
            std::io::Write::flush(file)?;
        }
        Ok(())
    }
}

/// 追加一段文本到启动日志（失败静默，诊断本身不能影响启动）。
fn append_startup_log(path: &std::path::Path, text: &str) {
    use std::io::Write as _;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{text}");
    }
}

/// 把 `run_app` 返回的错误追加到启动日志。
fn log_startup_error(path: &std::path::Path, err: &anyhow::Error) {
    append_startup_log(path, &format!("=== startup error ===\n{err:?}"));
}

/// 在 GUI 无法启动时弹一个系统错误框（现场没有控制台）。
#[cfg(target_os = "windows")]
fn show_startup_error_dialog(message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    let text: Vec<u16> = format!("{message}\n\n日志: %LOCALAPPDATA%\\rust-tunnel\\gui-startup.log")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let title: Vec<u16> = "Rust Tunnel 启动失败"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: 两个字符串都以 NUL 结尾；空 HWND 表示无父窗口。
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// 非 Windows 平台没有系统错误框；panic 仍会写日志。
#[cfg(not(target_os = "windows"))]
fn show_startup_error_dialog(_message: &str) {}

fn main() {
    // 服务主机与提权助手模式在**任何 GUI/诊断初始化之前**分派：它们没有窗口，
    // 出错也不能弹对话框（服务在会话 0、助手是隐藏提权进程，弹窗会卡住调用方）。
    match parse_launch_mode(std::env::args().skip(1)) {
        Ok(LaunchMode::ServiceRun) => exit_privileged_mode(run_service_host_mode()),
        Ok(LaunchMode::UnattendedInstall { host_config }) => {
            exit_privileged_mode(run_unattended_install_mode(host_config.as_deref()));
        }
        Ok(LaunchMode::UnattendedUninstall) => {
            exit_privileged_mode(run_unattended_uninstall_mode());
        }
        _ => {}
    }

    // 诊断必须先于一切：即使下面的 COM/窗口初始化失败，也能留下版本与错误。
    let log_path = install_startup_diagnostics();

    // 远程数据面的 MFT/WGC 都用短 sleep 轮询；Windows 默认定时器粒度约 15.6 ms，
    // 会把 0.5–2 ms 的休眠放大一个数量级（表现为每帧凭空多出 15 ms 以上）。
    // 提到 1 ms 是进程级设置，进程退出后自动失效；失败的返回值不影响正确性。
    #[cfg(target_os = "windows")]
    {
        // SAFETY: `timeBeginPeriod` 只影响本进程的定时器分辨率，无指针参数、
        // 无前置条件；与进程生命周期绑定。
        let _ = unsafe { windows_sys::Win32::Media::timeBeginPeriod(1) };
    }

    // 主线程先占住 STA：winit 创建窗口时会 `OleInitialize`，若主线程已被任何依赖
    // 初始化成 MTA，winit 会以 `RPC_E_CHANGED_MODE` **直接 panic**。先初始化 STA
    // 让 winit 那次调用幂等地返回 `S_FALSE`。
    #[cfg(target_os = "windows")]
    {
        // SAFETY: `OleInitialize` 只影响当前线程，且必须在窗口/COM 使用之前调用。
        let hr = unsafe { windows_sys::Win32::System::Ole::OleInitialize(std::ptr::null_mut()) };
        if hr < 0 {
            if let Some(path) = log_path.as_deref() {
                append_startup_log(path, &format!("OleInitialize 失败: HRESULT=0x{hr:08X}"));
            }
        }
    }

    if let Err(err) = run_app(log_path.as_deref()) {
        if let Some(path) = log_path.as_deref() {
            log_startup_error(path, &err);
        }
        show_startup_error_dialog(&format!("启动失败: {err}"));
        std::process::exit(1);
    }
}

/// 服务/提权助手模式的退出：只回退出码，绝不弹 GUI 对话框。
fn exit_privileged_mode(result: Result<(), String>) -> ! {
    match result {
        Ok(()) => std::process::exit(0),
        Err(err) => {
            // 错误已经由助手自己写进 `%ProgramData%\rust-tunnel\service.log`。
            tracing::error!(%err, "特权模式执行失败");
            std::process::exit(1);
        }
    }
}

#[cfg(target_os = "windows")]
fn run_service_host_mode() -> Result<(), String> {
    rust_tunnel_win_service::host::run_service_mode()
}

#[cfg(not(target_os = "windows"))]
fn run_service_host_mode() -> Result<(), String> {
    Err(String::from("--service-run 仅在 Windows 上可用"))
}

#[cfg(target_os = "windows")]
fn run_unattended_install_mode(host_config: Option<&std::path::Path>) -> Result<(), String> {
    rust_tunnel_win_service::host::install_unattended_logged(host_config)
}

#[cfg(not(target_os = "windows"))]
fn run_unattended_install_mode(_host_config: Option<&std::path::Path>) -> Result<(), String> {
    Err(String::from("--unattended-install 仅在 Windows 上可用"))
}

#[cfg(target_os = "windows")]
fn run_unattended_uninstall_mode() -> Result<(), String> {
    rust_tunnel_win_service::host::uninstall_unattended_logged()
}

#[cfg(not(target_os = "windows"))]
fn run_unattended_uninstall_mode() -> Result<(), String> {
    Err(String::from("--unattended-uninstall 仅在 Windows 上可用"))
}

/// 以当前 exe 与原命令行参数重新拉起一个新进程（macOS 授权后「立即重启」用）。
///
/// 不等待子进程结束：调用方随后置 `should_exit` 并发送 `ViewportCommand::Close` 退出当前进程。
fn relaunch_current_app() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let mut command = std::process::Command::new(exe);
    command.args(std::env::args_os().skip(1));
    command.spawn().map(|_child| ())
}

/// 用指定 renderer 重新拉起自身（`value` 为 `"wgpu"` 或 `"glow"`）。
///
/// 两个方向各有用处：Glow 依赖 OpenGL 驱动，部分 Windows 10 机器（老驱动、虚拟机、远程
/// 桌面）没有可用的 GL 配置（`Found no glutin configs`）；反过来 wgpu 在个别驱动上也会
/// 失败，此时退回 Glow 至少能让界面起来（NV12 会自动走 CPU 回退）。重启而不是进程内重试，
/// 是因为 `run_native` 会消费掉 `FnOnce` 的 app 构造器。
///
/// 环境变量就是「本次尝试」的标记：子进程读到它后不会再朝同一方向重试，故不会形成循环。
fn relaunch_with_renderer(value: &str) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut command = std::process::Command::new(exe);
    command.args(std::env::args_os().skip(1));
    command.env("RUST_TUNNEL_RENDERER", value);
    match command.spawn() {
        Ok(_) => true,
        Err(err) => {
            tracing::warn!(error = %err, renderer = value, "以指定 renderer 重新启动失败");
            false
        }
    }
}

/// eframe/wgpu 的实例配置。
///
/// Windows 上默认**只用 DX12**：零拷贝直出上屏要把解码器导出的 D3D11 共享纹理经
/// `wgpu::Device::as_hal::<Dx12>` 导入成 `wgpu::Texture`（wgpu 24 的默认 feature 集在
/// Windows 上只带 Vulkan/GL，Vulkan 后端拿不到 `ID3D12Device`；`dx12` feature 由
/// `Cargo.toml` 的 `wgpu` 依赖打开）。显式设置了 `WGPU_BACKEND` 时尊重用户选择——选了非
/// DX12 后端时零拷贝直出自然不可用（解码器回退 CPU NV12，NV12 着色器上屏照常）。其它平台
/// 沿用 egui-wgpu 的默认后端集合。
pub(crate) fn wgpu_setup() -> egui_wgpu::WgpuSetup {
    #[allow(unused_mut, reason = "非 Windows 平台不需要改后端的默认配置")]
    let mut create_new = egui_wgpu::WgpuSetupCreateNew::default();
    #[cfg(target_os = "windows")]
    {
        create_new.instance_descriptor.backends =
            egui_wgpu::wgpu::Backends::from_env().unwrap_or(egui_wgpu::wgpu::Backends::DX12);
    }
    egui_wgpu::WgpuSetup::CreateNew(create_new)
}

/// 选择 eframe 渲染器。
///
/// - Windows 与 **macOS** 上默认 wgpu：NV12 着色器上屏需要它（Media Foundation 与
///   VideoToolbox 的 H.264/H.265 解码输出都是 NV12），且它比 Glow 更能覆盖老驱动 /
///   虚拟机 / 远程桌面（后者没有可用 GL 配置）。
/// - Linux 及其它平台仍默认 Glow。
/// - `RUST_TUNNEL_RENDERER=glow|wgpu` 显式覆盖；wgpu 只在 Windows/macOS 上被采纳。
fn select_renderer() -> eframe::Renderer {
    let requested = std::env::var("RUST_TUNNEL_RENDERER").ok();
    if cfg!(target_os = "windows") {
        match requested.as_deref() {
            Some("glow") => eframe::Renderer::Glow,
            Some("wgpu") => eframe::Renderer::Wgpu,
            // Windows 默认主窗口走 **Glow**：主窗口 UI 不需要 wgpu，启动即加载 wgpu/DX12 会
            // 常驻 ~170 MB 工作集 / ~490 MB 私有提交（实测）。远程会话窗口改由独立子进程用
            // wgpu 渲染（见 `remote::window_bridge`），子进程随会话窗开关生灭。
            // `RUST_TUNNEL_SESSION_WINDOW=inline` 回退旧的进程内 wgpu 单进程路径（排障用）。
            _ if std::env::var("RUST_TUNNEL_SESSION_WINDOW").as_deref() != Ok("inline") => {
                eframe::Renderer::Glow
            }
            _ => eframe::Renderer::Wgpu,
        }
    } else if cfg!(target_os = "macos") {
        match requested.as_deref() {
            Some("glow") => eframe::Renderer::Glow,
            _ => eframe::Renderer::Wgpu,
        }
    } else {
        eframe::Renderer::Glow
    }
}

/// Windows 11 窗口圆角（`DWMWA_WINDOW_CORNER_PREFERENCE = 2`，即 `DWMWCP_ROUND`）。
///
/// 无边框窗口（`with_decorations(false)`）会失去系统自带圆角；DWM 的这个属性把它要回来
/// （v2 §5.1）。Win10 没有该属性，`DwmSetWindowAttribute` 返回错误码被忽略——无副作用。
#[cfg(windows)]
fn apply_dwm_rounded_corners(window: &impl raw_window_handle::HasWindowHandle) {
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };
    let Ok(handle) = window.window_handle() else {
        return;
    };
    let raw_window_handle::RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let Ok(addr) = usize::try_from(win32.hwnd.get()) else {
        return;
    };
    let hwnd = std::ptr::with_exposed_provenance_mut::<std::ffi::c_void>(addr);
    let pref: i32 = DWMWCP_ROUND;
    // windows-sys 把属性枚举声明为 i32，而 API 形参是 u32。
    let attr = u32::try_from(DWMWA_WINDOW_CORNER_PREFERENCE).unwrap_or(33);
    let size = u32::try_from(std::mem::size_of::<i32>()).unwrap_or(4);
    // SAFETY: `hwnd` 是 eframe 刚创建的当前进程窗口句柄（来自 CreationContext）；
    // `pref` 在本调用期间存活，`size` 与 `i32` 的大小一致。
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, attr, std::ptr::addr_of!(pref).cast(), size);
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "GUI 启动路径：参数分派、托盘、远程引擎、renderer 选择与回退是一条不可分割的启动链"
)]
fn run_app(log_path: Option<&std::path::Path>) -> anyhow::Result<()> {
    // DPI 感知必须在**任何窗口/采集初始化之前**设置：否则 150% 缩放的 4K 屏会被
    // Win32 报成 2560×1440，采集坐标与输入坐标整体错位（见 win_video 模块文档）。
    #[cfg(target_os = "windows")]
    remote::win_video::enable_per_monitor_dpi_awareness();

    // argv 分派放在**最前**：早于 DISPLAY 检查、早于托盘与 eframe——`--instance` 是无头的，
    // 走到托盘/eframe 就会起窗口（那是它明确不该做的事）。
    match parse_launch_mode(std::env::args().skip(1)) {
        Ok(LaunchMode::Instance(opts)) => return instance::run(&opts),
        // 服务/提权助手模式已在 `main()` 里处理（不经过 GUI 初始化与弹窗）。
        Ok(
            LaunchMode::ServiceRun
            | LaunchMode::UnattendedInstall { .. }
            | LaunchMode::UnattendedUninstall,
        ) => {
            return Ok(());
        }
        // 登录窗口只读 agent：launchd 以 root 拉起，不能碰 eframe/托盘。
        Ok(LaunchMode::LoginAgent(opts)) => return login_agent::run(&opts),
        Ok(LaunchMode::InstallLoginAgent { config }) => {
            return login_agent::install(config.as_deref());
        }
        Ok(LaunchMode::UninstallLoginAgent) => return login_agent::uninstall(),
        // 自更新收尾：无窗口、无桌面要求，必须在托盘/eframe 之前分派。
        Ok(LaunchMode::ApplyUpdate(target)) => {
            return update::run_apply_update(&target);
        }
        Ok(LaunchMode::SessionWindow { port, shm }) => {
            return remote::window_bridge::run_session_window(port, shm);
        }
        Ok(LaunchMode::Gui) => {}
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    }

    // 无桌面环境时退化为提示（供容器/CI 体检）
    let has_display = std::env::var("DISPLAY").is_ok()
        || std::env::var("WAYLAND_DISPLAY").is_ok()
        || cfg!(target_os = "macos")
        || cfg!(target_os = "windows");
    if !has_display {
        eprintln!("未检测到桌面环境（DISPLAY/WAYLAND_DISPLAY），请在桌面系统运行或使用 rust-tunnel-client。");
        // 仍允许 cargo check 体检通过，运行时再退出
        if std::env::var("RUST_TUNNEL_GUI_HEADLESS_OK").is_err() {
            std::process::exit(0);
        }
    }

    let initial_status = ClientStatus::new(String::new(), String::new(), String::new());
    let app_state = Arc::new(app::AppState::new(initial_status));
    let status_tx = app_state.status_tx.clone();
    let log_buffer = app_state.log_buffer.clone();
    let reconnect_flag = app_state.reconnect_requested.clone();

    // 偏好须在构建托盘与运行时之前加载：托盘的「允许被远程控制」勾选项要以持久化值为初态，
    // 且远程引擎的初始开关态取自该偏好（否则重启后菜单显示未勾选、而实际仍在被控状态）。
    let mut prefs = prefs::load();
    // 延迟诊断日志：环境变量只作默认值；偏好在启动时显式打开则覆盖它（运行中可在
    // 设置页随时切换，见 `rust_tunnel_remote::latency::set_mode`）。
    if prefs.remote_latency_log {
        rust_tunnel_remote::latency::set_mode(if prefs.remote_latency_log_frames {
            rust_tunnel_remote::latency::Mode::Frames
        } else {
            rust_tunnel_remote::latency::Mode::Summary
        });
    }
    // 截图评审/自动化：RUST_TUNNEL_GUI_THEME=system|light|dark 覆盖本次运行的主题偏好
    // （不落盘；正常启动不设置该变量）。
    if let Ok(value) = std::env::var("RUST_TUNNEL_GUI_THEME") {
        prefs.theme = match value.to_ascii_lowercase().as_str() {
            "light" => prefs::ThemePref::Light,
            "dark" => prefs::ThemePref::Dark,
            _ => prefs::ThemePref::System,
        };
    }
    // 「跳过此版本」镜像必须在**控制通道启动前**就位：托盘线程 50 ms 一轮，
    // 可能在 `GuiApp` 构造前就看到服务端推送的可用更新。
    app_state
        .update
        .set_skipped(prefs.update_skipped_version.clone());

    // 后台 tokio 运行时（控制通道/隧道 + 远程控制引擎）。
    // 截图评审模式（`RUST_TUNNEL_GUI_DEMO=1`）**不启动运行时**：不连服务端、不注册身份，
    // 只把一份合成状态塞进 `AppState`，避免与用户真实在跑的客户端抢同一个客户端名。
    if preview::enabled() {
        preview::seed(&app_state);
    } else {
        spawn_runtime(
            app_state.clone(),
            status_tx,
            log_buffer,
            reconnect_flag,
            prefs.allow_remote,
            prefs.remote_approval,
            prefs.remote_auto_lock_on_disconnect,
            // 被控端上限：是否允许对端请求原生分辨率（4K）。
            prefs.remote_allow_native_resolution,
            // 控制端请求：H.265 偏好与环境变量禁用合成生效值（现场排障开关优先）。
            remote::effective_prefer_h265(prefs.remote_prefer_h265, remote::h265_disabled_by_env()),
            // 控制端请求：文字优先（4:4:4）；对端未允许时由对端忽略并回退。
            prefs.remote_prefer_444,
            // 被控端上限：是否允许对端请求 4:4:4。
            prefs.remote_allow_444,
            prefs.remote_p2p_upgrade,
            prefs.remote_audio_enabled,
            prefs.remote_audio_allowed,
            prefs.remote_audio_volume,
            prefs.remote_trusted_peers.clone(),
        );
    }

    // 托盘在 eframe 初始化前需有事件循环；tray-icon 内部自行处理跨平台事件循环差异，
    // 此处先构建托盘（句柄随 GuiApp 持有生命周期），再起 eframe。
    let tray: Option<tray::TrayHandle> = match tray::build_tray(
        prefs.allow_remote,
        prefs.remote_approval == ApprovalPolicy::Auto,
    ) {
        Ok(t) => Some(t),
        Err(e) => {
            tracing::warn!("托盘初始化失败（无桌面环境时可忽略）：{e}");
            if std::env::var("RUST_TUNNEL_GUI_HEADLESS_OK").is_ok() {
                None
            } else {
                return Err(anyhow::anyhow!("托盘初始化失败: {e}"));
            }
        }
    };

    // 托盘事件由独立线程消费：关窗后原生窗口被隐藏，Windows 不再投递 WM_PAINT，
    // eframe 的 `update` 随之停摆——在那之前，托盘完全依赖 `update` 轮询菜单事件，
    // 于是「点托盘没反应、『退出』也没反应」（见 `tray_worker` 模块文档）。
    let tray_bridge = Arc::new(tray_worker::TrayBridge::new(prefs.allow_remote));
    tray_worker::spawn(Arc::clone(&tray_bridge), Arc::clone(&app_state));

    // Windows 的透明顶栏依赖 wgpu DX12 的 DirectComposition 交换链（见 `backdrop`）：
    // 渲染器要先选出来，透明开关（根视口的 transparent 是 egui-wgpu 的进程级透明 backbuffer
    // 开关）才能定；根视口与会话窗口一起在 `configure_for_renderer` 里定调。
    let renderer = select_renderer();
    // 会话窗口拆分：Windows + Glow（主窗口不进 wgpu）且未显式要求回退。
    let session_window_split = matches!(renderer, eframe::Renderer::Glow)
        && cfg!(target_os = "windows")
        && std::env::var("RUST_TUNNEL_SESSION_WINDOW").as_deref() != Ok("inline")
        && std::env::var("RUST_TUNNEL_RENDERER").ok().as_deref() != Some("wgpu");
    remote::window_bridge::set_split_enabled(session_window_split);
    crate::backdrop::configure_for_renderer(matches!(renderer, eframe::Renderer::Wgpu));
    let alpha = crate::backdrop::real_alpha();
    let viewport = {
        // 默认 1200×780（v2 §8.1 蓝图尺寸），最小 720×540（保证设置页双栏与三块统计卡可读）。
        let mut vp = egui::ViewportBuilder::default()
            .with_inner_size([1200.0, 780.0])
            .with_min_inner_size([720.0, 540.0])
            .with_visible(true);
        #[cfg(target_os = "windows")]
        {
            // Windows：无边框（标题栏 44px 自绘，见 `show_title_bar`）+ 透明交换链
            // （DirectComposition visual；主窗口内容本身不透明，开透明是给 egui-wgpu 的透明
            // backbuffer 开关与思会话窗口铺路——主窗口像素全为 α=255，视觉不变）。
            vp = vp.with_decorations(false).with_transparent(alpha);
        }
        #[cfg(target_os = "macos")]
        {
            // macOS：全尺寸内容视图 + 隐藏系统标题，但保留红绿灯（左侧让位 78，v2 §5.3）+
            // 透明交换链（会话窗口顶栏的 NSVisualEffectView 要透过它显出来，见 `backdrop`）。
            vp = vp
                .with_fullsize_content_view(true)
                // 透明标题栏：否则 NSTitlebarContainerView 盖住顶部 32pt，主窗口顶栏
                // 胶囊/按钮点击会被原生标题栏吞掉（见 session_window 同款注释）。
                .with_titlebar_shown(false)
                .with_title_shown(false)
                .with_titlebar_buttons_shown(true)
                .with_transparent(alpha);
        }
        if let Some(icon) = load_window_icon() {
            vp = vp.with_icon(icon);
        }
        vp
    };

    // Windows 默认 wgpu（NV12 着色器上屏需要它），可用 RUST_TUNNEL_RENDERER 覆盖。
    let renderer_env = std::env::var("RUST_TUNNEL_RENDERER").ok();
    // 现场高 CPU 诊断要的「选中的是不是 WARP/软件适配器（`device_type: Cpu`）」改由真实
    // render state 的 adapter 打出（见下方闭包里的 `wgpu adapter` 行）：旧实现在这里另建
    // 一个 `Instance::default()` 枚举**全部后端**（Vulkan + DX12 + GL），把本进程根本不用
    // 的 Vulkan ICD / GL 驱动栈也加载进来常驻（实测几个到上百 MB 私有提交），只为写一行日志。
    if let Some(path) = log_path {
        append_startup_log(path, &format!("renderer: {renderer:?}"));
    }

    // 上屏交换链只保留 1 帧在排队（wgpu 默认 2）。远程画面是**实时**内容：多排一帧就等于
    // 把每一帧的上屏时间再推迟一个刷新周期（60 Hz 下约 16 ms），而平滑度收益几乎为零
    // （画面到达本就被采集节拍打散）。egui-wgpu 的 `AutoVsync` 保持不变——窗口模式下由
    // DWM 合成，降延迟不需要关 vsync。
    let wgpu_options = egui_wgpu::WgpuConfiguration {
        desired_maximum_frame_latency: Some(1),
        wgpu_setup: wgpu_setup(),
        ..Default::default()
    };
    let options = eframe::NativeOptions {
        viewport,
        renderer,
        wgpu_options,
        ..Default::default()
    };

    // 闭包要 `'static`，故把日志路径拷一份带进去（`log_path` 后面错误分支还要用）。
    let startup_log = log_path.map(std::path::Path::to_path_buf);
    let result = eframe::run_native(
        "Rust Tunnel",
        options,
        Box::new(move |cc| {
            // 绑定上下文并起后台唤醒泵：事件驱动重绘（固定节拍重绘会常驻 ~90 MB GPU 内存）。
            app_state.attach_ctx(cc.egui_ctx.clone());
            spawn_ui_wake_pump(&app_state);
            fonts::setup_fonts(&cc.egui_ctx);
            apply_theme(&cc.egui_ctx, prefs.theme, prefs.accent_source);
            // Windows 11：无边框窗口向 DWM 要回 8px 圆角（Win10 忽略该属性，无副作用）。
            #[cfg(windows)]
            apply_dwm_rounded_corners(&cc);
            // 把 HWND 与 egui 上下文交给托盘线程：隐藏窗口的还原必须走原生调用。
            tray_bridge.attach(cc);
            // `wgpu_render_state` 是「本次运行真的在 wgpu 上」的唯一判据：有它才能用 GPU
            // 着色器上屏，否则 NV12 走 CPU 回退。把目标格式记进启动日志，便于现场确认
            // sRGB/非 sRGB 选对了片元入口。
            //
            // 顺带把**实际选中**的 adapter 记下来（现场高 CPU 诊断：落到 `device_type: Cpu`
            // 的 WARP/软件光栅化就是根因）。只读真实 render state，不再另建实例枚举全后端。
            let wgpu_target_format = cc.wgpu_render_state.as_ref().map(|state| {
                if let Some(path) = startup_log.as_deref() {
                    append_startup_log(
                        path,
                        &format!(
                            "wgpu adapter: {}",
                            egui_wgpu::adapter_info_summary(&state.adapter.get_info())
                        ),
                    );
                }
                state.target_format
            });
            // 零拷贝直出上屏：登记 wgpu 上屏适配器的真实 LUID（只有 DX12 后端拿得到）。解码器
            // 在会话建立时据此判断「解码适配器 == wgpu 上屏适配器」；不是 DX12 / Glow / 不同卡
            // 都会让 `zero_copy::present_enabled()` 为假，解码器继续输出紧包 NV12（CPU 回退路径）。
            let present_luid = cc
                .wgpu_render_state
                .as_ref()
                .and_then(|state| crate::remote::zero_copy::adapter_luid(&state.adapter));
            crate::remote::zero_copy::set_present_adapter_luid(present_luid);
            if let Some(path) = startup_log.as_deref() {
                if let Some(format) = wgpu_target_format {
                    append_startup_log(path, &format!("wgpu target format: {format:?}"));
                    append_startup_log(path, "NV12 着色器上屏已启用");
                    match present_luid {
                        Some(luid) => append_startup_log(
                            path,
                            &format!("零拷贝直出上屏已启用（DX12，适配器 LUID {luid:#x}）"),
                        ),
                        None => append_startup_log(
                            path,
                            "零拷贝直出不可用（wgpu 非 DX12 后端或未取到适配器 LUID），解码走 CPU NV12",
                        ),
                    }
                } else {
                    append_startup_log(path, "NV12 走 CPU 回退（无 wgpu render state）");
                }
            }
            Ok(Box::new(GuiApp::new(
                app_state,
                tray,
                tray_bridge,
                prefs,
                wgpu_target_format,
            )))
        }),
    );

    if let Err(err) = result {
        let message = err.to_string();
        if cfg!(any(target_os = "windows", target_os = "macos")) {
            // 默认 wgpu 失败（个别老驱动/虚拟机）→ 用 Glow 重试一次。仅当用户没显式指定
            // renderer 时这么做，避免覆盖用户的选择。
            if matches!(renderer, eframe::Renderer::Wgpu) && renderer_env.is_none() {
                if let Some(path) = log_path {
                    append_startup_log(
                        path,
                        &format!("eframe(wgpu) 失败，改用 glow 重新启动:\n{message}"),
                    );
                }
                if relaunch_with_renderer("glow") {
                    std::process::exit(0);
                }
            }
            // Glow/OpenGL 配置不可用时自动切 wgpu（保留旧回退；已显式选 wgpu 时不再回头）。
            if matches!(renderer, eframe::Renderer::Glow)
                && renderer_env.as_deref() != Some("wgpu")
                && message.contains("glutin")
            {
                if let Some(path) = log_path {
                    append_startup_log(
                        path,
                        &format!("eframe(glow) 失败，改用 wgpu 重新启动:\n{message}"),
                    );
                }
                if relaunch_with_renderer("wgpu") {
                    std::process::exit(0);
                }
            }
        }
        return Err(anyhow::anyhow!("{message}"));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    //! argv 分派的纯逻辑单测（无 GUI、无 Windows 依赖，故本机可跑）。
    //!
    //! 只测「参数 → 模式」这一层：`--instance` 的**默认路径**由
    //! [`instance::InstanceOptions::resolve`] 解析，会读环境变量，故这里只对**显式传入**的
    //! 路径做断言（它们优先于环境变量与默认值）。

    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn no_arguments_is_the_gui_path() {
        assert!(matches!(parse_launch_mode(args(&[])), Ok(LaunchMode::Gui)));
    }

    #[test]
    fn instance_flag_alone_is_the_instance_path() {
        let parsed = parse_launch_mode(args(&["--instance"])).unwrap();
        assert!(matches!(parsed, LaunchMode::Instance(_)));
    }

    #[test]
    fn explicit_paths_are_carried_through_in_any_order() {
        let parsed = parse_launch_mode(args(&[
            "--config",
            r"C:\ProgramData\rust-tunnel\host.toml",
            "--instance",
            "--share",
            r"D:\share",
            "--download",
            r"D:\dl",
        ]))
        .unwrap();
        let LaunchMode::Instance(opts) = parsed else {
            panic!("应当是实例模式");
        };
        assert_eq!(
            opts.config_path,
            PathBuf::from(r"C:\ProgramData\rust-tunnel\host.toml")
        );
        assert_eq!(opts.share_dir, PathBuf::from(r"D:\share"));
        assert_eq!(opts.download_dir, PathBuf::from(r"D:\dl"));
    }

    /// 未知参数**必须报错**：静默忽略会让「命令行写错」表现成「装上了但行为不对」。
    #[test]
    fn unknown_arguments_are_rejected() {
        let err = parse_launch_mode(args(&["--instanc"])).unwrap_err();
        assert!(err.contains("未知参数"), "{err}");
        // 参数值本身也可能是拼错的参数（`--config --share` 这种）——它会被当成路径收下，
        // 这不是我们能判定的错误（路径长什么样是服务侧的事）。
        assert!(parse_launch_mode(args(&["--instance", "--oops", "x"])).is_err());
    }

    /// 缺参数值要报错，而不是把下一个参数当成值或直接忽略。
    #[test]
    fn missing_argument_value_is_rejected() {
        for flag in ["--config", "--share", "--download"] {
            let err = parse_launch_mode(args(&["--instance", flag])).unwrap_err();
            assert!(err.contains("需要一个路径参数"), "{flag}: {err}");
        }
    }

    /// 实例专用参数不能单独出现（GUI 路径不读它们，静默忽略同样会掩盖拼写错误）。
    #[test]
    fn instance_only_flags_without_instance_are_rejected() {
        for flag in ["--config", "--share", "--download"] {
            let err = parse_launch_mode(args(&[flag, "x"])).unwrap_err();
            assert!(
                err.contains("只能与 --instance / --login-agent / --install-login-agent 一起用"),
                "{flag}: {err}"
            );
        }
    }

    /// 自更新收尾模式：只接受一个目标路径，且不能与其他模式混用。
    #[test]
    fn apply_update_mode_is_internal_and_exclusive() {
        let target = r"C:\Program Files\rust-tunnel\rust-tunnel-client-gui.exe";
        let parsed = parse_launch_mode(args(&["--apply-update", target])).unwrap();
        let LaunchMode::ApplyUpdate(path) = parsed else {
            panic!("应当是自更新模式");
        };
        assert_eq!(path, PathBuf::from(target));

        // 缺目标路径
        assert!(parse_launch_mode(args(&["--apply-update"])).is_err());
        // 不能与实例模式混用
        let err = parse_launch_mode(args(&["--instance", "--apply-update", target])).unwrap_err();
        assert!(err.contains("不能同时使用"), "{err}");
    }

    /// 单 exe 集成模式：服务主机、开启助手（可带 --host-config）、关闭助手。
    #[test]
    fn unattended_modes_parse_and_stay_exclusive() {
        assert!(matches!(
            parse_launch_mode(args(&["--service-run"])).unwrap(),
            LaunchMode::ServiceRun
        ));
        let parsed = parse_launch_mode(args(&[
            "--unattended-install",
            "--host-config",
            r"C:\Temp\host.toml",
        ]))
        .unwrap();
        let LaunchMode::UnattendedInstall { host_config } = parsed else {
            panic!("应当是开启助手");
        };
        assert_eq!(host_config, Some(PathBuf::from(r"C:\Temp\host.toml")));
        assert!(matches!(
            parse_launch_mode(args(&["--unattended-uninstall"])).unwrap(),
            LaunchMode::UnattendedUninstall
        ));
        // --host-config 不能脱离开启助手单独出现。
        assert!(parse_launch_mode(args(&["--host-config", "x"])).is_err());
        // 与其它模式互斥。
        assert!(parse_launch_mode(args(&["--service-run", "--instance"])).is_err());
        assert!(parse_launch_mode(args(&["--unattended-install", "--service-run"])).is_err());
    }
}
