use std::sync::{atomic::AtomicBool, Arc, Mutex, OnceLock};

use tokio::sync::watch;

use rust_tunnel_client::{ClientConfig, ClientStatus, LogBuffer};
use rust_tunnel_remote::RemoteManager;

use crate::service_watch::IdentityOwner;

pub struct AppState {
    pub status_rx: watch::Receiver<ClientStatus>,
    pub status_tx: Arc<watch::Sender<ClientStatus>>,
    pub log_buffer: Arc<LogBuffer>,
    pub config: Arc<Mutex<Option<ClientConfig>>>,
    pub reconnect_requested: Arc<AtomicBool>,
    pub should_exit: Arc<AtomicBool>,
    /// 客户端自更新桥接：控制通道读循环把 `ClientUpdate*` 消息交给它，GUI 每帧读快照。
    pub update: Arc<crate::update::UpdateBridge>,
    /// 客户端身份的当前归属：Windows 服务在跑时本进程**不注册**（服务端按客户端名唯一，
    /// 同名会互相踢）。由 [`crate::service_watch`] 的轮询任务持续刷新；初值
    /// [`IdentityOwner::Gui`]，对从不安装服务的用户就是今天的行为。
    ///
    /// UI 只读这个接收端（`watch` 是同步的，不需要锁，也不会阻塞 UI 线程）。
    pub service_owner_rx: watch::Receiver<IdentityOwner>,
    /// 归属的发布端：交给服务状态轮询任务写。非 Windows 上没人写，恒为初值。
    pub service_owner_tx: Arc<watch::Sender<IdentityOwner>>,
    /// 远程控制引擎：由后台运行时线程在配置就绪后构造并注入；GUI 每帧读取。
    ///
    /// 用 `Mutex<Option<..>>` 而非 `OnceLock`：引擎构造依赖运行时才拿到的客户端配置
    /// （服务端地址/客户端名），且需在控制通道启动前完成。
    remote: Mutex<Option<Arc<RemoteManager>>>,
    /// 主窗口的 egui 上下文：后台状态变化（状态广播 / 日志 / 远程引擎 / 更新桥接）据此
    /// 唤醒重绘。主窗口**不做固定节拍重绘**——macOS 上持续呈现会让 Metal 呈现池常驻约
    /// 90 MB 脏内存，故改为事件驱动（见 `main.rs` 的 `spawn_ui_wake_pump`）。
    repaint_ctx: OnceLock<egui::Context>,
}

impl AppState {
    #[must_use]
    pub fn new(initial_status: ClientStatus) -> Self {
        let (tx, rx) = watch::channel(initial_status);
        let tx = Arc::new(tx);
        let (owner_tx, owner_rx) = watch::channel(IdentityOwner::Gui);
        Self {
            status_rx: rx,
            status_tx: tx,
            log_buffer: Arc::new(LogBuffer::default()),
            config: Arc::new(Mutex::new(None)),
            reconnect_requested: Arc::new(AtomicBool::new(false)),
            should_exit: Arc::new(AtomicBool::new(false)),
            update: Arc::new(crate::update::UpdateBridge::new()),
            service_owner_rx: owner_rx,
            service_owner_tx: Arc::new(owner_tx),
            remote: Mutex::new(None),
            repaint_ctx: OnceLock::new(),
        }
    }

    /// 绑定主窗口的 egui 上下文（eframe 创建窗口后调用一次）；之后 [`Self::request_repaint`]
    /// 才能从任意后台线程叫醒 UI。
    pub fn attach_ctx(&self, ctx: egui::Context) {
        let _ = self.repaint_ctx.set(ctx);
    }

    /// 叫醒主窗口重绘一帧（任意线程可调；未绑定 ctx 时为无操作）。
    pub fn request_repaint(&self) {
        if let Some(ctx) = self.repaint_ctx.get() {
            ctx.request_repaint();
        }
    }

    /// 当前谁在承载客户端身份（UI 每帧读取，`watch` 读取是同步且廉价的）。
    #[must_use]
    pub fn service_owner(&self) -> IdentityOwner {
        *self.service_owner_rx.borrow()
    }

    /// 注入远程控制引擎（后台运行时线程调用一次）。
    pub fn set_remote(&self, manager: Arc<RemoteManager>) {
        if let Ok(mut guard) = self.remote.lock() {
            *guard = Some(manager);
        }
    }

    /// 取远程控制引擎（未就绪时为 `None`）。
    #[must_use]
    pub fn remote(&self) -> Option<Arc<RemoteManager>> {
        self.remote.lock().ok().and_then(|guard| guard.clone())
    }

    #[must_use]
    pub fn config_snapshot(&self) -> Option<ClientConfig> {
        self.config.lock().ok().and_then(|g| g.clone())
    }

    pub fn set_config(&self, cfg: Option<ClientConfig>) {
        if let Ok(mut g) = self.config.lock() {
            *g = cfg;
        }
    }
}
