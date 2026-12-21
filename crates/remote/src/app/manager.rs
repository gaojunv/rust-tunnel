//! [`RemoteManager`]：`crates/client-gui` 消费的唯一门面，也是 UI 的唯一状态源。
//!
//! # 与控制通道的关系
//!
//! 实现 [`RemoteBridge`]：`crates/client` 的控制通道读循环把远程变体交给
//! [`RemoteManager::handle_control_message`]，并用 [`RemoteManager::attach`] 注入上行发送端。
//! 三个 trait 方法都**非阻塞**——它们跑在读循环里，任何阻塞都会拖住心跳与隧道消息。
//!
//! # 状态
//!
//! [`RemoteUiState`] 经 `tokio::sync::watch` 广播：UI 每帧读一次即可，里面只放小对象
//! （`Clone` 廉价）。所有状态变更都走 [`RemoteManager::update_ui`]。
//!
//! # 会话编排
//!
//! - 控制器：收到 `RemoteConnectGrant` → 记录授权并置 `Negotiating`，**等被控端确认**
//!   （`RemoteSessionResponse{accepted:true}`）→ 预计算握手 → [`crate::transport::TransportEstablisher::establish`]
//!   （中继/直连）→ [`crate::controller::run_controller`]。
//! - 被控端：收到 `RemoteSessionIncoming` 且 `enabled` → 按 [`ApprovalPolicy`] 决定：`Auto`
//!   或已信任对端则直接接受；`Confirm` 且未信任则挂起等用户
//!   [`RemoteManager::approve_pending`] / [`RemoteManager::reject_pending`]（[`APPROVAL_TIMEOUT`]
//!   到点自动拒绝）→ 登记一次性 token、回 `accepted` → `establish`
//!   → [`crate::controlled::run_controlled`]。
//!
//! 确认门控复用既有 `RemoteSessionResponse` 通道，不新增任何控制消息变体；服务端本来就无条件
//! 把被控端的响应转达给控制器，所以两端只需各自「延迟应答 / 等待应答」。
//!
//! 两者都接受 [`tokio_util::sync::CancellationToken`]，由 [`RemoteManager::abort_active`] 一键中断。

mod control;
mod io;
mod session;
mod state;

pub use state::{
    ActiveSessionInfo, RemoteManagerConfig, RemoteUiState, SessionRole, SessionState,
    DEFAULT_FRAME_RATE,
};
use crate::approval::{ApprovalPolicy, APPROVAL_TIMEOUT, APPROVAL_WAIT_TIMEOUT};
use crate::auth::PendingSessions;
use crate::controller::ControllerCommand;
use crate::error::{RemoteError, RemoteResult};
use crate::file::FileService;
use crate::input_buffer::InputBuffer;
use crate::screen::{Clipboard, FrameSink, InputSink, NullFrameSink, QualityPreset, ScreenSource};
use io::pump_outbound;
use rust_tunnel_common::protocol::{ControlMessage, RemoteMode, RemoteParams};
use rust_tunnel_common::remote_bridge::RemoteBridge;
use state::{Inner, PlatformHandles, ShareDir, ESTABLISH_TIMEOUT};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, Weak};
#[cfg(test)]
use std::time::Duration;
use tokio::sync::{mpsc, watch, Notify};
use tracing::{debug, warn};

