//! 托盘图标与菜单（tray-icon + muda）。
//!
//! 菜单结构（`04-tray-ux.md` §2）：3 行只读状态行 + 4 段 `──` + 7 个动作 id。只读行用禁用项是
//! 因为原生菜单没有别的「常驻只读」通道（禁用只是灰、不是不可读）——所以句式统一成
//! `标签：值`，动作行统一成 `动词…`，让「读数」和「按钮」一眼分得开。
//!
//! 文案规则（04 §3/§4/§5）：术语统一（延迟 / 活跃隧道 / 已连接·重连中·离线·服务接管）；
//! 状态区**不带 `●` 前缀**（四态在无颜色的菜单里是同一个黑点）；「被控」策略写进勾选项标签；
//! 重连行随状态动态改文案与启用态；tooltip 只在 Windows 有（mac 由菜单自身兜住），
//! 所有分支都压在 128 UTF-16 单元（含结尾 NUL）以内，不出现未替换的 `{}`。

use muda::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::service_watch::IdentityOwner;

/// 托盘连接态（决定图标与菜单文案）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    /// 已连接。
    Connected,
    /// 重连中。
    Reconnecting,
    /// 离线/未连接。
    Offline,
    /// Windows 服务正在承载客户端身份——本窗口未注册，托盘不再显示已连接/离线
    /// （那两句都是假的，见 [`TrayState::from_status_with_service`]）。
    ServiceOwned,
}

impl TrayState {
    /// 从客户端状态推导托盘态（**不看**服务归属，保持既有行为）。
    #[must_use]
    pub fn from_status(status: &rust_tunnel_client::ClientStatus) -> Self {
        if status.connected {
            Self::Connected
        } else if status.last_error.is_some() {
            Self::Reconnecting
        } else {
            Self::Offline
        }
    }

    /// 服务感知的版本：服务在承载身份时，本窗口的连接状态与托盘无关，一律
    /// [`Self::ServiceOwned`]；否则与 [`Self::from_status`] 完全一致。
    #[must_use]
    pub fn from_status_with_service(
        status: &rust_tunnel_client::ClientStatus,
        owner: IdentityOwner,
    ) -> Self {
        if owner.is_service() {
            return Self::ServiceOwned;
        }
        Self::from_status(status)
    }

    /// 状态短标签（用于 tooltip 后缀）。
    fn label(self) -> &'static str {
        match self {
            Self::Connected => "已连接",
            Self::Reconnecting => "重连中",
            Self::Offline => "离线",
            Self::ServiceOwned => "服务接管",
        }
    }
}

/// 菜单项 ID（与 eframe 侧分发对齐）。
pub mod ids {
    /// 显示/聚焦主面板（保持当前页）。
    pub const SHOW: &str = "show";
    /// 远程 Tab（「远程控制…」）。
    pub const REMOTE: &str = "remote";
    /// 设置 Tab。
    pub const SETTINGS: &str = "settings";
    /// 设置 Tab 的「无人值守被控端」一节（与 [`SETTINGS`] 分开：那条保持上次分类，
    /// 这条要把用户直接带到服务那一节，见 `tray_worker` 的 `pending_settings_page`）。
    pub const SERVICE: &str = "service";
    /// 立即重连。
    pub const RECONNECT: &str = "reconnect";
    /// 允许被远程控制（勾选项）。
    pub const ALLOW_REMOTE: &str = "allow-remote";
    /// 退出应用。
    pub const QUIT: &str = "quit";
}

/// 只读的服务状态项 ID。
///
/// **刻意不进 [`ids`]**：它是个禁用的展示项，永远不会产生 `MenuEvent`，故不该出现在
/// [`TrayAction::from_menu_id`] 的映射表里（那张表只收「点了要有反应」的项）。
const SERVICE_STATE_ID: &str = "service-state";

pub(crate) fn load_icon_rgba(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let img = image::load_from_memory(bytes).ok()?;
    let rgba = img.to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    Some((rgba.into_raw(), w, h))
}

fn offline_icon_bytes() -> &'static [u8] {
    // 托盘图标（白色 glyph + 透明底，macOS 以 template 模式自适应深浅色）
    include_bytes!("../icons/tray-icon@2x.png")
}

/// 托盘句柄：`TrayIcon` 生存期 + 可动态改写的菜单项。
///
/// `muda::MenuItem` 是引用计数句柄，`clone` 后可通过原句柄 `set_text` 更新菜单文案。
pub struct TrayHandle {
    /// 托盘图标（调用方/持有方需保持其生命周期）。
    pub icon: TrayIcon,
    /// 菜单首行的只读状态项。
    pub status_item: MenuItem,
    /// 菜单第二行的只读服务器项。
    pub server_item: MenuItem,
    /// 只读的服务状态项（文案由 [`crate::service_ui::service_menu_text`] 生成）。
    ///
    /// 与 `status_item`/`server_item` 同类：**只读**，用户点不了。装/卸这类破坏性操作
    /// 刻意**不**放进托盘菜单——那是一个用户为「看一眼状态」随手点开的菜单，误点一下
    /// 就能卸掉服务、而且还要弹 UAC；按钮属于「设置」Tab 里的服务那一节。
    pub service_item: MenuItem,
    /// 「允许被远程控制」勾选项。
    ///
    /// 勾选态由 muda 自己翻转，调用方在收到 [`TrayAction::ToggleAllowRemote`] 后
    /// 用 [`CheckMenuItem::is_checked`] 读**新**状态，不要另存一份镜像——镜像会与
    /// 用户从系统菜单触发的点击脱节。
    pub allow_remote_item: CheckMenuItem,
    /// 「重连」动作项（文案与启用态随状态动态变化，见 [`reconnect_menu_text`]）。
    ///
    /// 必须持有句柄才能改文案 / 置灰；旧实现把它当 `build_tray` 的局部量，点了「重连」在
    /// 已连接态只会静默置旗标（无消费者）——看起来就是「点了没反应」（04 §1.1 #8）。
    pub reconnect_item: MenuItem,
}

