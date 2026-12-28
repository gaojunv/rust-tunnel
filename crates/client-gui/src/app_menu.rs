//! macOS 原生顶部菜单栏（`NSApp.mainMenu`）。
//!
//! winit 在事件循环初始化时给应用装了一份极简英文默认菜单（About / Services / Hide /
//! Quit），eframe 没有菜单 API。应用首帧（winit 之后）用 [`install_once`] 把它整体替换为
//! 中文菜单：
//! - **RustTunnel**：关于、设置…（⌘,）、服务、隐藏、退出
//! - **编辑**：撤销 / 重做 / 剪切 / 复制 / 粘贴 / 全选（转发为 egui 事件给焦点输入框）
//! - **视图**：切换全屏（⌃⌘F，AppKit `toggleFullScreen:`，作用于当前 key 窗口）
//! - **窗口**：最小化 / 缩放 / 前置全部（AppKit 标准 selector）
//! - **帮助**：使用文档 / 报告问题（浏览器打开仓库）
//!
//! 自定义菜单项（设置…、编辑、帮助）通过一个 `NSObject` 子类 target 把动作放进全局队列
//! [`take_actions`]，由主窗口 `update` 每帧取走：「设置…」复用托盘动作
//! [`TrayAction::Settings`](crate::tray::TrayAction::Settings)（切到主窗口设置 Tab 并显示），
//! 编辑动作由 [`apply_edit`] 注入 egui 事件。
//!
//! 只在 macOS 编译实际逻辑；其它平台 [`take_actions`] 恒为空，调用方无需 cfg。

use std::sync::Mutex;

/// 菜单触发的应用级动作（`update` 每帧从 [`take_actions`] 取走）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MenuAction {
    /// 「设置…」：切到主窗口设置 Tab 并显示（与托盘「设置…」同一入口）。
    Settings,
    /// 「编辑」菜单里的文本编辑动作（转发给 egui 焦点输入框）。
    Edit(EditAction),
}

/// 「编辑」菜单里的文本编辑动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditAction {
    /// 撤销（⌘Z）。
    Undo,
    /// 重做（⇧⌘Z）。
    Redo,
    /// 剪切（⌘X）。
    Cut,
    /// 复制（⌘C）。
    Copy,
    /// 粘贴（⌘V）。
    Paste,
    /// 全选（⌘A）。
    SelectAll,
}

#[cfg(target_os = "macos")]
static PENDING: Mutex<Vec<MenuAction>> = Mutex::new(Vec::new());

/// 主窗口 egui 上下文：菜单点击回调里据此叫醒一次重绘（主窗口为事件驱动，不自动刷新）。
#[cfg(target_os = "macos")]
static MENU_CTX: Mutex<Option<egui::Context>> = Mutex::new(None);

/// 菜单 target 的回调（主线程）把动作放进队列，并唤醒主窗口来处理。
#[cfg(target_os = "macos")]
fn push(action: MenuAction) {
    if let Ok(mut queue) = PENDING.lock() {
        queue.push(action);
    }
    if let Ok(ctx) = MENU_CTX.lock() {
        if let Some(ctx) = ctx.as_ref() {
            ctx.request_repaint();
        }
    }
}

/// 安装原生菜单（幂等；必须在 winit 初始化事件循环之后调用——放在首帧 `update` 开头）。
pub(crate) fn install_once(ctx: &egui::Context) {
    #[cfg(target_os = "macos")]
    macos::install_once(ctx);
    #[cfg(not(target_os = "macos"))]
    let _ = ctx;
}