/// 远程控制引擎门面。
pub struct RemoteManager {
    /// 构造参数。
    cfg: RemoteManagerConfig,
    /// 控制通道上行发送端。
    upstream: Mutex<Option<mpsc::Sender<ControlMessage>>>,
    /// 出站泵的唤醒句柄。`Some` = 已启动常驻泵（构造时有 Tokio 运行时）；`None` = 无运行时
    /// （仅少数同步单测），此时退回 [`Self::send_direct`] 的直接投递。
    out_pump: Option<Arc<Notify>>,
    /// 出站积压队列：**仅当**控制通道瞬时打满时才有内容（无上限）。由 [`Self::send`] 入队、
    /// [`pump_outbound`] 清空；乱序防御见 [`Self::send`] 的说明。
    out_backlog: Mutex<VecDeque<ControlMessage>>,
    /// 是否有一条积压消息正在被转发。为 `true` 时 [`Self::send`] 不再走同步快路径，保证 FIFO。
    out_inflight: AtomicBool,
    /// UI 状态广播端。
    ui_tx: watch::Sender<RemoteUiState>,
    /// 内部状态。
    inner: Mutex<Inner>,
    /// 已安装的平台实现。
    platform: RwLock<Option<PlatformHandles>>,
    /// 控制器侧画面上报目标。
    frame_sink: RwLock<Option<Arc<dyn FrameSink>>>,
    /// 当前控制器会话的命令投递端（输入 / 切档位 / 剪贴板 / 文件）。
    cmd_tx: Mutex<Option<mpsc::Sender<ControllerCommand>>>,
    /// 控制器侧输入缓冲（**跨会话复用同一个实例**，会话收尾时清空）。
    ///
    /// 输入不走 [`Self::cmd_tx`]：那条通道满即静默丢，而按键抬起丢了会让远端永久卡键。
    /// 见 [`InputBuffer`]。
    input: Arc<InputBuffer>,
    /// 被控端剪贴板实现。
    clipboard: RwLock<Option<Arc<dyn Clipboard>>>,
    /// 被控端共享目录（`share_dir` 为 `None` 时此处也是 `None`）。
    share: Option<ShareDir>,
    /// 自引用弱指针（供同步方法 `spawn` 使用）。
    self_weak: Weak<RemoteManager>,
    /// 被控端是否允许原生分辨率（4K）编码。
    ///
    /// 用原子而不是 `Inner` 锁：由 GUI 的 UI 线程在会话进行中随时调用，会话任务只在**开始**
    /// 时读一次；没必要为一次读抢内部锁。改动只影响下一次会话（编码宽度在协商后固定）。
    native_resolution: AtomicBool,
    /// 被控端/控制器是否**优先选择 H.265/HEVC**。
    ///
    /// 与 [`Self::native_resolution`] 同构：GUI 的 UI 线程随时可改，会话任务只在**开始**时读
    /// 一次；改动只影响下一次会话（codec 在协商后固定）。
    prefer_h265: AtomicBool,
    /// 被控端是否**优先 4:4:4（VP9 profile 1）**编码。
    ///
    /// 与 [`Self::prefer_h265`] 同构；优先级高于它（见 [`Self::set_prefer_444`]）。
    prefer_444: AtomicBool,
    /// 控制端会话开始时是否请求转发声音（用户偏好）。
    ///
    /// 工具条的扬声器开关与设置页共享这一位：开关同时作用于**当前会话**（发
    /// `SetAudioEnabled`）与**下一次会话**（`ControllerConfig.audio_enabled`）。
    audio_enabled_pref: AtomicBool,
    /// 构造时所在的 Tokio 运行时句柄。
    ///
    /// [`Self::set_enabled`] 由 GUI 的 UI 线程调用（**不在运行时上下文内**），此时
    /// `tokio::spawn` 会 panic；预登记必须走这个句柄。构造发生在 `block_on` 内，故句柄可用。
    rt: Option<tokio::runtime::Handle>,
    /// 被控端会话结束后是否自动锁定屏幕。
    ///
    /// 独立于 `ui_tx` 的原子位：被控端会话的收尾守卫（`controlled.rs` 的 `AutoLockOnExit`）
    /// 在 `Drop` 里**实时读取**，用户在会话进行中打开设置也必须生效。UI 侧另有
    /// [`RemoteUiState::auto_lock_on_disconnect`] 供显示。
    auto_lock_on_disconnect: Arc<AtomicBool>,
    /// 是否允许会话内路径迁移（中继 → P2P 打洞）。
    ///
    /// 与 [`Self::native_resolution`] 同构：会话任务只在**开始**时读一次（迁移运行时在数据面
    /// 建立后构造），运行中修改只影响下一次会话。
    punch_migration: AtomicBool,
    /// 用户偏好里的「允许被远程控制」开关（不含「仅控制端」模式压制）。
    ///
    /// 无人值守服务接管被控身份时本窗口进入仅控制端模式，`enabled` 被强制压成 false；
    /// 服务停止后要恢复到这个偏好值，故单独记一份。
    pref_enabled: AtomicBool,
    /// 是否处于「仅控制端」模式（服务实例承载被控身份期间）。
    controller_only: AtomicBool,
    /// 当前数据面 / 会合登记用的本端名字。
    ///
    /// 平时等于 `cfg.self_client_name`；仅控制端模式下改用派生名（`<name>#controller`），
    /// 避免与服务实例在会合服务器上争抢同一个 peer 名。
    self_name: RwLock<String>,
}