/// 构造托盘图标与菜单，返回可持久持有的句柄（调用方需持有其生命周期）。
///
/// 图标四态可通过 `handle.icon.set_icon(...)` 切换；此处先以离线态创建。
/// `allow_remote` 为「允许被远程控制」的初始勾选态（取自持久化偏好）；`auto_accept` 决定
/// 勾选项标签括号里写「自动接受」还是「需要确认」（与 `ApprovalPolicy` 同名，04 §4.3）。
///
/// 菜单顺序（04 §2.1，**结构与 id 一字未改**）：三行只读状态 →「打开主界面… / 远程控制… /
/// 允许被远程控制（…）/ 重连…」→「设置… / 无人值守服务…」→「退出」。首帧由
/// `main.rs::refresh_tray` 按真实状态改写，这里的初始文案只是占位。
pub fn build_tray(allow_remote: bool, auto_accept: bool) -> anyhow::Result<TrayHandle> {
    let status_item = MenuItem::with_id("status", "状态：离线", false, None);
    let server_item = MenuItem::with_id("server", "服务器：未配置", false, None);
    let service_item = MenuItem::with_id(SERVICE_STATE_ID, "服务：未知", false, None);
    let show_item = MenuItem::with_id(ids::SHOW, "打开主界面…", true, None);
    let remote_item = MenuItem::with_id(ids::REMOTE, "远程控制…", true, None);
    let settings_item = MenuItem::with_id(ids::SETTINGS, "设置…", true, None);
    let service_settings_item = MenuItem::with_id(ids::SERVICE, "无人值守服务…", true, None);
    let (reconnect_label, reconnect_enabled) = reconnect_menu_text(TrayState::Offline, false);
    let reconnect_item =
        MenuItem::with_id(ids::RECONNECT, reconnect_label, reconnect_enabled, None);
    let allow_remote_item = CheckMenuItem::with_id(
        ids::ALLOW_REMOTE,
        allow_remote_menu_text(IdentityOwner::Gui, auto_accept),
        true,
        allow_remote,
        None,
    );
    let quit_item = MenuItem::with_id(
        ids::QUIT,
        quit_menu_text(cfg!(target_os = "macos")),
        true,
        None,
    );

    let menu = Menu::with_items(&[
        &status_item,
        &server_item,
        &service_item,
        &PredefinedMenuItem::separator(),
        &show_item,
        &remote_item,
        &allow_remote_item,
        &reconnect_item,
        &PredefinedMenuItem::separator(),
        &settings_item,
        &service_settings_item,
        &PredefinedMenuItem::separator(),
        &quit_item,
    ])?;

    let icon = initial_icon()?;

    let tray = TrayIconBuilder::new()
        .with_tooltip("rust-tunnel — 离线")
        .with_icon(icon)
        // 模板图只在 macOS 有意义（系统按菜单栏深浅自动反相）；Windows 上是彩色图。
        .with_icon_as_template(cfg!(target_os = "macos"))
        .with_menu(Box::new(menu))
        // Windows：左键直接还原主窗口、右键才弹菜单——托盘常驻应用最自然的操作预期。
        // macOS：左键点菜单栏图标就是「打开菜单」，此时再 Restore 会一次点击做两件事
        // （见 `from_tray_event` 的 `menu_on_left_click`）。
        .with_menu_on_left_click(cfg!(target_os = "macos"))
        .build()?;

    // 消费未处理的菜单事件（避免堆积）；点击/菜单事件由 tray-icon + muda 的全局
    // 通道分发，实际抽干者是 `tray_worker` 的独立线程。
    let _ = MenuEvent::receiver();

    Ok(TrayHandle {
        icon: tray,
        status_item,
        server_item,
        service_item,
        allow_remote_item,
        reconnect_item,
    })
}

/// 初始托盘图标（离线态）。
///
/// Windows：程序化生成的 16px 彩色图标（浅色任务栏假设）；macOS：36px 模板图。
/// 构造失败时回退到仓库里的 `icons/tray-icon@2x.png`，再失败给一枚全透明 1×1 图标——
/// 图标画不出来不该让整个托盘构建失败。
fn initial_icon() -> anyhow::Result<tray_icon::Icon> {
    #[cfg(target_os = "macos")]
    let generated = {
        let rgba = crate::tray_icon::template_rgba_for(TrayState::Offline, false, 36);
        tray_icon::Icon::from_rgba(rgba, 36, 36).ok()
    };
    #[cfg(not(target_os = "macos"))]
    let generated = {
        let rgba = crate::tray_icon::rgba_for(TrayState::Offline, false, 16, false);
        tray_icon::Icon::from_rgba(rgba, 16, 16).ok()
    };
    if let Some(icon) = generated {
        return Ok(icon);
    }
    if let Some((rgba, w, h)) = load_icon_rgba(offline_icon_bytes()) {
        return Ok(tray_icon::Icon::from_rgba(rgba, w, h)?);
    }
    // 空图标兜底
    Ok(tray_icon::Icon::from_rgba(vec![0, 0, 0, 0], 1, 1)?)
}

