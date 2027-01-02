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

use crate::approval::{ApprovalPolicy, APPROVAL_TIMEOUT, APPROVAL_WAIT_TIMEOUT};
use crate::audio::AudioPlaybackStats;
use crate::auth::PendingSessions;
use crate::controller::ControllerCommand;
use crate::error::{RemoteError, RemoteResult};
use crate::file::FileService;
#[cfg(test)]
use crate::input_buffer::InputBuffer;
use crate::screen::{
    Clipboard, FrameSink, InputEvent, InputSink, NullFrameSink, QualityPreset, ScreenSource,
};
use io::pump_outbound;
use rust_tunnel_common::protocol::{ControlMessage, RemoteMode, RemoteParams};
use rust_tunnel_common::remote_bridge::RemoteBridge;
pub(crate) use state::SessionReadings;
#[cfg(test)]
use state::{now_ms, ActiveHandle, SessionSlot};
pub use state::{
    ActiveSessionInfo, DecoderFactoryPair, DecoderFactoryProbe, RemoteManagerConfig, RemoteUiState,
    SessionRole, SessionState, SessionSummary, DEFAULT_FRAME_RATE,
};
use state::{
    FrameSinkFactory, Inner, PendingConnectRequest, PlatformHandles, Projection, ShareDir,
    ESTABLISH_TIMEOUT, MAX_PENDING_CONNECTS,
};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, RwLockReadGuard, Weak};
#[cfg(test)]
use std::time::Duration;
use tokio::sync::{mpsc, watch, Notify};
#[cfg(test)]
use tokio_util::sync::CancellationToken;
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
    /// 控制器侧画面上报目标（**兼容/兜底路径的全局 sink**）。
    ///
    /// 多开时由 [`Self::install_frame_sink_factory`] 按会话 ID 造专属 sink 并固定给该会话；
    /// 未安装 factory 时回退到这一份全局 sink，再回退 [`NullFrameSink`]。
    frame_sink: RwLock<Option<Arc<dyn FrameSink>>>,
    /// 按会话 ID 生成专属 [`FrameSink`] 的工厂（控制器会话槽位创建时调用一次并固定下来）。
    frame_sink_factory: RwLock<Option<Arc<FrameSinkFactory>>>,
    /// 惰性解码器探测的结果缓存：第一次构造控制器会话配置时探测一次，之后跨会话复用。
    lazy_decoder_factories: OnceLock<DecoderFactoryPair>,
    /// 被控端剪贴板实现。
    clipboard: RwLock<Option<Arc<dyn Clipboard>>>,
    /// 被控端共享目录（`share_dir` 为 `None` 时此处也是 `None`）。
    share: Option<ShareDir>,
    /// 自引用弱指针（供同步方法 `spawn` 使用）。
    self_weak: Weak<RemoteManager>,
    /// 被控端是否**允许对端请求原生分辨率**（4K）编码。
    ///
    /// 用原子而不是 `Inner` 锁：由 GUI 的 UI 线程在会话进行中随时调用，会话任务只在**开始**
    /// 时读一次；没必要为一次读抢内部锁。改动只影响下一次会话（编码宽度由控制端选「原生」档
    /// 请求、本开关允许时才放宽，见 `handle_set_quality`）。
    allow_native_resolution: AtomicBool,
    /// **控制端**是否**请求优先选择 H.265/HEVC**。
    ///
    /// 与 [`Self::allow_native_resolution`] 同构：GUI 的 UI 线程随时可改，会话任务只在**开始**
    /// 时读一次；改动只影响下一次会话（请求经 `CodecOffer` 上线，codec 在协商后固定）。
    controller_prefer_h265: AtomicBool,
    /// **控制端**是否**请求文字优先 4:4:4**。
    ///
    /// 与 [`Self::controller_prefer_h265`] 同构；请求经 `CodecOffer.want_444` 上线，是否放行
    /// 由被控端的 [`Self::allow_444`] 决定。
    controller_prefer_444: AtomicBool,
    /// 被控端是否**允许对端请求 4:4:4**（文字优先）。
    ///
    /// 与 [`Self::allow_native_resolution`] 同构：被控端只保留允许/上限，关闭时忽略控制端的
    /// `want_444` 请求；只在会话**开始**时读一次。
    allow_444: AtomicBool,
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
    /// 与 [`Self::allow_native_resolution`] 同构：会话任务只在**开始**时读一次（迁移运行时在数据面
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