impl std::fmt::Debug for RemoteManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteManager")
            .field("client", &self.cfg.self_client_name)
            .field("platform", &self.cfg.platform)
            .finish_non_exhaustive()
    }
}

impl RemoteManager {
    /// 构造管理器（返回 `Arc`，内部自引用用于同步方法派生任务）。
    #[must_use]
    pub fn new(cfg: RemoteManagerConfig) -> Arc<Self> {
        let ui = RemoteUiState {
            enabled: cfg.enabled,
            self_platform: cfg.platform.clone(),
            quality: QualityPreset::default(),
            frame_rate: DEFAULT_FRAME_RATE,
            approval_policy: cfg.approval_policy,
            ..RemoteUiState::default()
        };
        let (ui_tx, _rx) = watch::channel(ui);
        // 共享目录在构造时就定下来：会话期间改目录会让正在传的文件落到别处。
        let share = cfg.share_dir.clone().map(|path| ShareDir {
            service: Arc::new(FileService::new(path.clone())),
            path,
        });
        // 出站泵：构造时常驻（见 `pump_outbound`）。无运行时上下文时不启用，退回直接投递。
        let rt = tokio::runtime::Handle::try_current().ok();
        let out_pump = rt.as_ref().map(|_| Arc::new(Notify::new()));
        let rt_field = rt.clone();
        let native_resolution = cfg.native_resolution;
        let prefer_h265 = cfg.prefer_h265;
        let prefer_444 = cfg.prefer_444;
        let audio_enabled_pref = cfg.audio_enabled;
        let punch_migration = cfg.punch_migration;
        let pref_enabled = cfg.enabled;
        let self_name_init = cfg.self_client_name.clone();
        let mgr = Arc::new_cyclic(|weak| Self {
            cfg,
            upstream: Mutex::new(None),
            out_pump,
            out_backlog: Mutex::new(VecDeque::new()),
            out_inflight: AtomicBool::new(false),
            ui_tx,
            inner: Mutex::new(Inner {
                pending: Arc::new(PendingSessions::new()),
                approval_timeout: APPROVAL_TIMEOUT,
                approval_wait_timeout: APPROVAL_WAIT_TIMEOUT,
                establish_timeout: ESTABLISH_TIMEOUT,
                ..Inner::default()
            }),
            platform: RwLock::new(None),
            frame_sink: RwLock::new(None),
            cmd_tx: Mutex::new(None),
            input: Arc::new(InputBuffer::new()),
            clipboard: RwLock::new(None),
            share,
            self_weak: weak.clone(),
            rt: rt_field,
            auto_lock_on_disconnect: Arc::new(AtomicBool::new(false)),
            native_resolution: AtomicBool::new(native_resolution),
            prefer_h265: AtomicBool::new(prefer_h265),
            prefer_444: AtomicBool::new(prefer_444),
            audio_enabled_pref: AtomicBool::new(audio_enabled_pref),
            punch_migration: AtomicBool::new(punch_migration),
            pref_enabled: AtomicBool::new(pref_enabled),
            controller_only: AtomicBool::new(false),
            self_name: RwLock::new(self_name_init),
        });
        // 泵在构造**之后**启动：它需要 `Arc` 的弱指针，且必须在运行时内 spawn。
        if let (Some(rt), Some(notify)) = (rt, mgr.out_pump.clone()) {
            rt.spawn(pump_outbound(Arc::downgrade(&mgr), notify));
        }
        mgr
    }

    /// 本端共享目录路径（未配置时 `None`）。
    #[must_use]
    pub fn share_dir(&self) -> Option<&std::path::Path> {
        self.share.as_ref().map(|s| s.path.as_path())
    }