/// 错误文案在托盘**菜单**中展示的最大字符数（超出补 `…`；04 §3.5）。
///
/// 菜单错误比 tooltip 更紧（16 vs 48）：状态行是「常驻一行灰字」，14 字前缀之后只留 16 字继续
/// 可读；再长就把菜单拉得比动作区还宽。完整错误在状态页的「最近错误」里。
const MAX_ERROR_CHARS: usize = 16;

/// 服务器地址在菜单中展示的最大字符数（不变）。
const MAX_SERVER_CHARS: usize = 28;

/// 服务器地址在 tooltip 中展示的最大字符数。
const MAX_TOOLTIP_SERVER_CHARS: usize = 40;

/// 错误文案在 tooltip 中展示的最大字符数（04 §5.2：48 字是 128 单元预算的上限）。
const MAX_TOOLTIP_ERROR_CHARS: usize = 48;

/// Windows 托盘 tooltip 的硬上限（UTF-16 单元，**含结尾 NUL**；系统会直接砍尾）。
const TOOLTIP_MAX_UNITS: usize = 128;

/// 截断字符串（按字符计数，超出补 …）。
fn truncate_chars(s: &str, max: usize) -> String {
    let chars: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        format!("{chars}…")
    } else {
        chars
    }
}

/// 从错误文本里取「首个非空行 + trim + 截断」的摘要（04 §7）。
///
/// 旧实现 `err.lines().next()` 遇到前导空行（`"\n\n握手失败"`）会得到空串，菜单显示成
/// 「● 重连中：」——看不出发生了什么。全空 / 纯空白时返回 `None`，走「无错误」分支。
fn brief_error(err: &str, max: usize) -> Option<String> {
    let line = err.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(truncate_chars(line, max))
}

/// 是否已配置服务器（`server` 非空白）。
///
/// 用 `trim()` 判空：`gui.toml` 里可能残留纯空白串，把它当「已配置」会让状态行写
/// 「离线 · 点下方立即连接重试」，而那个「立即连接」其实无处可连。
fn configured(status: &rust_tunnel_client::ClientStatus) -> bool {
    !status.server.trim().is_empty()
}

/// 服务接管被控身份时的托盘首行文案（托盘**不能**再说「已连接/离线」）。
///
/// 保留 02 §7.2 的机械锁：含「服务 / 接管 / 控制端」且**不含**「已连接」。
const SERVICE_OWNED_MENU: &str = "状态：服务接管中 · 本窗口仅作控制端在线";

/// 服务接管被控身份时的托盘 tooltip 正文（说明现状与恢复方式）。
///
/// 保留 02 §7.2 的机械锁：含「控制端」与「设置」。
const SERVICE_OWNED_TOOLTIP: &str =
    "本机被控由无人值守服务处理；本窗口仅作控制端在线。\n在「设置 › 无人值守」停止或卸载服务可恢复。";

/// 菜单首行文案：`状态：…`（04 §3.1 七种输入）。
///
/// 句式统一成 `标签：值`：禁用项在原生菜单里只是灰、不是不可读，让它一眼像「读数」而不是
/// 「三个坏按钮」；`●` 前缀删掉（四态的圆点在无颜色菜单里完全一样）。
#[must_use]
pub fn status_menu_text(status: &rust_tunnel_client::ClientStatus) -> String {
    match TrayState::from_status(status) {
        TrayState::Connected => {
            let tunnels = format!("{} 条活跃隧道", status.active_tunnels);
            match status.rtt_ms {
                Some(ms) => format!("状态：已连接 · 延迟 {ms:.0} ms · {tunnels}"),
                None => format!("状态：已连接 · {tunnels}"),
            }
        }
        TrayState::Reconnecting => match status
            .last_error
            .as_deref()
            .and_then(|err| brief_error(err, MAX_ERROR_CHARS))
        {
            Some(brief) => format!("状态：重连中 · 最近错误：{brief}"),
            // 防御：last_error 是纯空白（仍算「有错误」→ Reconnecting）时不能留个空冒号。
            None => "状态：重连中".to_string(),
        },
        TrayState::Offline => {
            if configured(status) {
                "状态：离线 · 点下方「立即连接」重试".to_string()
            } else {
                "状态：未配置服务器 · 去「设置 › 连接」填写".to_string()
            }
        }
        // `from_status` 只看连接状态、不会返回它；这一臂只为匹配穷尽，文案与
        // `status_menu_text_with_service` 的服务分支保持一致。
        TrayState::ServiceOwned => SERVICE_OWNED_MENU.to_string(),
    }
}

/// 服务感知的首行文案：服务在承载身份时直接说明接管（见 [`SERVICE_OWNED_MENU`]），
/// 否则与 [`status_menu_text`] 完全一致。
#[must_use]
pub fn status_menu_text_with_service(
    status: &rust_tunnel_client::ClientStatus,
    owner: IdentityOwner,
) -> String {
    if owner.is_service() {
        return SERVICE_OWNED_MENU.to_string();
    }
    status_menu_text(status)
}

/// 带「待确认接入」后缀的首行文案（02 §7.2）。
///
/// 待确认请求出现时，托盘图标会加红点、tooltip 会换文案，但**菜单首行是唯一常驻的文字
/// 通道**（用户可能正开着菜单）。后缀追加在既有首行之后，不改常量文案：
/// `pending == false` 时与 [`status_menu_text_with_service`] 逐字相同。
#[must_use]
pub fn status_menu_text_with_pending(
    status: &rust_tunnel_client::ClientStatus,
    owner: IdentityOwner,
    pending: bool,
) -> String {
    let base = status_menu_text_with_service(status, owner);
    if pending {
        format!("{base} · 待确认接入")
    } else {
        base
    }
}