/// 取走菜单触发的动作（`update` 每帧调用；取走即清）。
pub(crate) fn take_actions() -> Vec<MenuAction> {
    #[cfg(target_os = "macos")]
    {
        PENDING
            .lock()
            .map(|mut queue| std::mem::take(&mut *queue))
            .unwrap_or_default()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// 把编辑动作注入 egui（`update` 开头、绘制任何 UI 之前调用）。
///
/// 菜单项命中 ⌘C/⌘V 等快捷键时 AppKit 会先消费按键事件（winit 收不到 KeyDown），所以
/// 这里把动作还原成 egui 事件，让当前获得焦点的 `TextEdit` 照常响应。
pub(crate) fn apply_edit(ctx: &egui::Context, action: EditAction) {
    match action {
        EditAction::Copy => ctx.input_mut(|i| i.events.push(egui::Event::Copy)),
        EditAction::Cut => ctx.input_mut(|i| i.events.push(egui::Event::Cut)),
        EditAction::Paste => {
            if let Some(text) = read_clipboard_text() {
                ctx.input_mut(|i| i.events.push(egui::Event::Paste(text)));
            }
        }
        EditAction::SelectAll => push_key(ctx, egui::Key::A, egui::Modifiers::COMMAND),
        EditAction::Undo => push_key(ctx, egui::Key::Z, egui::Modifiers::COMMAND),
        EditAction::Redo => push_key(
            ctx,
            egui::Key::Z,
            egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
        ),
    }
}

/// 注入一次按键（pressed=true，无 repeat）。
fn push_key(ctx: &egui::Context, key: egui::Key, modifiers: egui::Modifiers) {
    ctx.input_mut(|i| {
        i.events.push(egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        });
    });
}

/// 读系统剪贴板纯文本（粘贴菜单用）。
///
/// macOS 直接走 `NSPasteboard`（主线程同步读，纯文本瞬时返回）；其它平台没有原生菜单，
/// 恒为 `None`。
fn read_clipboard_text() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        macos::read_clipboard_text()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, Ordering};

    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject, Sel};
    use objc2::{define_class, msg_send, sel, MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSEventModifierFlags, NSMenu, NSMenuItem, NSPasteboard,
        NSPasteboardTypeString, NSWorkspace,
    };
    use objc2_foundation::{NSObjectProtocol, NSString, NSURL};

    use super::{EditAction, MenuAction};

    /// 帮助菜单链接（项目仓库）。
    const DOCS_URL: &str = "https://github.com/gaojunv/rust-tunnel#readme";
    const ISSUES_URL: &str = "https://github.com/gaojunv/rust-tunnel/issues";

    thread_local! {
        /// 自定义菜单项的 target：`NSMenuItem.target` 是弱引用，必须由我们保活。
        static TARGET: RefCell<Option<Retained<MenuTarget>>> = const { RefCell::new(None) };
    }

    define_class!(
        // SAFETY: NSObject 没有子类化要求；MenuTarget 没有 ivars、不实现 Drop。
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "RustTunnelMenuTarget"]
        struct MenuTarget;

        impl MenuTarget {
            #[unsafe(method(rtSettings:))]
            fn settings(&self, _sender: Option<&AnyObject>) {
                super::push(MenuAction::Settings);
            }

            #[unsafe(method(rtUndo:))]
            fn undo(&self, _sender: Option<&AnyObject>) {
                super::push(MenuAction::Edit(EditAction::Undo));
            }

            #[unsafe(method(rtRedo:))]
            fn redo(&self, _sender: Option<&AnyObject>) {
                super::push(MenuAction::Edit(EditAction::Redo));
            }

            #[unsafe(method(rtCut:))]
            fn cut(&self, _sender: Option<&AnyObject>) {
                super::push(MenuAction::Edit(EditAction::Cut));
            }

            #[unsafe(method(rtCopy:))]
            fn copy(&self, _sender: Option<&AnyObject>) {
                super::push(MenuAction::Edit(EditAction::Copy));
            }

            #[unsafe(method(rtPaste:))]
            fn paste(&self, _sender: Option<&AnyObject>) {
                super::push(MenuAction::Edit(EditAction::Paste));
            }

            #[unsafe(method(rtSelectAll:))]
            fn select_all(&self, _sender: Option<&AnyObject>) {
                super::push(MenuAction::Edit(EditAction::SelectAll));
            }

            #[unsafe(method(rtOpenDocs:))]
            fn open_docs(&self, _sender: Option<&AnyObject>) {
                open_url(DOCS_URL);
            }

            #[unsafe(method(rtOpenIssues:))]
            fn open_issues(&self, _sender: Option<&AnyObject>) {
                open_url(ISSUES_URL);
            }
        }

        unsafe impl NSObjectProtocol for MenuTarget {}
    );

    pub(super) fn install_once(ctx: &egui::Context) {
        if let Ok(mut slot) = super::MENU_CTX.lock() {
            if slot.is_none() {
                *slot = Some(ctx.clone());
            }
        }
        static INSTALLED: AtomicBool = AtomicBool::new(false);
        if INSTALLED.load(Ordering::Relaxed) {
            return;
        }
        let Some(mtm) = MainThreadMarker::new() else {
            return; // 首帧必在主线程；拿不到就不装（下帧再试）
        };
        INSTALLED.store(true, Ordering::Relaxed);

        let app = NSApplication::sharedApplication(mtm);
        // SAFETY: 在主线程序上分配 + 初始化一个无 ivars 的 NSObject 子类。
        let target: Retained<MenuTarget> = unsafe {
            let this = mtm.alloc::<MenuTarget>().set_ivars(());
            msg_send![super(this), init]
        };
        TARGET.with(|slot| *slot.borrow_mut() = Some(target.clone()));
        let target = target.as_ref();

        let cmd = NSEventModifierFlags::Command;
        let menubar = NSMenu::new(mtm);

        // ── 应用菜单（标题不显示，系统用 CFBundleName 作加粗应用名）──
        let app_menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("Rust Tunnel"));
        app_menu.addItem(&item(
            mtm,
            "关于 Rust Tunnel",
            Some(sel!(orderFrontStandardAboutPanel:)),
            "",
            None,
            None,
        ));
        app_menu.addItem(&NSMenuItem::separatorItem(mtm));
        app_menu.addItem(&item(
            mtm,
            "设置…",
            Some(sel!(rtSettings:)),
            ",",
            Some(cmd),
            Some(target),
        ));
        app_menu.addItem(&NSMenuItem::separatorItem(mtm));
        let services_menu = NSMenu::new(mtm);
        let services_item = item(mtm, "服务", None, "", None, None);
        services_item.setSubmenu(Some(&services_menu));
        app_menu.addItem(&services_item);
        app.setServicesMenu(Some(&services_menu));
        app_menu.addItem(&NSMenuItem::separatorItem(mtm));
        app_menu.addItem(&item(
            mtm,
            "隐藏 Rust Tunnel",
            Some(sel!(hide:)),
            "h",
            None,
            None,
        ));
        app_menu.addItem(&item(
            mtm,
            "隐藏其他",
            Some(sel!(hideOtherApplications:)),
            "h",
            Some(cmd | NSEventModifierFlags::Option),
            None,
        ));
        app_menu.addItem(&item(
            mtm,
            "全部显示",
            Some(sel!(unhideAllApplications:)),
            "",
            None,
            None,
        ));
        app_menu.addItem(&NSMenuItem::separatorItem(mtm));
        app_menu.addItem(&item(
            mtm,
            "退出 Rust Tunnel",
            Some(sel!(terminate:)),
            "q",
            None,
            None,
        ));
        let app_item = NSMenuItem::new(mtm);
        app_item.setSubmenu(Some(&app_menu));
        menubar.addItem(&app_item);

        // ── 编辑 ──
        let edit_menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("编辑"));
        edit_menu.addItem(&item(
            mtm,
            "撤销",
            Some(sel!(rtUndo:)),
            "z",
            Some(cmd),
            Some(target),
        ));
        edit_menu.addItem(&item(
            mtm,
            "重做",
            Some(sel!(rtRedo:)),
            "z",
            Some(cmd | NSEventModifierFlags::Shift),
            Some(target),
        ));
        edit_menu.addItem(&NSMenuItem::separatorItem(mtm));
        edit_menu.addItem(&item(
            mtm,
            "剪切",
            Some(sel!(rtCut:)),
            "x",
            Some(cmd),
            Some(target),
        ));
        edit_menu.addItem(&item(
            mtm,
            "复制",
            Some(sel!(rtCopy:)),
            "c",
            Some(cmd),
            Some(target),
        ));
        edit_menu.addItem(&item(
            mtm,
            "粘贴",
            Some(sel!(rtPaste:)),
            "v",
            Some(cmd),
            Some(target),
        ));
        edit_menu.addItem(&item(
            mtm,
            "全选",
            Some(sel!(rtSelectAll:)),
            "a",
            Some(cmd),
            Some(target),
        ));
        add_submenu(mtm, &menubar, &edit_menu);

        // ── 视图 ──
        let view_menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("视图"));
        view_menu.addItem(&item(
            mtm,
            "切换全屏",
            Some(sel!(toggleFullScreen:)),
            "f",
            Some(cmd | NSEventModifierFlags::Control),
            None,
        ));
        add_submenu(mtm, &menubar, &view_menu);

        // ── 窗口 ──
        let window_menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("窗口"));
        window_menu.addItem(&item(
            mtm,
            "最小化",
            Some(sel!(performMiniaturize:)),
            "m",
            None,
            None,
        ));
        window_menu.addItem(&item(
            mtm,
            "缩放",
            Some(sel!(performZoom:)),
            "",
            None,
            None,
        ));
        window_menu.addItem(&NSMenuItem::separatorItem(mtm));
        window_menu.addItem(&item(
            mtm,
            "前置全部",
            Some(sel!(arrangeInFront:)),
            "",
            None,
            None,
        ));
        add_submenu(mtm, &menubar, &window_menu);

        // ── 帮助 ──
        let help_menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("帮助"));
        help_menu.addItem(&item(
            mtm,
            "使用文档",
            Some(sel!(rtOpenDocs:)),
            "",
            None,
            Some(target),
        ));
        help_menu.addItem(&item(
            mtm,
            "报告问题",
            Some(sel!(rtOpenIssues:)),
            "",
            None,
            Some(target),
        ));
        add_submenu(mtm, &menubar, &help_menu);
        app.setHelpMenu(Some(&help_menu));

        app.setMainMenu(Some(&menubar));
    }

    /// 建一个菜单项（`key` 为空串表示无快捷键；`modifiers` 为 `None` 时沿用系统默认 ⌘）。
    fn item(
        mtm: MainThreadMarker,
        title: &str,
        action: Option<Sel>,
        key: &str,
        modifiers: Option<NSEventModifierFlags>,
        target: Option<&MenuTarget>,
    ) -> Retained<NSMenuItem> {
        // SAFETY: title/key 是合法 NSString；action 是本模块或 AppKit 已注册的 selector。
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str(title),
                action,
                &NSString::from_str(key),
            )
        };
        if let Some(mask) = modifiers {
            item.setKeyEquivalentModifierMask(mask);
        }
        if let Some(target) = target {
            // SAFETY: target 是 MenuTarget（NSObject 子类），只配给本模块自定义的 rt* selector。
            unsafe { item.setTarget(Some(target)) };
        }
        item
    }

    /// 把子菜单挂到主菜单（顶层菜单项标题由子菜单自己的标题决定）。
    fn add_submenu(mtm: MainThreadMarker, menubar: &NSMenu, menu: &NSMenu) {
        let item = NSMenuItem::new(mtm);
        item.setSubmenu(Some(menu));
        menubar.addItem(&item);
    }

    /// 读系统剪贴板纯文本（`NSPasteboardTypeString`）。
    pub(super) fn read_clipboard_text() -> Option<String> {
        // SAFETY: AppKit 常量（UTI 字符串指针），进程生命周期内有效且只读。
        let text_type = unsafe { NSPasteboardTypeString };
        NSPasteboard::generalPasteboard()
            .stringForType(text_type)
            .map(|s| s.to_string())
    }

    /// 用默认浏览器打开 URL。
    fn open_url(url: &str) {
        let Some(ns_url) = NSURL::URLWithString(&NSString::from_str(url)) else {
            return;
        };
        let _ = NSWorkspace::sharedWorkspace().openURL(&ns_url);
    }
}