    /// 取桥接句柄，交给 `crates/client` 的控制通道。
    #[must_use]
    pub fn bridge(self: &Arc<Self>) -> Arc<dyn RemoteBridge> {
        Arc::clone(self) as Arc<dyn RemoteBridge>
    }

    /// 订阅 UI 状态（UI 每帧读一次即可）。
    #[must_use]
    pub fn status(&self) -> watch::Receiver<RemoteUiState> {
        self.ui_tx.subscribe()
    }

    /// 当前状态快照。
    #[must_use]
    pub fn snapshot(&self) -> RemoteUiState {
        self.ui_tx.borrow().clone()
    }

    /// 截图评审 / 演示专用：把一份合成状态写入 UI 快照（不触发任何网络或会话逻辑）。
    ///
    /// 只有 `client-gui` 的演示模式（`RUST_TUNNEL_GUI_DEMO=1`）会调用；正常运行时没有调用方。
    /// 不放在 `#[cfg(test)]` 下是因为 UI 评审跑的是 release 构建的演示模式。
    #[doc(hidden)]
    pub fn preview_seed_ui(&self, seed: impl FnOnce(&mut RemoteUiState)) {
        self.update_ui(seed);
    }

    /// 请求连接某个客户端（控制器）。
    pub fn request_connect(&self, target_client: &str, mode: RemoteMode) {
        if !self.ui_tx.borrow().capability {
            self.update_ui(|s| s.last_error = Some("服务端未启用远程控制".to_owned()));
            return;
        }
        self.lock_inner().last_requested_mode = Some(mode);
        self.update_ui(|s| s.last_error = None);
        self.send(ControlMessage::RemoteConnectRequest {
            target_client: target_client.to_owned(),
            mode,
        });
    }

    /// 设置是否允许被远程控制；变化时上报 `RemoteAnnounce`。
    ///
    /// 关闭时只中断**本机作为被控端**的会话与待确认请求（见 [`Self::abort_controlled_session`]）；
    /// 本机正在控制别人的出站会话不受影响——开关语义是「**允许被**远程控制」，不是「允许发起」。
    pub fn set_enabled(&self, on: bool) {
        self.pref_enabled.store(on, Ordering::Relaxed);
        if self.controller_only.load(Ordering::Relaxed) {
            // 仅控制端模式下本端不承载被控身份：偏好照记，但不改有效开关、不预登记，
            // 也不对服务端宣告可被控（否则会在远程列表里多出一个控制端幽灵条目）。
            return;
        }
        self.update_ui(|s| s.enabled = on);
        self.announce();
        if on {
            // 刚打开开关：补一次预登记，别等到第一个会话才登记（见 `TransportEstablisher::prepare`）。
            self.prewarm();
        } else {
            self.abort_controlled_session();
        }
    }

    /// 切换「仅控制端」模式：无人值守服务接管被控身份期间为 `true`。
    ///
    /// 进入时把有效被控开关压成 false（保留用户偏好）、中止本机被控会话，并把数据面名字
    /// 换成 `<name>#controller`——服务实例正以原名登记在会合服务器上，同名会互相覆盖。
    /// 退出时换回原名并恢复用户偏好。
    pub fn set_controller_only(&self, on: bool) {
        if self.controller_only.swap(on, Ordering::SeqCst) == on {
            return;
        }
        if on {
            {
                let mut name = self
                    .self_name
                    .write()
                    .unwrap_or_else(PoisonError::into_inner);
                *name = format!("{}#controller", self.cfg.self_client_name);
            }
            self.update_ui(|s| s.enabled = false);
            // 控制通道本身也会因身份切换而重建：顺手收掉当前会话（含本机被控会话），
            // 避免残留一个还拿着旧身份的数据面会话。
            self.abort_active();
            self.announce();
            // 旧名字（`<name>`）的传输登记仍会被服务实例共用：必须释放，否则它的 15 秒
            // 心跳会与服务实例交替覆盖会合服务器上的同一 peer 条目（打洞/中继随机打到
            // 已不再承载会话的旧传输上）。
            self.reset_transport(false);
        } else {
            {
                let mut name = self
                    .self_name
                    .write()
                    .unwrap_or_else(PoisonError::into_inner);
                name.clone_from(&self.cfg.self_client_name);
            }
            let want = self.pref_enabled.load(Ordering::Relaxed);
            self.update_ui(|s| s.enabled = want);
            self.abort_active();
            self.announce();
            // 释放 `<name>#controller` 的登记，再按恢复后的名字重新预登记（两步串行，
            // 避免「先预登记、后释放」把刚建好的新传输释放掉）。
            self.reset_transport(want);
        }
    }