/// 菜单次行文案：`服务器：…`（`trim()` 判空，截断 28 字符，空则显示未配置）。
#[must_use]
pub fn server_menu_text(status: &rust_tunnel_client::ClientStatus) -> String {
    let server = status.server.trim();
    if server.is_empty() {
        "服务器：未配置".to_string()
    } else {
        let server = truncate_chars(server, MAX_SERVER_CHARS);
        format!("服务器：{server}")
    }
}

/// 「重连」动作项的（文案, 是否启用）——04 §4.2 五态表。
///
/// 为什么不是固定文案：已连接时点它只置 `reconnect_requested`，而那个旗标在已连接态
/// **没有任何消费者**（主循环只在无配置等待 / 退避等待里读它）——用户点了没反应；
/// 未配置时同理无处可连。两种「不可生效」的状态直接置灰并把原因写进标签，其余三态给出
/// 对应的动词（离线 → 立即连接；重连中 → 立即重连，能立刻打断退避；服务接管 → 重新连接）。
#[must_use]
pub fn reconnect_menu_text(state: TrayState, configured: bool) -> (&'static str, bool) {
    match (state, configured) {
        (TrayState::Offline, false) => ("重新连接（未配置服务器）", false),
        (TrayState::Offline, true) => ("立即连接", true),
        (TrayState::Reconnecting, _) => ("立即重连", true),
        (TrayState::Connected, _) => ("重新连接（当前已连接）", false),
        (TrayState::ServiceOwned, _) => ("重新连接", true),
    }
}

/// 「允许被远程控制」勾选项的标签（04 §4.3）——接入确认策略写进括号。
///
/// 与 `ui/remote.rs` 分段控件同名（需要确认 / 自动接受），把「开关 + 后果」贴在一起；
/// 标签**不随勾选态变化**（否则每次翻转菜单文字都跳一下）。服务接管时本窗口不承载被控身份：
/// 标签写「由无人值守服务处理」并由调用方 `set_enabled(false)` 置灰。
#[must_use]
pub fn allow_remote_menu_text(owner: IdentityOwner, auto_accept: bool) -> &'static str {
    if owner.is_service() {
        "允许被远程控制（由无人值守服务处理）"
    } else if auto_accept {
        "允许被远程控制（自动接受）"
    } else {
        "允许被远程控制（需要确认）"
    }
}

/// 退出项文案：Windows 托盘惯例是单词「退出」；macOS 按 HIG 写应用名（`04 §4.1`）。
#[must_use]
pub fn quit_menu_text(is_macos: bool) -> &'static str {
    if is_macos {
        "退出 rust-tunnel"
    } else {
        "退出"
    }
}

/// `text` 的 UTF-16 单元数（**含** Windows tooltip 要求的结尾 NUL）。
#[must_use]
pub fn tooltip_utf16_len(text: &str) -> usize {
    text.encode_utf16().count() + 1
}

/// 兜底：任何 tooltip 都压在 128 UTF-16 单元（含 NUL）以内。
///
/// 各分支按 04 §5.2 的预算本来就 ≤ 96 单元；这里防的是「以后有人把截断常量调大 / 加了
/// 一段新文案」——超长后系统会直接砍尾（连恢复提示都看不到），不如自己按单元截断补 `…`。
fn fit_tooltip(text: String) -> String {
    if tooltip_utf16_len(&text) <= TOOLTIP_MAX_UNITS {
        return text;
    }
    let mut out = String::new();
    let mut units = 0_usize;
    for ch in text.chars() {
        let width = ch.len_utf16();
        // 留 1 个单元给「…」、1 个单元给结尾 NUL。
        if units + width > TOOLTIP_MAX_UNITS - 2 {
            break;
        }
        units += width;
        out.push(ch);
    }
    out.push('…');
    out
}

/// 托盘 tooltip 原始文案（多行；Windows 限制 128 UTF-16 单元，Linux 不显示）。
fn tooltip_text_raw(status: &rust_tunnel_client::ClientStatus) -> String {
    let state = TrayState::from_status(status);
    let head = format!("rust-tunnel — {}", state.label());
    match state {
        TrayState::Connected => {
            let server = truncate_chars(status.server.trim(), MAX_TOOLTIP_SERVER_CHARS);
            match status.rtt_ms {
                Some(ms) => format!(
                    "{head}\n服务器：{server}\n延迟：{ms:.0} ms · 活跃隧道：{}",
                    status.active_tunnels
                ),
                None => format!(
                    "{head}\n服务器：{server}\n活跃隧道：{}",
                    status.active_tunnels
                ),
            }
        }
        TrayState::Reconnecting => match status
            .last_error
            .as_deref()
            .and_then(|err| brief_error(err, MAX_TOOLTIP_ERROR_CHARS))
        {
            Some(brief) => {
                format!("{head}\n上次失败：{brief}\n仍未恢复？请到「设置 › 连接」检查服务器与口令")
            }
            None => head,
        },
        // 未配置是「配置态」不是连接态：head 写「未配置」，第二行直接给下一步。
        TrayState::Offline if !configured(status) => {
            "rust-tunnel — 未配置\n请在「设置 › 连接」填写服务器地址与口令".to_string()
        }
        TrayState::Offline => {
            let server = truncate_chars(status.server.trim(), MAX_TOOLTIP_SERVER_CHARS);
            format!("{head}\n服务器：{server}")
        }
        // 同 `status_menu_text`：这一臂只为匹配穷尽。
        TrayState::ServiceOwned => format!("{head}\n{SERVICE_OWNED_TOOLTIP}"),
    }
}