/// 绑定到某一个会话的轻量句柄（`Arc<RemoteManager>` + 会话 ID）。
///
/// 多开时为每个会话发一份（见 [`RemoteManager::session_handle`]）：调用方（UI 侧栏 / 标签栏 /
/// 每会话窗口）只凭句柄即可对该会话发命令、切焦点、取该会话快照或中断它；也可以经
/// [`Self::request_connect`] 再开一个新会话（例如原会话断开后的重连）。
#[derive(Clone)]
pub struct SessionHandle {
    /// 所属管理器。
    mgr: Arc<RemoteManager>,
    /// 绑定的会话 ID。
    session_id: String,
}

impl std::fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHandle")
            .field("session_id", &self.session_id)
            .field("alive", &self.is_alive())
            .finish_non_exhaustive()
    }
}

impl SessionHandle {
    /// 会话 ID。
    #[must_use]
    pub fn id(&self) -> &str {
        &self.session_id
    }

    /// 该会话是否仍在管理器的活动会话表里。
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.mgr.lock_inner().session(&self.session_id).is_some()
    }

    /// 把该会话设为焦点（会话已结束时无操作）。
    pub fn focus(&self) {
        let _ = self.mgr.focus_session(&self.session_id);
    }

    /// 该会话的完整状态快照（全局字段 + 该会话读数与 `active` 信息）。
    ///
    /// 会话已结束时回退为当前全局快照——这**不代表**该会话还活着，配合 [`Self::is_alive`]
    /// 判断。
    #[must_use]
    pub fn snapshot(&self) -> RemoteUiState {
        self.mgr
            .snapshot_for(&self.session_id)
            .unwrap_or_else(|| self.mgr.snapshot())
    }

    /// 管理器引用（需要访问全局能力时用，例如偏好开关 / 会话列表）。
    #[must_use]
    pub fn manager(&self) -> &Arc<RemoteManager> {
        &self.mgr
    }

    /// 投递输入事件到该会话（见 [`RemoteManager::send_input_for`]）。
    pub fn send_input(&self, event: InputEvent) {
        self.mgr.send_input_for(&self.session_id, event);
    }

    /// 请求该会话对端切换到某台显示器。
    pub fn select_display(&self, display: u32) {
        self.mgr.select_display_for(&self.session_id, display);
    }

    /// 向该会话下发画质档位（全局偏好 `quality` 同步更新）。
    pub fn set_quality(&self, preset: QualityPreset) {
        self.mgr.set_quality_for(&self.session_id, preset);
    }

    /// 向该会话下发帧率上限（全局偏好 `frame_rate` 同步更新）。
    pub fn set_frame_rate(&self, fps: u8) {
        self.mgr.set_frame_rate_for(&self.session_id, fps);
    }

    /// 把本机剪贴板文本发给该会话对端。
    pub fn send_clipboard(&self, text: String) {
        self.mgr.send_clipboard_for(&self.session_id, text);
    }

    /// 请求该会话对端把它的剪贴板发过来。
    pub fn request_clipboard(&self) {
        self.mgr.request_clipboard_for(&self.session_id);
    }

    /// 立刻对该会话探测一次延迟。
    pub fn ping(&self) {
        self.mgr.ping_for(&self.session_id);
    }

    /// 列出该会话对端共享目录下的内容。
    pub fn list_remote_dir(&self, path: &str) {
        self.mgr.list_remote_dir_for(&self.session_id, path);
    }

    /// 下载该会话对端的某个文件到本机 `download_dir`。
    pub fn download_remote_file(&self, path: &str) {
        self.mgr.download_remote_file_for(&self.session_id, path);
    }

    /// 上传本机文件到该会话对端的共享目录。
    pub fn upload_local_file(&self, local: PathBuf, remote: &str) {
        self.mgr
            .upload_local_file_for(&self.session_id, local, remote);
    }

    /// 取消该会话里的一次在途传输。
    pub fn cancel_transfer(&self, id: u64) {
        self.mgr.cancel_transfer_for(&self.session_id, id);
    }

    /// 请求该会话的被控端锁定屏幕。
    pub fn lock_screen(&self) {
        self.mgr.lock_screen_for(&self.session_id);
    }

    /// 请求该会话对端启停音频采集（全局偏好原子位同步更新）。
    pub fn set_audio_enabled(&self, enabled: bool) {
        self.mgr.set_audio_enabled_for(&self.session_id, enabled);
    }

    /// 请求该会话立即尝试路径迁移（中继 → P2P 打洞）。
    pub fn trigger_migration(&self) {
        self.mgr.trigger_migration_for(&self.session_id);
    }

    /// 暂停/恢复该会话的视频解码（会话窗口关闭/隐藏时暂停，重开时恢复）。
    pub fn set_video_paused(&self, paused: bool) {
        self.mgr.set_video_paused_for(&self.session_id, paused);
    }

    /// 中断该会话（只影响它，不影响其它会话）。
    pub fn abort(&self) {
        self.mgr.abort_session(&self.session_id);
    }

    /// 再发起一个新会话（**全局**操作：不改动本句柄对应的会话，供多开用）。
    pub fn request_connect(&self, target_client: &str, mode: RemoteMode) {
        self.mgr.request_connect(target_client, mode);
    }

    /// 后台重连：新会话建好后不抢占当前焦点（不把用户正在看的会话标签切走）。
    pub fn request_reconnect(&self, target_client: &str, mode: RemoteMode) {
        self.mgr.request_connect_background(target_client, mode);
    }

    /// 取控制端播放读数（无播放能力时为 `None`）。
    #[must_use]
    pub fn audio_playback_stats(&self) -> Option<AudioPlaybackStats> {
        self.mgr.audio_playback_stats()
    }

    /// 设置控制端**本地播放音量**（百分比，0–200；全局设备无关）。
    pub fn set_audio_volume(&self, percent: u32) {
        self.mgr.set_audio_volume(percent);
    }

    /// 本端共享目录路径（未配置时 `None`）。
    #[must_use]
    pub fn share_dir(&self) -> Option<&std::path::Path> {
        self.mgr.share_dir()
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
            // 编解码职责拆分后的四个开关：前两个是控制端请求，后两个是被控端允许/上限。
            controller_prefer_h265: cfg.controller_prefer_h265,
            controller_prefer_444: cfg.controller_prefer_444,
            allow_444: cfg.allow_444,
            allow_native_resolution: cfg.allow_native_resolution,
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
        let allow_native_resolution = cfg.allow_native_resolution;
        let controller_prefer_h265 = cfg.controller_prefer_h265;
        let controller_prefer_444 = cfg.controller_prefer_444;
        let allow_444 = cfg.allow_444;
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
            frame_sink_factory: RwLock::new(None),
            lazy_decoder_factories: OnceLock::new(),
            clipboard: RwLock::new(None),
            share,
            self_weak: weak.clone(),
            rt: rt_field,
            auto_lock_on_disconnect: Arc::new(AtomicBool::new(false)),
            allow_native_resolution: AtomicBool::new(allow_native_resolution),
            controller_prefer_h265: AtomicBool::new(controller_prefer_h265),
            controller_prefer_444: AtomicBool::new(controller_prefer_444),
            allow_444: AtomicBool::new(allow_444),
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

    /// 控制器会话用的解码器工厂对：配置了惰性探测且尚未探测过时，**此刻**探测一次并缓存。
    ///
    /// 只在构造控制器会话配置（`start_controller`）时调用：GUI 启动路径因此不再为用不到的
    /// 解码器探测付驱动侧常驻内存，直到用户真的第一次去控制别人（或重连）。
    fn controller_decoder_factories(&self) -> DecoderFactoryPair {
        if let Some(probe) = self.cfg.lazy_decoder_factories.as_ref() {
            return self.lazy_decoder_factories.get_or_init(|| probe()).clone();
        }
        (
            self.cfg.h264_decoder_factory.clone(),
            self.cfg.h265_decoder_factory.clone(),
        )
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

    /// 当前状态快照（**焦点投影**）。
    ///
    /// 全局字段 + 焦点会话的 `active` / 会话级读数 + 全部会话摘要；无焦点会话时是
    /// 「全局字段 + 空读数 + `active: None`」。要取非焦点会话的读数用 [`Self::snapshot_for`]。
    #[must_use]
    pub fn snapshot(&self) -> RemoteUiState {
        self.ui_tx.borrow().clone()
    }

    /// 取「当前全局字段 + 指定会话的读数与 `active` 信息」的完整快照（不依赖 UI 投影）。
    ///
    /// - 会话不存在（已结束 / 从未存在）返回 `None`；
    /// - `sessions[].focused` 保留**真实**焦点标记（不会因为传入的是非焦点会话而改写）；
    /// - 全局字段（`connected` / `enabled` / `quality` / `frame_rate` / `peers` …）直接取当前值。
    #[must_use]
    pub fn snapshot_for(&self, session_id: &str) -> Option<RemoteUiState> {
        let inner = self.lock_inner();
        let slot = inner.session(session_id)?;
        let info = slot.info.clone();
        let readings = slot.readings.clone();
        let sessions = inner.summaries();
        drop(inner);
        let mut snap = self.ui_tx.borrow().clone();
        snap.sessions = sessions;
        snap.active = Some(info);
        readings.apply_to(&mut snap);
        Some(snap)
    }

    /// 当前焦点会话 ID（无会话时为 `None`）。
    #[must_use]
    pub fn focused_session(&self) -> Option<String> {
        let inner = self.lock_inner();
        inner
            .focus
            .clone()
            .filter(|sid| inner.session(sid).is_some())
    }

    /// 切换焦点会话；指定会话不存在时返回 `false`（焦点不变）。
    ///
    /// 切换后 `RemoteUiState.active` 与全部会话级读数投影到新焦点，`sessions[].focused` 同步，
    /// 并发一次 `ui_tx` 更新。已在焦点上时仍返回 `true`（幂等，不重复广播）。
    pub fn focus_session(&self, session_id: &str) -> bool {
        let mut inner = self.lock_inner();
        if inner.session(session_id).is_none() {
            return false;
        }
        if inner.focus.as_deref() == Some(session_id) {
            return true;
        }
        inner.focus = Some(session_id.to_owned());
        self.refresh_ui_locked(&inner);
        true
    }

    /// 为指定会话造一个会话句柄（`Arc<RemoteManager>` + `session_id`）。
    ///
    /// 句柄不会检查会话是否存在——可以先拿句柄再等会话建立；用 [`SessionHandle::is_alive`]
    /// 判断会话是否仍在活动表里。
    #[must_use]
    pub fn session_handle(self: &Arc<Self>, session_id: &str) -> SessionHandle {
        SessionHandle {
            mgr: Arc::clone(self),
            session_id: session_id.to_owned(),
        }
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
    ///
    /// 多开语义：**不再中止已有控制器会话**，可连续对多台发起。内部按 FIFO 记下
    /// `(target_client, mode)`，等 `RemoteConnectGrant` 到达时按 `target_client` 取最早一条
    /// 匹配项还原模式（无匹配回退 [`RemoteMode::Control`]）。
    pub fn request_connect(&self, target_client: &str, mode: RemoteMode) {
        self.request_connect_with(target_client, mode, false);
    }

    /// 后台重连请求（断线自动重试 / 重连条「立即重试」）：建出的新会话**不抢焦点**，
    /// 用户正看着的其它会话（单窗口里显示的标签）不被切走；仅在当前没有任何会话时成为焦点。
    pub fn request_connect_background(&self, target_client: &str, mode: RemoteMode) {
        self.request_connect_with(target_client, mode, true);
    }

    /// 发起一次连接请求；`background` 决定授权到达、建出新会话时是否抢占焦点。
    fn request_connect_with(&self, target_client: &str, mode: RemoteMode, background: bool) {
        if !self.ui_tx.borrow().capability {
            self.update_ui(|s| s.last_error = Some("服务端未启用远程控制".to_owned()));
            return;
        }
        {
            let mut inner = self.lock_inner();
            // 上限保护：服务端长期不授权（离线/被拒）时不能让队列无限增长；丢最旧的一条
            // （它对应的请求早就该被服务端拒绝或已过期）。
            if inner.pending_connects.len() >= MAX_PENDING_CONNECTS {
                inner.pending_connects.pop_front();
            }
            inner.pending_connects.push_back(PendingConnectRequest {
                target_client: target_client.to_owned(),
                mode,
                background,
            });
        }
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
            // 控制通道本身也会因身份切换而重建：收掉**全部**会话（含本机被控会话与所有出站
            // 控制器会话）并清 pending 状态，避免残留拿着旧身份的数据面会话。单会话时与旧
            // `abort_active` 行为等价；多开后身份切换意味着整个控制通道换了一条，旧身份下的
            // 每一条会话都不再成立。
            self.abort_all();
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
            // 与进入仅控制端对称：身份切回同样伴随控制通道重建，收掉全部会话并清 pending。
            self.abort_all();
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

    /// 安装控制器侧画面上报目标（UI 实现；**兼容单会话的全局兜底 sink**）。
    ///
    /// 多开时请改用 [`Self::install_frame_sink_factory`]：全局 sink 会被所有未安装 factory 的
    /// 控制器会话共用，多路画面会混在一起。
    pub fn install_frame_sink(&self, sink: Arc<dyn FrameSink>) {
        if let Ok(mut guard) = self.frame_sink.write() {
            *guard = Some(sink);
        }
    }

    /// 安装按会话 ID 生成专属画面上报目标的工厂（多开用）。
    ///
    /// # 时序
    ///
    /// 控制器会话在**创建槽位时**（`start_controller`，即收到 `RemoteConnectGrant` 时）调用
    /// `factory(session_id)` 一次，生成该会话专属 `FrameSink` 并固定进槽位、交给它的
    /// `run_controller_inner`；其后再次 install 不影响已建立的会话。未安装 factory 时回退
    /// [`Self::install_frame_sink`] 的全局 sink，再回退 [`NullFrameSink`]。
    ///
    /// 被控端不使用 frame sink（被控端只发送画面），保持既有行为。
    // 回调签名由公开契约固定（两端按此适配）；这里不为了 lint 改签名，也不额外暴露一个
    // `FrameSinkFactory` 公开别名。
    #[expect(
        clippy::type_complexity,
        reason = "多开工厂的公开契约签名；拆公开别名只会让适配方多认一个名字"
    )]
    pub fn install_frame_sink_factory(
        &self,
        factory: Arc<dyn Fn(&str) -> Arc<dyn FrameSink> + Send + Sync>,
    ) {
        if let Ok(mut guard) = self.frame_sink_factory.write() {
            *guard = Some(factory);
        }
    }

    /// 安装被控端剪贴板实现（`arboard` 等）。
    pub fn install_clipboard(&self, clipboard: Arc<dyn Clipboard>) {
        if let Ok(mut guard) = self.clipboard.write() {
            *guard = Some(clipboard);
        }
    }

    /// 设置被控端是否**允许对端请求原生分辨率（4K）**编码（默认关闭）。
    ///
    /// 只对**下一次**会话生效：被控端只保留「允许/上限」——控制端经 `SetQuality` 显式选
    /// 「原生」档**且**本开关打开时才放宽编码宽度上限到 3840（仅硬件 H.264/H.265；VP9 路径
    /// 仍按 1920）。运行中的会话用开始时的快照，不重建编码器（重建会强制 IDR）。
    pub fn set_allow_native_resolution(&self, on: bool) {
        self.allow_native_resolution.store(on, Ordering::Relaxed);
        self.update_ui(|s| s.allow_native_resolution = on);
    }

    /// 当前「允许对端请求原生分辨率」上限（UI 镜像；服务安装时把它写进 `host.toml`）。
    #[must_use]
    pub fn allow_native_resolution(&self) -> bool {
        self.allow_native_resolution.load(Ordering::Relaxed)
    }

    /// 设置**控制端**是否**请求优先选择 H.265/HEVC**（默认开启）。
    ///
    /// 只对**下一次**会话生效：请求经 `CodecOffer.h265` / `h265_444` 上线，codec 在会话开始、
    /// 协商完成后固定。任一侧不具备 H.265 能力或环境变量禁用时该开关不改变结果（自动回退
    /// H.264，再回退 VP9）。
    pub fn set_controller_prefer_h265(&self, on: bool) {
        self.controller_prefer_h265.store(on, Ordering::Relaxed);
        self.update_ui(|s| s.controller_prefer_h265 = on);
    }

    /// 当前「控制端请求优先 H.265」偏好（UI 镜像）。
    #[must_use]
    pub fn controller_prefer_h265(&self) -> bool {
        self.controller_prefer_h265.load(Ordering::Relaxed)
    }

    /// 设置**控制端**是否**请求文字优先 4:4:4**（默认关闭）。
    ///
    /// 只对**下一次**会话生效：请求经 `CodecOffer.want_444` 上线，被控端仅在其
    /// [`Self::allow_444`] 打开时才采纳——优先 HEVC 4:4:4 硬件编码（需双方 H.265 能力与 4:4:4
    /// 声明），否则回退 VP9 profile 1 软件 4:4:4；被控端不允许或能力不足时按普通规则回落
    /// H.265/H.264/VP9，不会把会话逼死。
    pub fn set_controller_prefer_444(&self, on: bool) {
        self.controller_prefer_444.store(on, Ordering::Relaxed);
        self.update_ui(|s| s.controller_prefer_444 = on);
    }

    /// 当前「控制端请求文字优先 4:4:4」偏好（UI 镜像）。
    #[must_use]
    pub fn controller_prefer_444(&self) -> bool {
        self.controller_prefer_444.load(Ordering::Relaxed)
    }

    /// 设置被控端是否**允许对端请求 4:4:4（文字优先）**（默认关闭）。
    ///
    /// 只对**下一次**会话生效：关闭时完全忽略控制端的 `CodecOffer.want_444`，照常按普通优先级
    /// 协商 H.265/H.264/VP9；打开后才允许对端请求 4:4:4 编码路径（HEVC 4:4:4 或 VP9 4:4:4）。
    pub fn set_allow_444(&self, on: bool) {
        self.allow_444.store(on, Ordering::Relaxed);
        self.update_ui(|s| s.allow_444 = on);
    }

    /// 当前「允许对端请求 4:4:4」上限（UI 镜像；服务安装时把它写进 `host.toml`）。
    #[must_use]
    pub fn allow_444(&self) -> bool {
        self.allow_444.load(Ordering::Relaxed)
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

    /// 测试专用：直接摆出一个会话槽位（可指定是否已建立）并设为焦点，返回其取消令牌。
    ///
    /// 真实路径里槽位由 `start_controller` / `accept_incoming` 建、`mark_active` 置位；这里
    /// 跳过握手/数据面，只为状态机单测就位一个「活动会话」。
    #[cfg(test)]
    pub(crate) fn seed_session(
        &self,
        session_id: &str,
        role: SessionRole,
        established: bool,
    ) -> CancellationToken {
        let cancel = CancellationToken::new();
        let state = if established {
            SessionState::Active
        } else {
            SessionState::Connecting
        };
        let mut inner = self.lock_inner();
        inner.sessions.push(SessionSlot {
            handle: ActiveHandle {
                role,
                cancel: cancel.clone(),
                established,
            },
            info: ActiveSessionInfo {
                session_id: session_id.to_owned(),
                role,
                peer_name: "peer".to_owned(),
                peer_platform: "windows".to_owned(),
                mode: RemoteMode::Control,
                state,
                started_at_ms: now_ms(),
            },
            cmd_tx: None,
            input: Some(Arc::new(InputBuffer::new())),
            frame_sink: None,
            peer_client: if role == SessionRole::Controller {
                "peer-client".to_owned()
            } else {
                String::new()
            },
            readings: SessionReadings::default(),
        });
        inner.focus = Some(session_id.to_owned());
        self.refresh_ui_locked(&inner);
        cancel
    }

    // ── 内部辅助 ───────────────────────────────────────────────────────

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

    /// 把会话槽位的焦点投影 + 会话摘要写进 `ui_tx`。
    ///
    /// **调用方必须持有 `Inner` 锁**：保证「改状态」与「投影」原子，不会出现后写的旧投影覆盖
    /// 新状态的乱序。`update_ui` 只碰 `watch` 内部锁、不会回头再拿 `Inner` 锁（锁序恒为
    /// inner → ui），故持锁调用安全。
    fn refresh_ui_locked(&self, inner: &Inner) {
        let projection = Projection::from_inner(inner);
        self.update_ui(move |s| projection.apply(s));
    }

    /// 修改指定会话的读数，并按「是否焦点」决定投影方式。
    ///
    /// - 焦点会话：整份投影进 `ui_tx`（`active` + 全部读数 + 摘要）；
    /// - 非焦点会话：只刷新 `sessions` 摘要里的 `latency_ms` / `transport` 等字段，完整读数
    ///   留在槽位里，等 `snapshot_for` 现取或切焦点时再投影；
    /// - 会话已结束（槽位不存在）：静默丢弃——这正是「旧会话的迟到事件不会污染新会话」的
    ///   结构性保证（事件泵绑定 `session_id`，槽位按 `session_id` 查）。
    fn apply_readings(&self, session_id: &str, update: impl FnOnce(&mut SessionReadings)) {
        let mut inner = self.lock_inner();
        let Some(slot) = inner.session_mut(session_id) else {
            return;
        };
        update(&mut slot.readings);
        if inner.focus.as_deref() == Some(session_id) {
            self.refresh_ui_locked(&inner);
        } else {
            let sessions = inner.summaries();
            self.update_ui(move |s| s.sessions = sessions);
        }
    }

    /// 投递一条会话命令到**焦点**会话（无焦点会话或队列满时静默丢弃）。
    fn send_command(&self, cmd: ControllerCommand) {
        if let Some(sid) = self.focused_session() {
            self.send_command_for(&sid, cmd);
        } else {
            debug!("当前无控制器会话，丢弃命令");
        }
    }

    /// 投递一条会话命令到**指定**会话（无此会话/非控制端/队列满时静默丢弃）。
    fn send_command_for(&self, session_id: &str, cmd: ControllerCommand) {
        let inner = self.lock_inner();
        let Some(slot) = inner.session(session_id) else {
            debug!("会话不存在，丢弃命令");
            return;
        };
        let Some(tx) = slot.cmd_tx.as_ref() else {
            debug!("该会话不是控制端会话（无命令通道），丢弃命令");
            return;
        };
        if tx.try_send(cmd).is_err() {
            debug!("会话命令队列满或会话已结束，丢弃命令");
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

    /// 取全局画面上报目标（未安装时用空实现）。
    fn frame_sink_arc(&self) -> Arc<dyn FrameSink> {
        self.frame_sink
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| Arc::new(NullFrameSink))
    }

    /// 取某个控制器会话专属的画面上报目标：
    /// `factory(session_id)` → 全局 [`Self::install_frame_sink`] → [`NullFrameSink`]。
    ///
    /// 先克隆 factory 再调用（不持读锁调用外部实现），避免 factory 回调里再访问管理器
    /// （例如读 `share_dir`）时造成读写锁重入/死锁。
    fn frame_sink_for_session(&self, session_id: &str) -> Arc<dyn FrameSink> {
        let factory = self
            .frame_sink_factory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(factory) = factory {
            return factory(session_id);
        }
        self.frame_sink_arc()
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