    /// 释放当前缓存的数据面传输；`prewarm_after` 为真时在释放完成后用**当前**名字重新
    /// 预登记（供让出身份结束后恢复被控端登记）。
    fn reset_transport(&self, prewarm_after: bool) {
        let Some(rt) = self.rt.clone() else {
            return;
        };
        let establisher = Arc::clone(&self.cfg.establisher);
        if !prewarm_after {
            rt.spawn(async move {
                establisher.release().await;
            });
            return;
        }
        let params = self.lock_inner().params.clone();
        let self_name = self.local_name();
        rt.spawn(async move {
            establisher.release().await;
            let Some(params) = params else {
                return;
            };
            if let Err(err) = establisher.prepare(&params, &self_name).await {
                warn!(error = %err, "数据面重新预登记失败；会话发起时会重新构造传输");
            }
        });
    }

    /// 当前是否处于「仅控制端」模式。
    #[must_use]
    pub fn is_controller_only(&self) -> bool {
        self.controller_only.load(Ordering::Relaxed)
    }

    /// 安装平台实现（截屏 + 输入注入）。安装后若已具备能力则重新上报显示器数。
    pub fn install_platform(&self, screen: Arc<dyn ScreenSource>, input: Arc<dyn InputSink>) {
        if let Ok(mut guard) = self.platform.write() {
            *guard = Some(PlatformHandles { screen, input });
        }
        if self.ui_tx.borrow().capability {
            self.announce();
        }
    }

    /// 安装控制器侧画面上报目标（UI 实现）。
    pub fn install_frame_sink(&self, sink: Arc<dyn FrameSink>) {
        if let Ok(mut guard) = self.frame_sink.write() {
            *guard = Some(sink);
        }
    }

    /// 安装被控端剪贴板实现（`arboard` 等）。
    pub fn install_clipboard(&self, clipboard: Arc<dyn Clipboard>) {
        if let Ok(mut guard) = self.clipboard.write() {
            *guard = Some(clipboard);
        }
    }

    /// 设置被控端是否允许**原生分辨率（4K）**编码（默认开启）。
    ///
    /// 只对**下一次**会话生效：编码宽度上限在会话开始、codec 协商完成后确定，运行中的会话
    /// 不重建编码器（重建会强制 IDR）。对端只支持 VP9 时该开关被忽略（仍按 1920 编码）。
    pub fn set_native_resolution(&self, on: bool) {
        self.native_resolution.store(on, Ordering::Relaxed);
    }

    /// 当前的原生分辨率偏好（UI 镜像；服务安装时把它写进 `host.toml`）。
    #[must_use]
    pub fn native_resolution(&self) -> bool {
        self.native_resolution.load(Ordering::Relaxed)
    }

    /// 设置是否**优先选择 H.265/HEVC**（默认开启）。
    ///
    /// 只对**下一次**会话生效：codec 在会话开始、协商完成后确定。任一侧不具备 H.265 能力时
    /// 该开关不改变结果（自动回退 H.264，再回退 VP9）。
    pub fn set_prefer_h265(&self, on: bool) {
        self.prefer_h265.store(on, Ordering::Relaxed);
    }

    /// 当前的 H.265 优先偏好（UI 镜像）。
    #[must_use]
    pub fn prefer_h265(&self) -> bool {
        self.prefer_h265.load(Ordering::Relaxed)
    }

    /// 设置是否**优先 4:4:4（VP9 profile 1）**（默认关闭）。
    ///
    /// 只对**下一次**会话生效：codec 在会话开始、协商完成后确定。优先级**高于**
    /// [`Self::set_prefer_h265`]：开启后即使双方都支持 H.264/H.265 也优先选 VP9（色度不
    /// 子采样，文字彩边最少）；控制器不支持 VP9 时按原规则回落 H.264/H.265，不会把会话逼死。
    pub fn set_prefer_444(&self, on: bool) {
        self.prefer_444.store(on, Ordering::Relaxed);
    }