/// 托盘 tooltip（多行；Windows 限制 128 UTF-16 单元，Linux 不显示）。
#[must_use]
pub fn tooltip_text(status: &rust_tunnel_client::ClientStatus) -> String {
    fit_tooltip(tooltip_text_raw(status))
}

/// 服务感知的 tooltip：服务在承载身份时说明接管与恢复方式（见 [`SERVICE_OWNED_TOOLTIP`]），
/// 否则与 [`tooltip_text`] 完全一致。
#[must_use]
pub fn tooltip_text_with_service(
    status: &rust_tunnel_client::ClientStatus,
    owner: IdentityOwner,
) -> String {
    if owner.is_service() {
        let head = format!("rust-tunnel — {}", TrayState::ServiceOwned.label());
        return fit_tooltip(format!("{head}\n{SERVICE_OWNED_TOOLTIP}"));
    }
    tooltip_text(status)
}

/// 托盘动作（由 [`crate::tray_worker`] 的独立线程消费并执行/转交）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    /// 还原主窗口但**保持当前 Tab**（点托盘图标）。
    ///
    /// 与 [`Self::Show`] 分开：用户只是想把窗口叫回来，不该顺手把他正在看的页面
    /// （比如日志）切走。
    Restore,
    /// 显示主窗口并**保持当前页**（菜单「打开主界面…」）。
    ///
    /// 菜单里已有「远程控制…」「设置…」「无人值守服务…」三个明确跳转项，这个入口再偷偷跳页
    /// 会让人丢上下文（02 §7.1）。
    Show,
    /// 显示主窗口并切到远程 Tab（菜单「远程控制…」）。
    Remote,
    /// 聚焦设置 Tab（保持上次分类）。
    Settings,
    /// 打开设置 Tab 的「无人值守被控端」一节（菜单「无人值守服务…」；与 [`Self::Settings`]
    /// 同 Tab、不同分类：这条会额外把设置子导航切到无人值守）。
    Service,
    /// 请求重连。
    Reconnect,
    /// 切换「允许被远程控制」。不带勾选态——调用方从
    /// [`TrayHandle::allow_remote_item`] 读 muda 翻转后的新状态。
    ToggleAllowRemote,
    /// 退出进程。
    Quit,
}

impl TrayAction {
    fn from_menu_id(id: &str) -> Option<Self> {
        match id {
            ids::SHOW => Some(Self::Show),
            ids::REMOTE => Some(Self::Remote),
            ids::SETTINGS => Some(Self::Settings),
            ids::SERVICE => Some(Self::Service),
            ids::RECONNECT => Some(Self::Reconnect),
            ids::ALLOW_REMOTE => Some(Self::ToggleAllowRemote),
            ids::QUIT => Some(Self::Quit),
            _ => None,
        }
    }

    /// 托盘图标点击 → 动作：左键单击/双击 = 还原主窗口（右键由 muda 弹菜单）。
    ///
    /// 只认 `Up`：Windows 会同时发按下与抬起两个事件，认 `Down` 会让一次点击触发两遍。
    ///
    /// `menu_on_left_click` 为真（macOS）时左键本身就是「打开菜单」，**不能再还原窗口**，
    /// 否则一次点击会同时弹菜单并把主窗口拉到前台。Windows 上为假，行为与旧版一致。
    fn from_tray_event(event: &TrayIconEvent, menu_on_left_click: bool) -> Option<Self> {
        if menu_on_left_click {
            return None;
        }
        match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => Some(Self::Restore),
            _ => None,
        }
    }
}