    /// 当前的 4:4:4 优先偏好（UI 镜像；服务安装时把它写进 `host.toml`）。
    #[must_use]
    pub fn prefer_444(&self) -> bool {
        self.prefer_444.load(Ordering::Relaxed)
    }

    /// 设置是否允许**会话内路径迁移**（中继 → P2P 打洞，默认开启）。
    ///
    /// 只对**下一次**会话生效：迁移运行时在数据面建立后按当时的开关决定是否构造。
    pub fn set_punch_migration(&self, on: bool) {
        self.punch_migration.store(on, Ordering::Relaxed);
    }

    /// 当前的会话内迁移开关（UI 镜像）。
    #[must_use]
    pub fn punch_migration(&self) -> bool {
        self.punch_migration.load(Ordering::Relaxed)
    }

    /// 设置被控端接入确认策略。
    pub fn set_approval_policy(&self, policy: ApprovalPolicy) {
        self.update_ui(|s| s.approval_policy = policy);
    }

    /// 当前被控端接入确认策略。
    #[must_use]
    pub fn approval_policy(&self) -> ApprovalPolicy {
        self.ui_tx.borrow().approval_policy
    }

    /// 设置只读模式（默认关闭）。
    ///
    /// 只读模式下 [`Self::handle_incoming`] 会在 `RemoteSessionIncoming` 阶段直接拒绝
    /// 「完全控制」与「仅文件传输」，只接受 [`RemoteMode::ViewOnly`]。macOS 登录窗口
    /// agent 用它把「登录窗口没有注入通道」这件事变成协议层的明确拒绝，而不是让控制器
    /// 以为拿到了完全控制、输入却全部落空。
    pub fn set_read_only(&self, read_only: bool) {
        self.lock_inner().read_only = read_only;
    }

    /// 设置「被控端会话结束后自动锁定屏幕」。
    ///
    /// 原子位供被控端会话收尾守卫实时读取（会话进行中打开也立即生效），同时写进 UI 状态
    /// 供「远程」Tab 与「无人值守安装」读取。
    pub fn set_auto_lock_on_disconnect(&self, on: bool) {
        self.auto_lock_on_disconnect.store(on, Ordering::Relaxed);
        self.update_ui(|s| s.auto_lock_on_disconnect = on);
    }

    /// 当前「会话结束后自动锁定屏幕」偏好。
    #[must_use]
    pub fn auto_lock_on_disconnect(&self) -> bool {
        self.auto_lock_on_disconnect.load(Ordering::Relaxed)
    }

    /// 当前「会话开始时请求转发声音」偏好。
    #[must_use]
    pub fn audio_enabled(&self) -> bool {
        self.audio_enabled_pref.load(Ordering::Relaxed)
    }

    /// 清空信任列表。
    pub fn clear_trusted(&self) {
        self.update_ui(|s| s.trusted_peers.clear());
    }

    /// 把一个对端客户端名加入信任列表（幂等；命中后接入免弹窗确认）。
    ///
    /// 供 GUI 启动时把持久化在 `gui.toml` 的信任名单种回引擎，也供审批弹窗的「信任」复用；
    /// 与 [`Self::untrust`] / [`Self::clear_trusted`] 对称。
    pub fn trust_peer(&self, name: String) {
        if name.is_empty() {
            return;
        }
        self.update_ui(move |s| {
            if !s.trusted_peers.iter().any(|n| n == &name) {
                s.trusted_peers.push(name);
            }
        });
    }

    /// 从信任列表移除某个对端名。
    pub fn untrust(&self, name: &str) {
        let name = name.to_owned();
        self.update_ui(move |s| s.trusted_peers.retain(|n| n != &name));
    }

    /// 注入确认时限（仅测试用，避免真等 45s）。
    #[cfg(test)]
    pub(crate) fn set_timeouts(&self, approval: Duration, wait: Duration) {
        let mut inner = self.lock_inner();
        inner.approval_timeout = approval;
        inner.approval_wait_timeout = wait;
    }

    /// 注入建立阶段超时（仅测试用，避免真等 [`ESTABLISH_TIMEOUT`]）。
    #[cfg(test)]
    pub(crate) fn set_establish_timeout(&self, timeout: Duration) {
        self.lock_inner().establish_timeout = timeout;
    }

    /// 被控端挂起会话表（**仅测试**）。
    ///
    /// 让端到端用例对**管理器真实的那张表**下断言，而不是自己再造一张空表——后者只能证明
    /// 「空表里没有 token」，证明不了「拒绝/超时路径没有往表里登记」。
    #[cfg(test)]
    pub(crate) fn pending_sessions(&self) -> Arc<PendingSessions> {
        Arc::clone(&self.lock_inner().pending)
    }

    // ── 内部辅助 ───────────────────────────────────────────────────────

    /// 锁内部状态（容忍中毒）。
    fn lock_inner(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 锁上行发送端（容忍中毒）。
    fn lock_upstream(&self) -> MutexGuard<'_, Option<mpsc::Sender<ControlMessage>>> {
        self.upstream
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 锁出站积压队列（容忍中毒）。
    fn lock_backlog(&self) -> MutexGuard<'_, VecDeque<ControlMessage>> {
        self.out_backlog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 锁会话命令发送端（容忍中毒）。
    fn lock_cmd(&self) -> MutexGuard<'_, Option<mpsc::Sender<ControllerCommand>>> {
        self.cmd_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 投递一条会话命令（无会话或队列满时静默丢弃）。
    fn send_command(&self, cmd: ControllerCommand) {
        if let Some(tx) = self.lock_cmd().as_ref() {
            if tx.try_send(cmd).is_err() {
                debug!("会话命令队列满或会话已结束，丢弃命令");
            }
        } else {
            debug!("当前无控制器会话，丢弃命令");
        }
    }

    /// 让数据面提前完成会合服务器登记（见 [`TransportEstablisher::prepare`]）。
    ///
    /// 只在**本端允许被远程控制**时做：关闭时既不会出现在别人的「可远程」列表里，也没必要
    /// 登记。关闭开关后**不主动撤销**登记——登记只代表「在线存在」，建立会话仍需服务端签发的
    /// 一次性 token，而被控端关闭的客户端服务端根本不会签发。
    fn prewarm(&self) {
        if !self.ui_tx.borrow().enabled {
            return;
        }
        let params = self.lock_inner().params.clone();
        let Some(params) = params else {
            debug!("会合参数尚未下发，跳过预登记");
            return;
        };
        let self_name = self.local_name();
        let Some(rt) = self.rt.clone() else {
            // 无运行时上下文（如未在 Tokio 内构造管理器的单测）：跳过即可，首个会话仍会
            // 在 `establish` 时构造传输。
            debug!("无 Tokio 运行时句柄，跳过数据面预登记");
            return;
        };
        let establisher = Arc::clone(&self.cfg.establisher);
        rt.spawn(async move {
            if let Err(err) = establisher.prepare(&params, &self_name).await {
                warn!(error = %err, "数据面预登记失败；会话发起时会重新构造传输");
            }
        });
    }

    /// 读平台实现（容忍中毒）。
    fn read_platform(&self) -> RwLockReadGuard<'_, Option<PlatformHandles>> {
        self.platform
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 取画面上报目标（未安装时用空实现）。
    fn frame_sink_arc(&self) -> Arc<dyn FrameSink> {
        self.frame_sink
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| Arc::new(NullFrameSink))
    }