/// 抽干一次托盘事件队列（菜单动作 + 图标点击）。
///
/// **必须由 [`crate::tray_worker`] 的独立线程调用**，不能在 `eframe::App::update` 里调用：
/// 关闭窗口后原生窗口被隐藏，而 Windows 只给**可见**窗口投递 `WM_PAINT`，eframe 的
/// `update` 因此不再运行——在 `update` 里轮询会让整个托盘在窗口隐藏后彻底失灵
/// （「点托盘没反应、『退出』也点了没用」）。
#[must_use]
pub fn poll_tray_actions() -> Vec<TrayAction> {
    let mut out = Vec::new();
    while let Ok(ev) = MenuEvent::receiver().try_recv() {
        if let Some(a) = TrayAction::from_menu_id(ev.id().0.as_str()) {
            out.push(a);
        }
    }
    while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
        // macOS 的菜单由左键触发（`with_menu_on_left_click(true)`），左键事件不该再还原窗口。
        if let Some(a) = TrayAction::from_tray_event(&ev, cfg!(target_os = "macos")) {
            out.push(a);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    //! 托盘文案的纯逻辑单测（不建托盘、不碰系统菜单，故本机可跑）。

    use super::*;
    use rust_tunnel_client::ClientStatus;

    fn status(connected: bool, error: Option<&str>) -> ClientStatus {
        let mut s = ClientStatus::new(
            "srv:3000".to_owned(),
            "home-nas".to_owned(),
            "0.11.0".to_owned(),
        );
        s.connected = connected;
        s.last_error = error.map(str::to_owned);
        s
    }

    /// 三个既有连接态的行为**不变**。
    #[test]
    fn from_status_keeps_the_three_connection_states() {
        assert_eq!(
            TrayState::from_status(&status(true, None)),
            TrayState::Connected
        );
        assert_eq!(
            TrayState::from_status(&status(false, Some("boom"))),
            TrayState::Reconnecting
        );
        assert_eq!(
            TrayState::from_status(&status(false, None)),
            TrayState::Offline
        );
    }

    /// 服务在承载身份时，**任何**连接状态都被覆盖成 `ServiceOwned`；归 GUI 时与旧行为一致。
    #[test]
    fn service_owner_overrides_every_connection_state() {
        for s in [
            status(true, None),
            status(false, Some("boom")),
            status(false, None),
        ] {
            assert_eq!(
                TrayState::from_status_with_service(&s, IdentityOwner::Service),
                TrayState::ServiceOwned
            );
            assert_eq!(
                TrayState::from_status_with_service(&s, IdentityOwner::Gui),
                TrayState::from_status(&s)
            );
        }
    }

    /// 服务接管被控身份时首行必须说清「服务接管被控 + 控制端在线」，且**不能**说「已连接」。
    #[test]
    fn service_owned_menu_text_states_the_takeover() {
        let s = status(true, None);
        let text = status_menu_text_with_service(&s, IdentityOwner::Service);
        assert!(text.contains("服务"), "{text}");
        assert!(text.contains("接管"), "{text}");
        assert!(text.contains("控制端"), "{text}");
        assert!(!text.contains("已连接"), "{text}");
        // 非服务时与旧函数逐字相同。
        assert_eq!(
            status_menu_text_with_service(&s, IdentityOwner::Gui),
            status_menu_text(&s)
        );
    }

    /// 服务接管被控身份时 tooltip 必须说清「仅控制端在线」与怎么拿回来（在设置里停服务）。
    #[test]
    fn service_owned_tooltip_states_how_to_revert() {
        let s = status(false, None);
        let tip = tooltip_text_with_service(&s, IdentityOwner::Service);
        assert!(tip.contains("控制端"), "{tip}");
        assert!(tip.contains("设置"), "{tip}");
        assert_eq!(
            tooltip_text_with_service(&s, IdentityOwner::Gui),
            tooltip_text(&s)
        );
    }

    /// 状态行覆盖七种输入（04 §3.1 / §9.2）：逐字等，且**任何一条都不带 `●`**。
    /// 服务器行也在这里锁住既有字面（`服务器：srv:3000`）。
    #[test]
    fn status_rows_cover_every_tray_state() {
        let mut connected = status(true, None);
        connected.rtt_ms = Some(12.0);
        connected.active_tunnels = 2;
        assert_eq!(
            status_menu_text(&connected),
            "状态：已连接 · 延迟 12 ms · 2 条活跃隧道"
        );
        assert_eq!(server_menu_text(&connected), "服务器：srv:3000");

        // 已连接 + 无延迟读数。
        let mut no_rtt = connected.clone();
        no_rtt.rtt_ms = None;
        assert_eq!(status_menu_text(&no_rtt), "状态：已连接 · 2 条活跃隧道");

        // 重连中 + 最近错误。
        let reconnecting = status(false, Some("握手失败"));
        assert_eq!(
            status_menu_text(&reconnecting),
            "状态：重连中 · 最近错误：握手失败"
        );

        // 重连中 + 错误是纯空白（防御分支：不显示空冒号）。
        let blank_error = status(false, Some("   \n  "));
        assert_eq!(status_menu_text(&blank_error), "状态：重连中");

        // 离线 + 已配置。
        let offline = status(false, None);
        assert_eq!(
            status_menu_text(&offline),
            "状态：离线 · 点下方「立即连接」重试"
        );

        // 离线 + 未配置（= 配置态，插在离线位并明说「未配置服务器」）。
        let mut unconfigured = status(false, None);
        unconfigured.server = "   ".to_owned();
        assert_eq!(
            status_menu_text(&unconfigured),
            "状态：未配置服务器 · 去「设置 › 连接」填写"
        );

        // 服务接管。
        assert_eq!(
            status_menu_text_with_service(&connected, IdentityOwner::Service),
            "状态：服务接管中 · 本窗口仅作控制端在线"
        );

        // 术语/标点回归锁：不出现旧圆点前缀（四态同形零区分度）。
        for text in [
            status_menu_text(&connected),
            status_menu_text(&reconnecting),
            status_menu_text(&offline),
            status_menu_text(&unconfigured),
            status_menu_text_with_service(&connected, IdentityOwner::Service),
        ] {
            assert!(!text.contains('●'), "状态行不应带圆点前缀：{text}");
            assert!(
                text.starts_with("状态："),
                "状态行必须以「状态：」开头：{text}"
            );
        }
    }

    /// 错误摘要：跳过前导空行、trim、限长补 `…`；全空 → `None`；菜单行整体 ≤ 16 字错误 + 前缀。
    #[test]
    fn error_brief_takes_first_non_empty_line_and_bounds_it() {
        assert_eq!(brief_error("\n\nerr\nmore", 16).as_deref(), Some("err"));
        assert_eq!(brief_error("   ", 16), None);
        assert_eq!(brief_error("", 16), None);
        assert_eq!(
            brief_error("   connect refused  \nsecond", 16).as_deref(),
            Some("connect refused")
        );
        // 24 字 → 16 字 + 「…」（truncate_chars 加省略号）。
        let long = "错".repeat(24);
        let brief = brief_error(&long, 16).expect("有非空内容");
        assert_eq!(brief.chars().count(), 17);
        assert!(brief.ends_with('…'), "{brief}");

        // 菜单行 = 14 字前缀 + 最多 16 字 + 1 个省略号 = 31 字。
        let line = status_menu_text(&status(false, Some(&long)));
        assert!(line.starts_with("状态：重连中 · 最近错误："), "{line}");
        assert_eq!(line.chars().count(), 14 + 17, "{line}");
    }

    /// 「重连」行五态表（04 §4.2）：文案与启用态一一对应；不可生效的两态（未配置 / 已连接）置灰。
    #[test]
    fn reconnect_row_follows_state_and_config() {
        assert_eq!(
            reconnect_menu_text(TrayState::Offline, false),
            ("重新连接（未配置服务器）", false)
        );
        assert_eq!(
            reconnect_menu_text(TrayState::Offline, true),
            ("立即连接", true)
        );
        assert_eq!(
            reconnect_menu_text(TrayState::Reconnecting, true),
            ("立即重连", true)
        );
        assert_eq!(
            reconnect_menu_text(TrayState::Reconnecting, false),
            ("立即重连", true)
        );
        assert_eq!(
            reconnect_menu_text(TrayState::Connected, true),
            ("重新连接（当前已连接）", false)
        );
        assert_eq!(
            reconnect_menu_text(TrayState::ServiceOwned, true),
            ("重新连接", true)
        );
    }

    /// 勾选项标签：策略写在括号里（与主界面分段同名），服务接管时说明由服务处理且三态互不相同。
    #[test]
    fn allow_remote_label_states_the_policy() {
        let service = allow_remote_menu_text(IdentityOwner::Service, false);
        let confirm = allow_remote_menu_text(IdentityOwner::Gui, false);
        let auto = allow_remote_menu_text(IdentityOwner::Gui, true);
        assert_eq!(service, "允许被远程控制（由无人值守服务处理）");
        assert_eq!(confirm, "允许被远程控制（需要确认）");
        assert_eq!(auto, "允许被远程控制（自动接受）");
        // 标签不随勾选态变化（自动/确认只看策略，与勾选无关）。
        assert_eq!(
            allow_remote_menu_text(IdentityOwner::Service, true),
            service
        );
        for label in [service, confirm, auto] {
            assert!(label.starts_with("允许被远程控制"), "{label}");
        }
        assert_ne!(service, confirm);
        assert_ne!(service, auto);
        assert_ne!(confirm, auto);
    }

    /// 退出项：Windows 单词「退出」，macOS 按 HIG 带应用名。
    #[test]
    fn quit_label_is_platform_appropriate() {
        assert_eq!(quit_menu_text(false), "退出");
        assert_eq!(quit_menu_text(true), "退出 rust-tunnel");
    }

    /// tooltip 七种输入（04 §5.1 / §5.2）：都 ≤ 128 UTF-16 单元（含 NUL）、无占位符、非空；
    /// 含 40 字服务器与 2 位以上隧道数的极值情况也不超限。
    #[test]
    fn tooltips_fit_the_windows_limit_without_placeholders() {
        let long_server = "s".repeat(60);
        let mut connected = status(true, None);
        connected.rtt_ms = Some(1234.0);
        connected.active_tunnels = 9999;
        connected.server = long_server.clone();
        let mut no_rtt = connected.clone();
        no_rtt.rtt_ms = None;
        let mut offline_configured = status(false, None);
        offline_configured.server = long_server;
        let mut offline_unconfigured = status(false, None);
        offline_unconfigured.server = "   ".to_owned();

        let cases: [(String, &str); 7] = [
            (tooltip_text(&connected), "延迟：1234 ms · 活跃隧道：9999"),
            (tooltip_text(&no_rtt), "活跃隧道：9999"),
            (
                tooltip_text(&status(false, Some(&"e".repeat(120)))),
                "上次失败：",
            ),
            (tooltip_text(&status(false, Some("  \n "))), "重连中"),
            (tooltip_text(&offline_configured), "服务器："),
            (
                tooltip_text(&offline_unconfigured),
                "请在「设置 › 连接」填写服务器地址与口令",
            ),
            (
                tooltip_text_with_service(&status(true, None), IdentityOwner::Service),
                "仅作控制端在线",
            ),
        ];
        for (tip, needle) in &cases {
            let len = tooltip_utf16_len(tip);
            assert!(len <= 128, "tooltip 超 128 UTF-16 单元（{len}）：{tip}");
            assert!(
                !tip.contains('{') && !tip.contains('}'),
                "占位符未替换：{tip}"
            );
            assert_ne!(tip.as_str(), "", "tooltip 不能为空");
            assert!(tip.contains(needle), "缺少「{needle}」：{tip}");
        }
        // 服务/未配置两条的 head 与 §5.1 表一致。
        assert!(
            cases[5].0.starts_with("rust-tunnel — 未配置\n"),
            "{}",
            cases[5].0
        );
        assert!(
            cases[6].0.starts_with("rust-tunnel — 服务接管\n"),
            "{}",
            cases[6].0
        );
        // 未配置（离线且 server 空白）与离线（已配置）的 head 不同。
        assert!(
            cases[4].0.starts_with("rust-tunnel — 离线\n"),
            "{}",
            cases[4].0
        );
        // 无错误的重连 tooltip 只有一行 head。
        assert_eq!(cases[3].0, "rust-tunnel — 重连中");
        // 服务器超 40 字被截断（含省略号）而不是把 128 单元撑爆。
        assert!(
            cases[0].0.contains(&format!("服务器：{}…", "s".repeat(40))),
            "{}",
            cases[0].0
        );
    }

    /// 机械锁：`ids` 里的**每一个**常量都必须映射到一个动作（漏一个 = 那个菜单项点了没反应），
    /// 未知 id 必须得到 `None`（否则别的菜单事件会被我们误当成自己的动作）。
    #[test]
    fn every_menu_id_maps_to_an_action_and_unknown_ids_are_none() {
        let cases: &[(&str, TrayAction)] = &[
            (ids::SHOW, TrayAction::Show),
            (ids::REMOTE, TrayAction::Remote),
            (ids::SETTINGS, TrayAction::Settings),
            (ids::SERVICE, TrayAction::Service),
            (ids::RECONNECT, TrayAction::Reconnect),
            (ids::ALLOW_REMOTE, TrayAction::ToggleAllowRemote),
            (ids::QUIT, TrayAction::Quit),
        ];
        for (id, expected) in cases {
            assert_eq!(TrayAction::from_menu_id(id), Some(*expected), "菜单项 {id}");
        }
        // 表必须覆盖 `ids` 的**全部**常量（现在是 7 个）——加常量却漏测时这里先炸。
        assert_eq!(cases.len(), 7);

        // 只读项用的是裸字符串 id（刻意不在 `ids` 里），必须得到 `None`：它们被禁用、
        // 不会产生 MenuEvent，不该被当成动作。
        assert_eq!(TrayAction::from_menu_id(SERVICE_STATE_ID), None);
        assert_eq!(TrayAction::from_menu_id("status"), None);
        assert_eq!(TrayAction::from_menu_id("server"), None);
        // 真正的未知 id。
        assert_eq!(TrayAction::from_menu_id("nope"), None);
    }

    fn click(button: MouseButton, state: MouseButtonState) -> TrayIconEvent {
        TrayIconEvent::Click {
            id: tray_icon::TrayIconId::new("test"),
            position: tray_icon::dpi::PhysicalPosition::new(0.0, 0.0),
            rect: tray_icon::Rect::default(),
            button,
            button_state: state,
        }
    }

    /// 左键抬起/双击 = 还原窗口；按下事件必须**忽略**（否则一次点击触发两遍），
    /// 右键不能抢走菜单。
    #[test]
    fn left_click_restores_and_right_click_does_not() {
        assert_eq!(
            TrayAction::from_tray_event(&click(MouseButton::Left, MouseButtonState::Up), false),
            Some(TrayAction::Restore)
        );
        assert_eq!(
            TrayAction::from_tray_event(&click(MouseButton::Left, MouseButtonState::Down), false),
            None
        );
        assert_eq!(
            TrayAction::from_tray_event(&click(MouseButton::Right, MouseButtonState::Up), false),
            None
        );
        assert_eq!(
            TrayAction::from_tray_event(
                &TrayIconEvent::DoubleClick {
                    id: tray_icon::TrayIconId::new("test"),
                    position: tray_icon::dpi::PhysicalPosition::new(0.0, 0.0),
                    rect: tray_icon::Rect::default(),
                    button: MouseButton::Left,
                },
                false
            ),
            Some(TrayAction::Restore)
        );
        // 鼠标进出/移动不能触发窗口操作。
        assert_eq!(
            TrayAction::from_tray_event(
                &TrayIconEvent::Enter {
                    id: tray_icon::TrayIconId::new("test"),
                    position: tray_icon::dpi::PhysicalPosition::new(0.0, 0.0),
                    rect: tray_icon::Rect::default(),
                },
                false
            ),
            None
        );
    }

    /// macOS：菜单由左键触发，左键事件**一律**不能还原窗口（否则一次点击做两件事）。
    #[test]
    fn menu_on_left_click_ignores_left_clicks() {
        assert_eq!(
            TrayAction::from_tray_event(&click(MouseButton::Left, MouseButtonState::Up), true),
            None
        );
        assert_eq!(
            TrayAction::from_tray_event(&click(MouseButton::Left, MouseButtonState::Down), true),
            None
        );
        assert_eq!(
            TrayAction::from_tray_event(
                &TrayIconEvent::DoubleClick {
                    id: tray_icon::TrayIconId::new("test"),
                    position: tray_icon::dpi::PhysicalPosition::new(0.0, 0.0),
                    rect: tray_icon::Rect::default(),
                    button: MouseButton::Left,
                },
                true
            ),
            None
        );
    }

    /// 待确认后缀：只在 pending 时追加「 · 待确认接入」，且必须**保留**原首行文案；
    /// `pending == false` 时与原函数逐字相同（常量文案不能被后缀改掉）。
    #[test]
    fn pending_suffix_keeps_status_text_and_adds_marker() {
        let connected = status(true, None);
        let base = status_menu_text_with_service(&connected, IdentityOwner::Gui);
        let pending = status_menu_text_with_pending(&connected, IdentityOwner::Gui, true);
        assert!(pending.contains(&base), "待确认文案丢了原状态：{pending}");
        assert!(pending.contains("待确认接入"), "{pending}");
        assert_eq!(
            status_menu_text_with_pending(&connected, IdentityOwner::Gui, false),
            base,
            "pending=false 必须与原函数逐字相同"
        );

        // 服务接管 + 待确认：两条信息都要在（服务接管首行不能被后缀覆盖）。
        let owned = status_menu_text_with_pending(&connected, IdentityOwner::Service, true);
        assert!(owned.contains("服务接管中"), "{owned}");
        assert!(owned.contains("待确认接入"), "{owned}");
    }
}