    /// 本端客户端名（远程接入中的对端标识）。
    fn local_name(&self) -> String {
        self.self_name
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 当前会合参数（未收到 `RemoteCapability` 时为 `Err`）。
    fn current_params(&self) -> RemoteResult<RemoteParams> {
        self.lock_inner()
            .params
            .clone()
            .ok_or_else(|| RemoteError::Unavailable("尚未收到服务端远程控制能力通告".to_owned()))
    }

    /// 显示器数量（优先用平台实现）。
    fn display_count(&self) -> u32 {
        let from_platform = self
            .read_platform()
            .as_ref()
            .map(|p| p.screen.displays().len());
        match from_platform {
            Some(n) => u32::try_from(n).unwrap_or(self.cfg.displays),
            None => self.cfg.displays,
        }
    }

    /// 上行发送一条控制消息（**非阻塞**入口）。
    ///
    /// # 为什么不能直接 `try_send`
    ///
    /// 控制通道容量只有 32，且与隧道/心跳/agent 流量共享。用 `try_send` 时瞬时打满会**静默丢掉
    /// 关键生命周期消息**（`RemoteSessionResponse{accepted:true}`、`RemoteSessionEnd`、拒绝响应…），
    /// 控制器于是只能白等到 `APPROVAL_WAIT_TIMEOUT`，用户看到的是「卡住」。
    ///
    /// # 设计（快路径 + 常驻泵）
    ///
    /// - **快路径**（通道尚有余量、且无积压/无在途转发）：直接 `try_send`，保持与旧实现一致的
    ///   **同步投递**语义——控制通道读循环与 UI 立即能看到消息。
    /// - **拥塞路径**：一旦 `try_send` 打满，消息转入 [`Self::out_backlog`]，并唤醒常驻泵
    ///   [`pump_outbound`] 用 `Sender::send().await` 转发（通道满时挂起等待，**绝不丢**）。
    ///
    /// # 保序（关键）
    ///
    /// 快路径的判断（`积压为空 && 无在途`）与 `try_send` 都在**积压锁内**完成；一旦进入拥塞路径，
    /// 泵在排空前一直保持 `out_inflight=true`，使后续 `send` 一律入队而非插队——所以**
    /// 任何两条消息都不会乱序**。无运行时（无泵）时退回 [`Self::send_direct`]，语义同旧的 `try_send`。
    ///
    /// 尚未 `attach` 或控制通道已断开时与旧行为一致：丢弃并记日志（此时确实无处可发）。
    ///
    /// 注意：数据面命令走 [`Self::send_command`]，那是**另一条**队列，且允许在拥塞时丢弃——
    /// 丢一条鼠标/键盘输入事件是可接受的，与「会话级生命周期消息」不同。
    fn send(&self, msg: ControlMessage) {
        // 无运行时/无泵：退回直接投递（与旧语义一致）。
        if self.out_pump.is_none() {
            self.send_direct(msg);
            return;
        }
        let Some(tx) = self.lock_upstream().clone() else {
            debug!("控制通道尚未就绪或已断开，丢弃远程消息");
            return;
        };
        // 积压锁内含「判断 + 投递/入队」，与泵的取件互斥，保证 FIFO（见方法文档）。
        {
            let mut backlog = self.lock_backlog();
            if backlog.is_empty() && !self.out_inflight.load(Ordering::Acquire) {
                match tx.try_send(msg) {
                    Ok(()) => return,
                    // 通道打满：转入积压，交给泵用 `send().await` 转发，绝不丢。
                    Err(mpsc::error::TrySendError::Full(msg)) => backlog.push_back(msg),
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        debug!("控制通道已关闭，丢弃远程消息");
                        return;
                    }
                }
            } else {
                backlog.push_back(msg);
            }
        }
        if let Some(notify) = self.out_pump.as_ref() {
            notify.notify_one();
        }
    }

    /// 直接向控制通道投递（**仅**在无运行时、没有出站泵可依赖时兜底；语义同旧的 `try_send`）。
    fn send_direct(&self, msg: ControlMessage) {
        let guard = self.lock_upstream();
        if let Some(tx) = guard.as_ref() {
            if tx.try_send(msg).is_err() {
                debug!("控制通道上行拥塞或已断开，丢弃远程消息");
            }
        } else {
            debug!("控制通道尚未就绪，丢弃远程消息");
        }
    }

    /// 变更 UI 状态。
    fn update_ui(&self, f: impl FnOnce(&mut RemoteUiState)) {
        self.ui_tx.send_modify(f);
    }

    /// 上报 `RemoteAnnounce`。
    fn announce(&self) {
        let enabled = self.ui_tx.borrow().enabled;
        let displays = self.display_count();
        self.send(ControlMessage::RemoteAnnounce {
            enabled,
            platform: self.cfg.platform.clone(),
            displays,
        });
    }
}

#[cfg(test)]
mod tests;
