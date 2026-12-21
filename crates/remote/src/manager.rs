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
//!   （`RemoteSessionResponse{accepted:true}`）→ 预计算握手 → [`TransportEstablisher::establish`]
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
//! 两者都接受 [`CancellationToken`]，由 [`RemoteManager::abort_active`] 一键中断。

use crate::approval::{ApprovalPolicy, PendingApproval, APPROVAL_TIMEOUT, APPROVAL_WAIT_TIMEOUT};
use crate::audio::{AudioPlaybackStats, AudioSink, AudioSource};
use crate::auth::{PendingSession, PendingSessions};
use crate::codec::{VideoDecoderFactory, VideoEncoderFactory};
use crate::controlled::{
    run_controlled_inner, ControlledConfig, CAPTURE_WATCHDOG, UNCHANGED_RESEND_INTERVAL,
};
use crate::controller::{run_controller_inner, ControllerCommand, ControllerConfig};
use crate::error::{RemoteError, RemoteResult};
use crate::file::FileService;
use crate::input_buffer::InputBuffer;
use crate::migrate::{MigrateRuntime, MigrateTiming};
use crate::screen::{
    Clipboard, EncodeOptions, FileEntry, FrameSink, InputEvent, InputSink, NullFrameSink,
    QualityPreset, ScreenSource,
};
use crate::session::{plan_controller_handshake, CodecId, HostStats, SessionEnd};
use crate::stats::{SessionStats, SessionStatsReporter, TransportStats};
use crate::transfer::{TransferCommand, TransferEvent, TransferHub, TransferProgress};
use crate::transport::{
    EstablishRequest, EstablishedStream, Role, TransportEstablisher, TransportPath,
};
use rust_tunnel_common::protocol::{ControlMessage, RemoteMode, RemoteParams, RemotePeerInfo};
use rust_tunnel_common::remote_bridge::RemoteBridge;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, Weak};
use std::time::Duration;
use tokio::sync::{mpsc, watch, Notify};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// 会话命令队列容量。
const COMMAND_CAPACITY: usize = 256;

/// 待匹配连接请求（`request_connect`）队列的上限。
///
/// 只为防止服务端长期不回应（目标离线且未回拒绝）时队列无限增长；正常多开远达不到。
const MAX_PENDING_CONNECTS: usize = 64;

/// 建立数据面的整体超时兜底。
///
/// 覆盖最慢的合法路径：被控端要等中继推送 `RELAY_WAIT`（25s，见 [`crate::signaling`]），
/// 控制器要先试 `DIRECT_SIGNAL_TIMEOUT`（2s）再走中继，relay_server 的配对窗口是 30s。取 45s 留足余量。
///
/// # 为什么必须有兜底
///
/// DNS 慢 / 连接挂住 / 信令卡住时 `establish` 可能长时间不返回；没有兜底，UI 会永久停在
/// 「连接中」，会话任务与 `pending_grant`/`active` 一起泄漏。**取消才是主要退出路径**（用户点
/// 「中断」必须立刻生效），本超时只是最后一道保险。
const ESTABLISH_TIMEOUT: Duration = Duration::from_secs(45);

/// 本端在会话中的角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRole {
    /// 控制方。
    Controller,
    /// 被控方。
    Controlled,
}

/// 会话生命周期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// 已受理，正在协商。
    Negotiating,
    /// 正在建立数据面传输。
    Connecting,
    /// 数据面已就绪，画面/输入在流动。
    Active,
    /// 已结束。
    Ended,
}

/// 当前会话的只读快照（UI 展示用，`Clone` 廉价）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSessionInfo {
    /// 会话 ID。
    pub session_id: String,
    /// 本端角色。
    pub role: SessionRole,
    /// 对端展示名（控制器为被控端名，被控端为发起方名）。
    pub peer_name: String,
    /// 对端平台标识（控制器侧来自 `RemoteConnectGrant.target_platform`）。
    ///
    /// 被控端侧拿不到（`RemoteSessionIncoming` 只带 `from_name`），故为空串——UI 见空串显示「—」，
    /// 不要把它当成「未知平台」之外的语义。会话内被控端上报 `HostStats.platform` 后，
    /// [`RemoteUiState::host`] 会给出真实值。
    pub peer_platform: String,
    /// 会话模式。
    pub mode: RemoteMode,
    /// 生命周期状态。
    pub state: SessionState,
    /// 建立时间（毫秒，自 epoch）。
    pub started_at_ms: u64,
}

/// 一个活动会话的摘要（会话切换条 / 标签栏用）。
///
/// 只含展示所需的轻量字段；完整读数（编码/解码遥测、文件浏览等）用
/// [`RemoteManager::snapshot_for`] 按会话现取。列表由 [`RemoteUiState::sessions`] 按
/// `started_at_ms` 升序给出，`focused` 标记当前焦点会话。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    /// 会话 ID。
    pub session_id: String,
    /// 本端角色。
    pub role: SessionRole,
    /// 对端展示名。
    pub peer_name: String,
    /// 控制端会话：目标客户端名（`RemoteConnectGrant.target_client`）；被控端会话：空串。
    pub peer_client: String,
    /// 对端平台标识（被控端会话为空串，见 [`ActiveSessionInfo::peer_platform`]）。
    pub peer_platform: String,
    /// 会话模式。
    pub mode: RemoteMode,
    /// 生命周期状态。
    pub state: SessionState,
    /// 建立时间（毫秒，自 epoch）。
    pub started_at_ms: u64,
    /// 最近实测延迟（毫秒，EMA 平滑）；无样本时为 `None`。
    pub latency_ms: Option<u32>,
    /// 数据面路径（P2P 直连 / 中继）；未建立时为 `None`。
    pub transport: Option<TransportPath>,
    /// 是否为当前焦点会话。
    pub focused: bool,
}

/// 单个会话的**会话级读数**集合。
///
/// 多开后每个会话槽位各持有一份：统计/传输事件按 `session_id` 落入对应槽位，UI 只投影
/// **焦点会话**的那一份（见 [`SessionReadings::apply_to`]）。`snapshot_for` 则不依赖投影，
/// 直接从目标槽位现取。
///
/// 字段集合 = [`RemoteUiState::clear_session_readings`] 覆盖的会话级字段 + 显示器选择 /
/// 剪贴板 / 文件浏览 / 传输进度这些同样随会话走、不能跨会话混用的读数。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SessionReadings {
    /// 最近实测延迟（毫秒，EMA 平滑）。
    pub(crate) latency_ms: Option<u32>,
    /// 数据面路径（P2P 直连 / 中继 / 打洞）。
    pub(crate) transport: Option<TransportPath>,
    /// 被控端编码耗时（毫秒）。
    pub(crate) encode_ms: Option<u32>,
    /// 被控端采集耗时（微秒）。
    pub(crate) encode_capture_us: Option<u32>,
    /// 被控端每秒跳过帧数。
    pub(crate) encode_skipped: Option<u32>,
    /// 被控端实测编码帧率。
    pub(crate) encode_fps: Option<u32>,
    /// 被控端当前生效码率（kbps）。
    pub(crate) encode_kbps: Option<u32>,
    /// 被控端窗口内关键帧数。
    pub(crate) encode_keyframes: Option<u32>,
    /// 被控端关键帧出码码率（kbps）。
    pub(crate) encode_idr_kbps: Option<u32>,
    /// 被控端关键帧累计出码字节数。
    pub(crate) encode_idr_bytes: Option<u64>,
    /// 被控端普通帧出码码率（kbps）。
    pub(crate) encode_p_kbps: Option<u32>,
    /// 被控端平均变化面积（千分比）。
    pub(crate) encode_changed_permille: Option<u32>,
    /// 控制器累计关键帧请求数（按原因分桶）。
    pub(crate) keyframe_requests: [u32; 7],
    /// 控制器最近一帧解码耗时（毫秒）。
    pub(crate) decode_ms: Option<u32>,
    /// 控制器接收码率（kbps）。
    pub(crate) recv_kbps: Option<u32>,
    /// 控制器每秒解码并上屏的整帧数。
    pub(crate) decode_frames: Option<u32>,
    /// 控制器每秒收到的视频包数。
    pub(crate) decode_packets: Option<u32>,
    /// 控制器每秒丢弃的视频包数。
    pub(crate) decode_dropped: Option<u32>,
    /// 控制器每秒应用的补丁批数。
    pub(crate) decode_patches: Option<u32>,
    /// 会话协商出的 codec。
    pub(crate) codec: Option<CodecId>,
    /// 当前编码尺寸。
    pub(crate) encode_dims: Option<(u32, u32)>,
    /// 本端解码后端名。
    pub(crate) decode_backend: Option<String>,
    /// 本端解码适配器名。
    pub(crate) decode_adapter: Option<String>,
    /// 本端是否硬件解码。
    pub(crate) decode_hardware: Option<bool>,
    /// 被控端上报的整机遥测。
    pub(crate) host: Option<HostStats>,
    /// 可靠层每秒增量。
    pub(crate) transport_stats: Option<TransportStats>,
    /// 端到端延迟（毫秒）。
    pub(crate) e2e_ms: Option<u32>,
    /// 帧到达抖动（毫秒）。
    pub(crate) jitter_ms: Option<u32>,
    /// 解码队列积压（帧）。
    pub(crate) decode_backlog: Option<u32>,
    /// 对端音频采集能力。
    pub(crate) audio_available: bool,
    /// 对端是否正在转发声音。
    pub(crate) audio_enabled: bool,
    /// 对端给出的音频不可用原因。
    pub(crate) audio_reason: Option<String>,
    /// 本端播放累计收到的编码包数。
    pub(crate) audio_received: u64,
    /// 本端播放队列满丢弃的包数。
    pub(crate) audio_dropped: u64,
    /// 本端播放抖动缓冲欠载次数。
    pub(crate) audio_underruns: u64,
    /// 本端播放当前目标缓冲（毫秒）。
    pub(crate) audio_buffer_ms: u32,
    /// 对端时钟偏差估计（微秒）。
    pub(crate) clock_offset_us: Option<i64>,
    /// 控制器当前观看的显示器编号。
    pub(crate) selected_display: u32,
    /// 最近一次收到的对端剪贴板文本。
    pub(crate) clipboard_in: Option<String>,
    /// 文件浏览器当前虚拟路径。
    pub(crate) remote_dir: String,
    /// 文件浏览器当前目录项。
    pub(crate) remote_entries: Vec<FileEntry>,
    /// 在途/刚结束的传输。
    pub(crate) transfers: Vec<TransferProgress>,
    /// 最近一次传输结果提示。
    pub(crate) transfer_note: Option<String>,
}

impl SessionReadings {
    /// 把本份读数写进 UI 状态（**覆盖全部**会话级字段）。
    ///
    /// 这是「会话级读数 → UI」的唯一映射入口：新增会话级读数时把它加到这里与
    /// [`SessionReadings`] 字段即可，投影、清空（[`RemoteUiState::clear_session_readings`]）
    /// 都会自动带上，不会像早期那样在几个调用点各抄一遍而漏改。
    pub(crate) fn apply_to(&self, s: &mut RemoteUiState) {
        s.latency_ms = self.latency_ms;
        s.transport = self.transport;
        s.encode_ms = self.encode_ms;
        s.encode_capture_us = self.encode_capture_us;
        s.encode_skipped = self.encode_skipped;
        s.encode_fps = self.encode_fps;
        s.encode_kbps = self.encode_kbps;
        s.encode_keyframes = self.encode_keyframes;
        s.encode_idr_kbps = self.encode_idr_kbps;
        s.encode_idr_bytes = self.encode_idr_bytes;
        s.encode_p_kbps = self.encode_p_kbps;
        s.encode_changed_permille = self.encode_changed_permille;
        s.keyframe_requests = self.keyframe_requests;
        s.decode_ms = self.decode_ms;
        s.recv_kbps = self.recv_kbps;
        s.decode_frames = self.decode_frames;
        s.decode_packets = self.decode_packets;
        s.decode_dropped = self.decode_dropped;
        s.decode_patches = self.decode_patches;
        s.codec = self.codec;
        s.encode_dims = self.encode_dims;
        s.decode_backend.clone_from(&self.decode_backend);
        s.decode_adapter.clone_from(&self.decode_adapter);
        s.decode_hardware = self.decode_hardware;
        s.host.clone_from(&self.host);
        s.transport_stats = self.transport_stats;
        s.e2e_ms = self.e2e_ms;
        s.jitter_ms = self.jitter_ms;
        s.decode_backlog = self.decode_backlog;
        s.audio_available = self.audio_available;
        s.audio_enabled = self.audio_enabled;
        s.audio_reason.clone_from(&self.audio_reason);
        s.audio_received = self.audio_received;
        s.audio_dropped = self.audio_dropped;
        s.audio_underruns = self.audio_underruns;
        s.audio_buffer_ms = self.audio_buffer_ms;
        s.clock_offset_us = self.clock_offset_us;
        s.selected_display = self.selected_display;
        s.clipboard_in.clone_from(&self.clipboard_in);
        s.remote_dir.clone_from(&self.remote_dir);
        s.remote_entries.clone_from(&self.remote_entries);
        s.transfers.clone_from(&self.transfers);
        s.transfer_note.clone_from(&self.transfer_note);
    }
}

/// 控制端帧率上限的默认值（30 fps）。
pub const DEFAULT_FRAME_RATE: u8 = 30;

/// UI 可见的远程控制状态。`Clone` + 适合 `watch`（只含小对象）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
// 四个以上的独立开关会被 clippy 判为「该拆状态机」；但这里每个 bool 都是互不相关的用户
// 偏好/能力位，拆成枚举只会让 UI 读取更绕。
#[expect(
    clippy::struct_excessive_bools,
    reason = "UI 状态是一组互不相关的独立开关，拆成状态机反而更难读"
)]
pub struct RemoteUiState {
    /// 控制通道是否已连接（`attach` / `on_disconnected` 维护）。
    pub connected: bool,
    /// 本端是否允许被远程控制。
    pub enabled: bool,
    /// 服务端是否支持远程控制（`RemoteCapability.params` 是否为 `Some`）。
    pub capability: bool,
    /// 本端平台标识。
    pub self_platform: String,
    /// 可被远程控制的在线客户端列表。
    pub peers: Vec<RemotePeerInfo>,
    /// **焦点会话**的只读快照（无会话时为 `None`）。
    ///
    /// 多开语义：它等于 [`RemoteManager::focused_session`] 指向的那一条；
    /// 其余会话的摘要见 [`Self::sessions`]，指定会话的完整快照用
    /// [`RemoteManager::snapshot_for`]。
    pub active: Option<ActiveSessionInfo>,
    /// 所有活动会话（含唯一可能的被控会话），按 `started_at_ms` 升序；供多开切换条使用。
    pub sessions: Vec<SessionSummary>,
    /// 最近一次错误（UI 提示用）。
    pub last_error: Option<String>,
    /// 控制器当前选中的画质档位（下发后由被控端生效）。
    pub quality: QualityPreset,
    /// 控制器当前选中的帧率**上限**（30 / 60；下发后由被控端生效，QoS 仍可在其下降级）。
    pub frame_rate: u8,
    /// 控制器当前观看的显示器编号。
    pub selected_display: u32,
    /// 最近一次收到的对端剪贴板文本（UI 提供「粘贴到本机」按钮）。
    pub clipboard_in: Option<String>,
    /// 文件浏览器当前虚拟路径。
    pub remote_dir: String,
    /// 文件浏览器当前目录项。
    pub remote_entries: Vec<FileEntry>,
    /// 在途/刚结束的传输（UI 进度条）。
    pub transfers: Vec<TransferProgress>,
    /// 最近一次传输结果提示（成功落盘路径或失败原因）。
    pub transfer_note: Option<String>,
    /// 被控端接入确认策略。
    pub approval_policy: ApprovalPolicy,
    /// 被控端会话结束后**自动锁定本机屏幕**（用户偏好；UI 显示与设置用）。
    ///
    /// 会话进行中改它也立即生效（[`RemoteManager::set_auto_lock_on_disconnect`] 写的是原子位，
    /// 被控端会话收尾守卫实时读取）。
    pub auto_lock_on_disconnect: bool,
    /// 待本机确认的接入请求（UI 弹窗数据；无则为 `None`）。
    pub pending_approval: Option<PendingApproval>,
    /// 已信任的对端客户端名：命中后不再弹窗、直接接受。
    ///
    /// **以客户端名为键**：`RemoteSessionIncoming` 只带 `from_name`、不带对方 ID，
    /// 没有别的标识可用——服务端管理员把客户端改名后该条目即失效（新名字不在表里，
    /// 会重新弹窗）。引擎自身只存内存；GUI 负责把它持久化到 `gui.toml` 并在启动时
    /// 经 [`RemoteManager::trust_peer`] 种回，用户可在 UI 逐条撤销。
    pub trusted_peers: Vec<String>,
    /// 最近实测延迟（毫秒，EMA 平滑）；无样本或会话已结束时为 `None`。
    pub latency_ms: Option<u32>,
    /// 被控端最近上报的**编码侧**读数（见 [`SessionStats::Encode`]）：平均单帧编码耗时（毫秒）。
    /// 仅被控端填；控制器侧恒为 `None`。
    pub encode_ms: Option<u32>,
    /// 被控端最近上报的平均单帧**采集**耗时（微秒）。仅被控端填。
    ///
    /// 微秒而非毫秒：GPU 采集常在 1 ms 以内，毫秒取整会恒为 0。
    pub encode_capture_us: Option<u32>,
    /// 被控端最近上报的、每秒因「无变化」跳过的帧数。仅被控端填。
    pub encode_skipped: Option<u32>,
    /// 被控端最近上报的**实测编码帧率**（帧/秒）。仅被控端填。
    pub encode_fps: Option<u32>,
    /// 被控端最近上报的**当前生效码率**（kbps，闭环在上限之下浮动后的值）。仅被控端填。
    pub encode_kbps: Option<u32>,
    /// 被控端最近上报的**窗口内关键帧数**（每秒）。仅被控端填。
    pub encode_keyframes: Option<u32>,
    /// 被控端最近上报的**关键帧出码码率**（kbps）。仅被控端填。
    pub encode_idr_kbps: Option<u32>,
    /// 被控端最近上报的**关键帧累计出码字节数**（与 `encode_keyframes` 同一窗口）。
    ///
    /// 与 `encode_keyframes` 一起可算「单个关键帧平均多大」——同样的 `encode_idr_kbps`
    /// 可能来自很多小 IDR，也可能来自少量巨大 IDR。仅被控端填。
    pub encode_idr_bytes: Option<u64>,
    /// 被控端最近上报的**普通帧出码码率**（kbps）。仅被控端填。
    pub encode_p_kbps: Option<u32>,
    /// 控制器本次会话累计发出的关键帧请求数，**按原因分桶**（下标见
    /// [`crate::stats::KeyframeReason::index`]）。
    ///
    /// 累计值而非速率：UI 自己跨轮询求差（与帧率计数器同款手法），避免管理面再引入一个
    /// 每秒定时器。会话结束时清零。
    pub keyframe_requests: [u32; 7],
    /// 被控端最近上报的**平均变化面积**（千分比，0..=1000）。仅被控端填。
    pub encode_changed_permille: Option<u32>,
    /// 控制器最近上报的**解码侧**读数：最近一帧解码耗时（毫秒）。仅控制器填。
    pub decode_ms: Option<u32>,
    /// 控制器最近上报的**接收码率**（kbps）。仅控制器填。
    pub recv_kbps: Option<u32>,
    /// 控制器最近一秒**解码完成并交给 `FrameSink`** 的整帧数（帧/秒）。仅控制器填。
    ///
    /// 与 [`Self::decode_packets`]（收到的视频包数，含丢弃）区分；加上
    /// [`Self::decode_patches`] 即「实测上屏更新帧率」，用于 Android HUD 的实测帧率。
    pub decode_frames: Option<u32>,
    /// 控制器最近一秒收到的视频包数。仅控制器填。
    pub decode_packets: Option<u32>,
    /// 控制器最近一秒因解码队列满/等待 IDR 而丢弃的视频包数。仅控制器填。
    pub decode_dropped: Option<u32>,
    /// 控制器最近一秒**已应用**到合成帧的补丁批数（协议 v5 脏矩形增量）。仅控制器填。
    ///
    /// 补丁模式（Windows H.264）下全帧几乎不再出现，这一项代替「收包」说明画面在更新。
    pub decode_patches: Option<u32>,
    /// 本次会话的数据面路径（P2P 直连 / 中继）；会话未建立/已结束时为 `None`。
    pub transport: Option<TransportPath>,
    /// 会话协商出的 codec（A1）。无会话或尚未协商时为 `None`。
    pub codec: Option<CodecId>,
    /// 当前**编码尺寸**（A2；`(宽, 高)`，可能小于显示尺寸）。
    pub encode_dims: Option<(u32, u32)>,
    /// 本端**解码后端**（A3，例如 `"MF DXVA"` / `"libvpx"`）。仅控制器填。
    pub decode_backend: Option<String>,
    /// 本端解码适配器名（硬件解码时的显卡名）。仅控制器填。
    pub decode_adapter: Option<String>,
    /// 本端是否**硬件解码**。仅控制器填。
    pub decode_hardware: Option<bool>,
    /// 被控端最近上报的**整机遥测**（B1–B14 / C2 / C3 / C5）。控制器侧填；被控端自己上报时
    /// 也会收到同一份（同一份数据喂本机 UI）。
    pub host: Option<HostStats>,
    /// 可靠层每秒增量（A7；仅 UDP 打洞路径，直连/中继恒为 `None`）。
    pub transport_stats: Option<TransportStats>,
    /// 端到端延迟（采集完成 → 本端解码完成，毫秒；D2）。仅控制器填。
    pub e2e_ms: Option<u32>,
    /// 帧到达抖动（毫秒；A5）。仅控制器填。
    pub jitter_ms: Option<u32>,
    /// 解码队列当前积压（帧；A10）。仅控制器填。
    pub decode_backlog: Option<u32>,
    /// 对端是否具备音频采集能力（收到 `AudioStatus` 时更新）。
    pub audio_available: bool,
    /// 对端是否正在转发声音。
    pub audio_enabled: bool,
    /// 对端给出的不可用/停止原因（UI 直接展示）。
    pub audio_reason: Option<String>,
    /// 本端播放：累计收到的编码包数。
    pub audio_received: u64,
    /// 本端播放：播放队列满而丢弃的包数。
    pub audio_dropped: u64,
    /// 本端播放：抖动缓冲欠载次数。
    pub audio_underruns: u64,
    /// 本端播放：当前目标缓冲（毫秒）。
    pub audio_buffer_ms: u32,
    /// 估计出的对端时钟偏差（微秒，正值 = 对端更快；D2 的换算基准）。未知时为 `None`。
    pub clock_offset_us: Option<i64>,
    /// 最近一次**由会话循环观测到**的会话结束信息（session_id + 结束原因），供 UI 提示与断线
    /// 自动重连判据。
    ///
    /// # 只在遇到「对端 `Bye`」或「数据面断了」时写入
    ///
    /// 本端**自己**收尾的路径（用户点中断/关窗走 [`RemoteManager::abort_active`]、服务端下发
    /// `RemoteSessionEnd`、开关关闭等，即一切先经 `conclude_session` 的路径）**不会**写这里：那些
    /// 路径先把 `active` 清空，随后会话循环返回的结果会因 `finish_session` 的「仍是当前会话」守卫
    /// 而丢弃——这是**有意**的，不是漏写。
    ///
    /// 对重连判据而言这恰好是正确的极性：`deliberate == false` 只可能来自「对端 `Bye` 之外的
    /// 失败」（EOF / 编解码错误），而本端主动结束本就不该触发自动重连（用户刚亲手挂断，再去重连
    /// 只会打扰他）。反过来说，**不要**指望这里能给出「用户中断」这一条记录；那一路的信息由
    /// `abort_active` 直接以 `ControlMessage::RemoteSessionEnd` 发给服务端，UI 只需知道「没有会话了」。
    ///
    /// # 读它的方式
    ///
    /// 这是个**事件**而非状态：消费方必须按 `session_id` 去重（同一场只处理一次），否则每帧都会
    /// 重新判定，进而把重连计数清零、退避永不生效。且它不随新会话开始而清空，可能一直停在某场旧
    /// 会话的记录上（新会话开始时会被置回 `None`，见两处 `s.session_end = None`）。
    pub session_end: Option<(String, SessionEnd)>,
}

impl RemoteUiState {
    /// 清空**会话级读数**：延迟、数据面路径、QoS 编解码读数（阶段 3）。
    ///
    /// 这些读数只在**一次**会话内有效——它们描述的是「那一条流」的实测值。会话结束、控制通道
    /// 断开、新会话开始时都必须清掉，否则 UI 会把上一次会话的数字当成当前会话的显示出来
    /// （新会话起来后要等约 1s 才收到第一份读数，这段时间窗口里旧值就是纯粹的假象）。
    ///
    /// **新增会话级读数时把它加进 [`SessionReadings`] 与 [`SessionReadings::apply_to`]**，
    /// 不要在几个调用点各抄一遍——`latency_ms` 当初就是那样抄了五处，阶段 3 加编解码读数时
    /// 漏掉了四处，于是旧值跨会话残留。
    ///
    /// 多开后它等价于「把默认（空）读数投影进来」，即 [`SessionReadings::apply_to`] 的统一
    /// 映射，避免两处字段清单漂移。
    fn clear_session_readings(&mut self) {
        SessionReadings::default().apply_to(self);
    }
}

/// [`RemoteManager`] 的构造参数。
#[expect(
    clippy::struct_excessive_bools,
    reason = "这些是彼此独立的用户/平台开关（原生分辨率、H.265、4:4:4、音频），合并不是一个布尔位"
)]
pub struct RemoteManagerConfig {
    /// 本机连接的服务端 `host:port`（用于补齐留空的 `rendezvous_host`）。
    pub server_host: String,
    /// 本端客户端名。
    pub self_client_name: String,
    /// 平台标识：`macos` / `windows` / `linux`。
    pub platform: String,
    /// 显示器数量（安装平台实现前的占位；安装后以 [`ScreenSource::displays`] 为准）。
    pub displays: u32,
    /// 初始是否允许被远程控制。
    pub enabled: bool,
    /// 数据面建立器。
    pub establisher: Arc<dyn TransportEstablisher>,
    /// 是否允许**原生分辨率**（4K）编码（默认 `false`）。
    ///
    /// 仅在被控端协商到**硬件 H.264** 时生效：编码宽度上限从 1920 放宽到 3840，档位码率
    /// 翻倍（封顶 30 Mbps）。VP9 路径不受影响。运行中修改经
    /// [`RemoteManager::set_native_resolution`]，只对**下一次会话**生效。
    pub native_resolution: bool,
    /// 屏幕编码参数。
    pub encode: EncodeOptions,
    /// 被控端对外共享的目录；`None` = 本端不接受任何文件请求。
    pub share_dir: Option<PathBuf>,
    /// 控制器下载文件的落地目录。
    pub download_dir: PathBuf,
    /// 被控端接入确认策略（默认 [`ApprovalPolicy::Confirm`]）。
    pub approval_policy: ApprovalPolicy,
    /// 可选的 H.264 编码器工厂（被控端用）。
    ///
    /// `None` = 本端没有 H.264 编码器。`client-gui` 在 Windows 上注入 `crates/win-video` 的实现。
    pub h264_encoder_factory: Option<Arc<dyn VideoEncoderFactory>>,
    /// 可选的 H.264 解码器工厂（控制器用）。
    ///
    /// `None` = 本端不能解 H.264，协商时不会向被控端声明 H.264 能力。
    pub h264_decoder_factory: Option<Arc<dyn VideoDecoderFactory>>,
    /// 可选的 H.265/HEVC 编码器工厂（被控端用）。
    ///
    /// `None` = 本端没有 H.265 编码器。仅当 [`Self::prefer_h265`] 为真且控制器也声明 H.265 时
    /// 才会被协商选中。
    pub h265_encoder_factory: Option<Arc<dyn VideoEncoderFactory>>,
    /// 可选的 H.265/HEVC 解码器工厂（控制器用）。
    ///
    /// `None` = 本端不能解 H.265，协商时不会向被控端声明 H.265 能力。
    pub h265_decoder_factory: Option<Arc<dyn VideoDecoderFactory>>,
    /// 是否**优先选择 H.265/HEVC**（默认 `true`，由 GUI 层决定）。
    ///
    /// 运行中修改经 [`RemoteManager::set_prefer_h265`]，只对**下一次会话**生效。
    pub prefer_h265: bool,
    /// 是否**优先 4:4:4（VP9 profile 1）**（默认 `false`，由 GUI 层决定）。
    ///
    /// 开启后即使控制器也支持 H.264/H.265，被控端仍优先协商 VP9——VP9 的 I444 色度不子采样，
    /// ClearType 文字的彩边最少；代价是软件编码、CPU 占用更高。优先级**高于**
    /// [`Self::prefer_h265`]。运行中修改经 [`RemoteManager::set_prefer_444`]，只对**下一次会话**
    /// 生效。
    pub prefer_444: bool,
    /// 可选的音频采集源（被控端用；Windows GUI/实例注入，其它平台为 `None`）。
    pub audio_source: Option<Arc<dyn AudioSource>>,
    /// 可选的音频播放目标（控制端用；`None` = 本端不请求对端采集声音）。
    pub audio_sink: Option<Arc<dyn AudioSink>>,
    /// 控制端会话开始时是否请求转发声音（用户偏好；运行中静音走
    /// [`RemoteManager::set_audio_enabled`]）。
    pub audio_enabled: bool,
    /// 运行期「允许被控端转发声音」开关（用户设置 + 本会话否决位）。
    ///
    /// 被控端音频任务每帧读取；置 false 时立即停止采集并上报带原因的状态。
    pub audio_allowed: Arc<AtomicBool>,
    /// 是否允许**会话内路径迁移**（中继 → P2P 打洞，协议 v12；默认 `true`，由 GUI 层决定）。
    ///
    /// 只在建立时实际走了**中继**、且本端建立器
    /// [`TransportEstablisher::migration_supported`] 为真时才可能发生；运行中修改经
    /// [`RemoteManager::set_punch_migration`]，只对**下一次会话**生效。
    pub punch_migration: bool,
}

/// 正在进行的会话句柄。
struct ActiveHandle {
    /// 本端角色（关闭被控开关时据此判断是否该中断）。
    ///
    /// 会话 ID 不在这里重复存：槽位的 `info.session_id` 是唯一真源（避免两份 id 漂移）。
    role: SessionRole,
    /// 中断信号。
    cancel: CancellationToken,
    /// 数据面是否**已建立**（`establish` 返回后才置位，见 [`RemoteManager::mark_active`]）。
    ///
    /// 用来区分「已跑起来的会话」与「刚受理、还在协商的占位会话」：针对**未签发**会话的空
    /// `session_id` 拒绝只该清掉后者，不该顺手掐断前者（见 `deny_unissued_request`）。
    established: bool,
}

/// 一个活动会话槽位（控制端 / 被控端共用）。
///
/// # 为什么需要槽位
///
/// 单会话时代，命令通道、输入缓冲、画面上报目标、UI 读数都挂在 `RemoteManager` 的单例字段
/// 上，于是「同一时刻只能有一个会话」被写死在结构里。多开要求每个控制器会话各自独立持有一套
/// 资源：集中到槽位后，中断 / 收尾 / 投影 / 命令投递全部按 `session_id` 落到具体槽位，
/// 互不干扰。
struct SessionSlot {
    /// 基础句柄（取消令牌、是否已建立、角色）。
    handle: ActiveHandle,
    /// UI 展示用的会话信息（含生命周期状态）。
    info: ActiveSessionInfo,
    /// 控制端命令投递端；被控端没有 `ControllerCommand` 通道，为 `None`。
    cmd_tx: Option<mpsc::Sender<ControllerCommand>>,
    /// 控制端输入缓冲（**每会话独立**）；被控端为 `None`。
    ///
    /// 输入不走 `cmd_tx`：那条通道满即静默丢，而按键抬起丢了会让远端永久卡键。
    /// 见 [`InputBuffer`]。
    input: Option<Arc<InputBuffer>>,
    /// 控制端画面上报目标（来自 frame-sink factory / 全局 sink / 空实现）；被控端为 `None`。
    frame_sink: Option<Arc<dyn FrameSink>>,
    /// 控制端目标客户端名（`RemoteConnectGrant.target_client`）；被控端为空串。
    peer_client: String,
    /// 本会话的会话级读数（统计 / 传输事件按 `session_id` 写进这里）。
    readings: SessionReadings,
}

/// 一次已发出、尚未匹配到授权的连接请求。
///
/// `RemoteConnectGrant` 不携带会话模式，控制器只能按目标客户端名回查自己当初请求的模式。
/// 多开后同一目标可能被连续请求多次（例如「仅观看」后再「完全控制」），故用 FIFO 队列保留
/// 全部请求、授权到达时取**最早一条**匹配项。
struct PendingConnectRequest {
    /// 目标客户端名。
    target_client: String,
    /// 请求的会话模式。
    mode: RemoteMode,
}

/// 被控端当前待用户确认的接入请求（内部）。
///
/// `token` 是握手凭证，**绝不进 UI 状态**——[`PendingApproval`] 只带展示字段。
struct PendingRequest {
    /// 会话 ID。
    session_id: String,
    /// 服务端下发的一次性 token。
    token: String,
    /// 发起方客户端名。
    from_name: String,
    /// 会话模式。
    mode: RemoteMode,
}

/// 控制器已受理、等待被控端确认的授权（内部）。
struct PendingGrant {
    /// 会话 ID。
    session_id: String,
    /// 服务端下发的一次性 token。
    token: String,
    /// 被控端 远程接入 ID。
    target_client: String,
    /// 被控端平台标识（仅日志）。
    target_platform: String,
    /// 会合/中继参数（已补齐 host）。
    params: RemoteParams,
    /// 会话模式。
    mode: RemoteMode,
    /// 中断信号（等待期间与建立后共用同一个）。
    cancel: CancellationToken,
    /// 会话命令接收端，建立后交给 `controller_task`。
    cmd_rx: mpsc::Receiver<ControllerCommand>,
}

/// 管理器内部可变状态。
#[derive(Default)]
struct Inner {
    /// 服务端下发的会合/中继参数（已补齐 host）。
    params: Option<RemoteParams>,
    /// 活动会话槽位表（按建立顺序追加）。
    sessions: Vec<SessionSlot>,
    /// **焦点会话** ID（`None` = 无会话；有会话时恒指向某个槽位，见 [`Inner::reassign_focus`]）。
    ///
    /// UI 的 `active` 与全部会话级读数投影的就是这一个槽位；`focus_session` 切换它。
    focus: Option<String>,
    /// 被控端挂起会话表。
    pending: Arc<PendingSessions>,
    /// 待匹配的连接请求（`RemoteConnectGrant` 不携带模式，授权到达时按 `target_client` 回查）。
    pending_connects: VecDeque<PendingConnectRequest>,
    /// 被控端待用户确认的接入请求。
    pending_request: Option<PendingRequest>,
    /// 控制器已受理、等待被控端确认的授权（多会话并发时按 sid 各存一条）。
    pending_grants: Vec<PendingGrant>,
    /// 乱序防御：被控端 `accepted` 先于授权到达时暂存的 `session_id` 集合（按 sid）。
    early_accepts: Vec<String>,
    /// 被控端等待确认的时限（默认 [`APPROVAL_TIMEOUT`]，测试可注入）。
    approval_timeout: Duration,
    /// 控制器等待确认的时限（默认 [`APPROVAL_WAIT_TIMEOUT`]，测试可注入）。
    approval_wait_timeout: Duration,
    /// 建立数据面的整体超时（默认 [`ESTABLISH_TIMEOUT`]，测试可注入）。
    establish_timeout: Duration,
    /// 只读模式：拒绝「完全控制 / 仅文件传输」，只接受「仅观看」。
    ///
    /// 由 macOS 登录窗口 agent 打开（见 `RemoteManager::set_read_only`）：登录窗口没有
    /// 可用的注入通道，也绝不能回传文件；与其让控制器以为拿到了完全控制，不如在
    /// `RemoteSessionIncoming` 阶段就明确拒绝。
    read_only: bool,
}

impl Inner {
    /// 按 `session_id` 查槽位。
    fn session(&self, session_id: &str) -> Option<&SessionSlot> {
        self.sessions
            .iter()
            .find(|slot| slot.info.session_id == session_id)
    }

    /// 按 `session_id` 查可变槽位。
    fn session_mut(&mut self, session_id: &str) -> Option<&mut SessionSlot> {
        self.sessions
            .iter_mut()
            .find(|slot| slot.info.session_id == session_id)
    }

    /// 移除并返回指定会话槽位（焦点移交由调用方按需处理，见 [`Self::reassign_focus`]）。
    fn remove_session(&mut self, session_id: &str) -> Option<SessionSlot> {
        let pos = self
            .sessions
            .iter()
            .position(|slot| slot.info.session_id == session_id)?;
        Some(self.sessions.remove(pos))
    }

    /// 当前是否已有被控端会话（被控端同一时刻最多一个，见 [`RemoteManager::handle_incoming`]）。
    fn has_controlled_session(&self) -> bool {
        self.sessions
            .iter()
            .any(|slot| slot.handle.role == SessionRole::Controlled)
    }

    /// 焦点会话被移除后，把焦点移交给剩余会话中 `started_at_ms` 最大的一个（否则清空）。
    ///
    /// 选最新建立的一条：多开时用户刚开的会话最可能是他还在看的那条；全部结束则回到 `None`。
    fn reassign_focus(&mut self) {
        self.focus = self
            .sessions
            .iter()
            .max_by_key(|slot| slot.info.started_at_ms)
            .map(|slot| slot.info.session_id.clone());
    }

    /// 当前全部活动会话的摘要（按 `started_at_ms` 升序，同刻保持插入顺序）。
    fn summaries(&self) -> Vec<SessionSummary> {
        let focus = self.focus.as_deref();
        let mut list: Vec<SessionSummary> = self
            .sessions
            .iter()
            .map(|slot| SessionSummary {
                session_id: slot.info.session_id.clone(),
                role: slot.info.role,
                peer_name: slot.info.peer_name.clone(),
                peer_client: slot.peer_client.clone(),
                peer_platform: slot.info.peer_platform.clone(),
                mode: slot.info.mode,
                state: slot.info.state,
                started_at_ms: slot.info.started_at_ms,
                latency_ms: slot.readings.latency_ms,
                transport: slot.readings.transport,
                focused: focus == Some(slot.info.session_id.as_str()),
            })
            .collect();
        // 稳定排序：同一毫秒内建立的两个会话保持插入顺序，不会每帧抖动。
        list.sort_by_key(|summary| summary.started_at_ms);
        list
    }
}

/// 从 [`Inner`] 提取的会话级 UI 投影。
///
/// 把「焦点会话的 `ActiveSessionInfo` + 读数」和「全部会话摘要」打包成一份，供
/// [`RemoteManager::refresh_ui_locked`] 一次写入 `ui_tx`。这样「UI 里的 `active` 与读数恒等于
/// 焦点槽位」是结构性保证，而不是靠每个调用点记得同步。
struct Projection {
    /// 焦点会话信息。
    active: Option<ActiveSessionInfo>,
    /// 焦点会话读数（无焦点时为默认值 = 空读数）。
    readings: SessionReadings,
    /// 全部会话摘要。
    sessions: Vec<SessionSummary>,
}

impl Projection {
    /// 按当前 `Inner` 计算投影。
    fn from_inner(inner: &Inner) -> Self {
        let focused = inner.focus.as_deref().and_then(|sid| inner.session(sid));
        Self {
            active: focused.map(|slot| slot.info.clone()),
            readings: focused.map_or_else(SessionReadings::default, |slot| slot.readings.clone()),
            sessions: inner.summaries(),
        }
    }

    /// 写进 UI 状态（只覆写会话级字段，不碰全局字段）。
    fn apply(self, s: &mut RemoteUiState) {
        s.sessions = self.sessions;
        s.active = self.active;
        self.readings.apply_to(s);
    }
}

/// 已安装的平台实现。
struct PlatformHandles {
    /// 屏幕采集源。
    screen: Arc<dyn ScreenSource>,
    /// 输入注入目标。
    input: Arc<dyn InputSink>,
}

/// 被控会话任务退出（正常结束、中断、取消、panic）时释放会话级采集句柄的 RAII 守卫。
///
/// 采集源由 `RemoteManager` 跨会话持有，平台实现会把打开的捕获会话缓存到下一次采集；
/// 不在任务退出时显式释放，`GraphicsCaptureSession` / `SCStream` 等会话级资源会跨会话
/// 残留，系统层面的「正在被采集」指示（Windows 11 的黄色捕获边框）也跟着不消失。
struct ReleaseCaptureOnDrop(Arc<dyn ScreenSource>);

impl Drop for ReleaseCaptureOnDrop {
    fn drop(&mut self) {
        self.0.release_capture();
    }
}

/// 按会话 ID 生成专属 [`FrameSink`] 的工厂类型（见 [`RemoteManager::install_frame_sink_factory`]）。
type FrameSinkFactory = dyn Fn(&str) -> Arc<dyn FrameSink> + Send + Sync;

/// 被控端共享目录（构造一次，会话间复用）。
struct ShareDir {
    /// 受限文件服务。
    service: Arc<FileService>,
    /// 原始路径（仅用于日志/UI 展示）。
    path: PathBuf,
}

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

    /// 中断该会话（只影响它，不影响其它会话）。
    pub fn abort(&self) {
        self.mgr.abort_session(&self.session_id);
    }

    /// 再发起一个新会话（**全局**操作：不改动本句柄对应的会话，供重连/多开用）。
    pub fn request_connect(&self, target_client: &str, mode: RemoteMode) {
        self.mgr.request_connect(target_client, mode);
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
            frame_sink_factory: RwLock::new(None),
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

    /// 一键中断**焦点会话**（UI 中断按钮，**不分角色**）。若正有接入请求待确认，也一并拒绝。
    ///
    /// 单会话时与旧行为完全一致（唯一会话就是焦点）；多开后只中止焦点会话，其余会话不受
    /// 影响——要全停用 [`Self::abort_all`]，要停指定会话用 [`Self::abort_session`]。
    /// 同时清理该会话相关的 `pending_grant` / `early_accept`。
    pub fn abort_active(&self) {
        // 待确认的接入请求随之中止：不该在用户已关闭/中断后还留着弹窗等点击。
        self.reject_pending_request("被控端中止了接入");
        // 注意：先取 id 到块外，别在 `if let` 的 scrutinee 里持锁（临时 MutexGuard 会活到
        // 块尾，之后再次 `lock_inner()` 会死锁——std::sync::Mutex 不可重入）。
        let sid = self.focused_session();
        if let Some(sid) = sid {
            self.abort_session(&sid);
        } else {
            // 无焦点会话：仍清掉可能残留的乱序暂存（与旧的 `conclude_session(None, _)` 等价）。
            self.lock_inner().early_accepts.clear();
        }
    }

    /// 结束指定会话：发 `RemoteSessionEnd{reason:"用户中断"}`、取消令牌、清该会话槽位，并
    /// 清掉同 sid 的 pending 授权 / 乱序暂存（若是被控会话同时清 pending 记录）。
    ///
    /// **不影响其它会话**；会话不存在时静默返回（仍清同 sid 的残留授权/暂存，保持幂等）。
    pub fn abort_session(&self, session_id: &str) {
        let mut inner = self.lock_inner();
        let Some(slot) = inner.remove_session(session_id) else {
            inner.pending_grants.retain(|g| g.session_id != session_id);
            inner.early_accepts.retain(|sid| sid != session_id);
            return;
        };
        slot.handle.cancel.cancel();
        if let Some(input) = slot.input.as_ref() {
            // 清掉残留输入：没来得及发出的按键/移动不能带到下一场对端。
            input.clear();
        }
        if slot.handle.role == SessionRole::Controlled {
            // 被控端：控制器还没拨进来时挂起记录仍在表里，一并撤掉，不必等下一个 TTL 窗口。
            inner.pending.remove(session_id);
        }
        inner.pending_grants.retain(|g| g.session_id != session_id);
        inner.early_accepts.retain(|sid| sid != session_id);
        if inner.focus.as_deref() == Some(session_id) {
            inner.reassign_focus();
        }
        let proj = Projection::from_inner(&inner);
        self.update_ui(move |s| proj.apply(s));
        drop(inner);
        self.send(ControlMessage::RemoteSessionEnd {
            session_id: session_id.to_owned(),
            reason: "用户中断".to_owned(),
        });
    }

    /// 结束全部会话并拒绝待确认请求（同时清 pending 授权 / 乱序暂存 / 待匹配连接请求）。
    ///
    /// 用于身份切换（[`Self::set_controller_only`]）：控制通道会随之重建，旧通道下建立的每条
    /// 会话都不再成立。每条会话按 [`Self::abort_session`] 的语义各发一次 `RemoteSessionEnd`。
    pub fn abort_all(&self) {
        self.reject_pending_request("被控端中止了接入");
        let sids: Vec<String> = {
            let inner = self.lock_inner();
            inner
                .sessions
                .iter()
                .map(|slot| slot.info.session_id.clone())
                .collect()
        };
        for sid in sids {
            self.abort_session(&sid);
        }
        // 清掉没有槽位对应的残留状态（乱序暂存 / 待匹配连接请求）。
        let mut inner = self.lock_inner();
        inner.pending_grants.clear();
        inner.early_accepts.clear();
        inner.pending_connects.clear();
    }

    /// 关闭「允许被远程控制」时的清理：拒绝待确认请求，并中断**本机作为被控端**的会话。
    ///
    /// 与 [`Self::abort_active`] 的关键区别是**分角色**：开关语义是「**允许被**远程控制」，
    /// 关掉它不该掐断一条「本机正在控制别人」（[`SessionRole::Controller`]）的出站会话，也不该
    /// 动它的 `pending_grant`（那会让一条正在协商的控制器会话莫名失败）。
    fn abort_controlled_session(&self) {
        // 待确认的接入请求一律拒绝（既有行为）：用户已关开关，不该再留着弹窗等点击。
        self.reject_pending_request("被控端中止了接入");
        let sid = {
            let inner = self.lock_inner();
            inner
                .sessions
                .iter()
                .find(|slot| slot.handle.role == SessionRole::Controlled)
                .map(|slot| slot.info.session_id.clone())
        };
        let Some(sid) = sid else {
            return;
        };
        self.lock_inner().pending.remove(&sid);
        self.send(ControlMessage::RemoteSessionEnd {
            session_id: sid.clone(),
            reason: "用户关闭被控开关".to_owned(),
        });
        self.conclude_session(Some(&sid), None);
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

    /// 投递一条输入事件到**焦点**控制器会话（无焦点会话时静默丢弃）。
    ///
    /// 走 [`InputBuffer`] 而不是命令通道：鼠标移动会合并（last-wins）、队列满时只挤掉最旧的
    /// 移动，**按键/鼠标键的按下与抬起永不丢弃**——抬起丢了会让远端永久卡键。
    pub fn send_input(&self, event: InputEvent) {
        if let Some(sid) = self.focused_session() {
            self.send_input_for(&sid, event);
        }
    }

    /// 投递一条输入事件到**指定**控制器会话（每会话独立 `InputBuffer`）。
    ///
    /// 会话不存在或不是控制端（没有输入缓冲）时静默丢弃。槽位在 `start_controller` 创建时
    /// 就已带输入缓冲，`Connecting` 期间的输入也会被缓冲，与旧行为一致。
    pub fn send_input_for(&self, session_id: &str, event: InputEvent) {
        let inner = self.lock_inner();
        if let Some(input) = inner
            .session(session_id)
            .and_then(|slot| slot.input.as_ref())
        {
            input.push(event);
        }
    }

    /// 请求被控端切换到某台显示器（作用于焦点会话）。
    pub fn select_display(&self, display: u32) {
        match self.focused_session() {
            Some(sid) => self.select_display_for(&sid, display),
            // 无焦点会话：保留旧行为——UI 上的选择先记下，下个会话仍能看到。
            None => self.update_ui(|s| s.selected_display = display),
        }
    }

    /// 请求**指定**会话的对端切换到某台显示器（更新该会话的 `selected_display` 读数并发命令）。
    pub fn select_display_for(&self, session_id: &str, display: u32) {
        self.apply_readings(session_id, |r| r.selected_display = display);
        self.send_command_for(session_id, ControllerCommand::SelectDisplay(display));
    }

    /// 下发画质档位（作用于焦点会话；由被控端生效）。`quality` 是全局偏好，始终更新。
    pub fn set_quality(&self, preset: QualityPreset) {
        self.update_ui(|s| s.quality = preset);
        if let Some(sid) = self.focused_session() {
            self.send_command_for(&sid, ControllerCommand::SetQuality(preset));
        }
    }

    /// 向**指定**会话下发画质档位（全局偏好 `quality` 仍更新，仅命令定向到该会话）。
    pub fn set_quality_for(&self, session_id: &str, preset: QualityPreset) {
        self.update_ui(|s| s.quality = preset);
        self.send_command_for(session_id, ControllerCommand::SetQuality(preset));
    }

    /// 下发帧率上限（30 / 60；作用于焦点会话，由被控端生效）。
    ///
    /// 无焦点会话时只更新 UI 偏好，不报错——与 [`Self::set_quality`] 一致：命令静默丢弃，
    /// 界面上的选择仍应保留到下一次会话。
    pub fn set_frame_rate(&self, fps: u8) {
        self.update_ui(|s| s.frame_rate = fps);
        if let Some(sid) = self.focused_session() {
            self.send_command_for(&sid, ControllerCommand::SetFrameRate(fps));
        }
    }

    /// 向**指定**会话下发帧率上限（全局偏好 `frame_rate` 仍更新）。
    pub fn set_frame_rate_for(&self, session_id: &str, fps: u8) {
        self.update_ui(|s| s.frame_rate = fps);
        self.send_command_for(session_id, ControllerCommand::SetFrameRate(fps));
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

    /// 立即尝试一次会话内路径迁移（中继 → P2P 打洞；作用于焦点会话）。
    ///
    /// 供 UI 的「立即尝试 P2P」按钮使用。只在**焦点是控制器会话、会话仍在中继上、且本会话
    /// 构造了迁移运行时**时生效；其余情况静默无操作（见 [`ControllerCommand::MigrateNow`]）。
    pub fn trigger_migration(&self) {
        self.send_command(ControllerCommand::MigrateNow);
    }

    /// 向**指定**会话发送「立即尝试路径迁移」。
    pub fn trigger_migration_for(&self, session_id: &str) {
        self.send_command_for(session_id, ControllerCommand::MigrateNow);
    }

    /// 把本机剪贴板文本发给被控端（焦点会话）。
    pub fn send_clipboard(&self, text: String) {
        self.send_command(ControllerCommand::Clipboard(text));
    }

    /// 把本机剪贴板文本发给**指定**会话的对端。
    pub fn send_clipboard_for(&self, session_id: &str, text: String) {
        self.send_command_for(session_id, ControllerCommand::Clipboard(text));
    }

    /// 请求被控端把它的剪贴板发过来（焦点会话；结果经 [`FrameSink::on_clipboard`] 回给 UI）。
    pub fn request_clipboard(&self) {
        self.send_command(ControllerCommand::ClipboardRequest);
    }

    /// 请求**指定**会话的对端把它的剪贴板发过来。
    pub fn request_clipboard_for(&self, session_id: &str) {
        self.send_command_for(session_id, ControllerCommand::ClipboardRequest);
    }

    /// 立刻探测一次延迟（作用于焦点会话；结果异步进该会话的 `latency_ms`，非阻塞）。
    ///
    /// 供 UI 的「测延迟」按钮与切到会话窗口时刷新读数用。会话循环**仅在当前无在途心跳样本时**
    /// 才真的发一次心跳；周期读数仍由 1s 的心跳给出（见 [`crate::session::HEARTBEAT_INTERVAL`]）。
    pub fn ping(&self) {
        self.send_command(ControllerCommand::Ping);
    }

    /// 立刻对**指定**会话探测一次延迟。
    pub fn ping_for(&self, session_id: &str) {
        self.send_command_for(session_id, ControllerCommand::Ping);
    }

    /// 列出被控端共享目录下的内容（焦点会话；结果进该会话的 `remote_entries` 读数）。
    pub fn list_remote_dir(&self, path: &str) {
        match self.focused_session() {
            Some(sid) => self.list_remote_dir_for(&sid, path),
            None => self.update_ui(|s| {
                path.clone_into(&mut s.remote_dir);
                s.remote_entries.clear();
            }),
        }
    }

    /// 列出**指定**会话对端的共享目录（更新该会话读数并发命令）。
    pub fn list_remote_dir_for(&self, session_id: &str, path: &str) {
        self.apply_readings(session_id, |r| {
            path.clone_into(&mut r.remote_dir);
            r.remote_entries.clear();
        });
        self.send_command_for(
            session_id,
            ControllerCommand::File(TransferCommand::List {
                path: path.to_owned(),
            }),
        );
    }

    /// 下载被控端的某个文件到本机 `download_dir`（焦点会话）。
    pub fn download_remote_file(&self, path: &str) {
        self.send_command(ControllerCommand::File(TransferCommand::Download {
            path: path.to_owned(),
        }));
    }

    /// 下载**指定**会话对端的某个文件到本机 `download_dir`。
    pub fn download_remote_file_for(&self, session_id: &str, path: &str) {
        self.send_command_for(
            session_id,
            ControllerCommand::File(TransferCommand::Download {
                path: path.to_owned(),
            }),
        );
    }

    /// 上传本机文件到被控端的共享目录（焦点会话）。
    pub fn upload_local_file(&self, local: PathBuf, remote: &str) {
        self.send_command(ControllerCommand::File(TransferCommand::Upload {
            local,
            remote: remote.to_owned(),
        }));
    }

    /// 上传本机文件到**指定**会话对端的共享目录。
    pub fn upload_local_file_for(&self, session_id: &str, local: PathBuf, remote: &str) {
        self.send_command_for(
            session_id,
            ControllerCommand::File(TransferCommand::Upload {
                local,
                remote: remote.to_owned(),
            }),
        );
    }

    /// 取消一次在途传输（焦点会话）。
    pub fn cancel_transfer(&self, id: u64) {
        self.send_command(ControllerCommand::File(TransferCommand::Cancel { id }));
    }

    /// 取消**指定**会话里的一次在途传输。
    pub fn cancel_transfer_for(&self, session_id: &str, id: u64) {
        self.send_command_for(
            session_id,
            ControllerCommand::File(TransferCommand::Cancel { id }),
        );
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

    /// 请求被控端锁定屏幕（焦点会话；被控端只在完全控制模式下执行）。
    pub fn lock_screen(&self) {
        self.send_command(ControllerCommand::LockScreen);
    }

    /// 请求**指定**会话的被控端锁定屏幕。
    pub fn lock_screen_for(&self, session_id: &str) {
        self.send_command_for(session_id, ControllerCommand::LockScreen);
    }

    /// 请求被控端启停音频采集（焦点会话；控制器动作）。
    ///
    /// `false` 同时是控制端的「静音」：停止采集能省下 ~100 kbps，也少一份隐私暴露。
    /// 该开关**同时**写偏好原子位——本次会话立即生效，下一次会话也沿用。
    pub fn set_audio_enabled(&self, enabled: bool) {
        self.audio_enabled_pref.store(enabled, Ordering::Relaxed);
        self.send_command(ControllerCommand::SetAudioEnabled { enabled });
    }

    /// 只向**指定**会话发 `SetAudioEnabled`；全局偏好原子位 `audio_enabled_pref` 仍更新
    /// （新会话开始时沿用该偏好）。
    pub fn set_audio_enabled_for(&self, session_id: &str, enabled: bool) {
        self.audio_enabled_pref.store(enabled, Ordering::Relaxed);
        self.send_command_for(session_id, ControllerCommand::SetAudioEnabled { enabled });
    }

    /// 当前「会话开始时请求转发声音」偏好。
    #[must_use]
    pub fn audio_enabled(&self) -> bool {
        self.audio_enabled_pref.load(Ordering::Relaxed)
    }

    /// 设置被控端「允许转发声音」的**本会话**开关（不落盘）。
    ///
    /// 置 false 后音频任务会在 20 ms 内停下并上报「本机已停止转发声音」；用户重新允许后
    /// 需要控制端再发一次 `SetAudioEnabled{true}`。
    pub fn set_audio_allowed(&self, allowed: bool) {
        self.cfg.audio_allowed.store(allowed, Ordering::Relaxed);
    }

    /// 设置控制端**本地播放音量**（百分比，0–200）。不上线。
    pub fn set_audio_volume(&self, percent: u32) {
        if let Some(sink) = self.cfg.audio_sink.as_ref() {
            sink.set_volume(percent);
        }
    }

    /// 取控制端播放读数（无播放能力时为 `None`）。
    #[must_use]
    pub fn audio_playback_stats(&self) -> Option<AudioPlaybackStats> {
        self.cfg.audio_sink.as_ref().map(|sink| sink.snapshot())
    }

    /// 批准当前待确认的接入请求；`remember` 为真时把该对端加入信任列表（此后免弹窗）。
    ///
    /// 由 UI 线程调用，**不在 Tokio 运行时内**，故派生会话任务走构造时捕获的运行时句柄。
    pub fn approve_pending(&self, remember: bool) {
        let Some(req) = self.lock_inner().pending_request.take() else {
            return;
        };
        if remember {
            self.trust_peer(req.from_name.clone());
        }
        self.update_ui(|s| s.pending_approval = None);
        // 理论上平台实现在 `handle_incoming` 里已校验过；若中途被卸下，只能拒绝。
        let Some((screen, input)) = self.platform_arc() else {
            self.send(ControlMessage::RemoteSessionResponse {
                session_id: req.session_id,
                accepted: false,
                reason: Some("被控端缺少屏幕/输入实现".to_owned()),
            });
            return;
        };
        self.accept_incoming(req, screen, input);
    }

    /// 拒绝当前待确认的接入请求；`reason` 为空时用「用户拒绝」。
    pub fn reject_pending(&self, reason: Option<String>) {
        let reason = reason.unwrap_or_else(|| "用户拒绝".to_owned());
        self.reject_pending_request(&reason);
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

    /// 建立数据面：对取消敏感 + 整体超时兜底（见 [`ESTABLISH_TIMEOUT`]）。
    ///
    /// **取消是主要退出路径**：用户点「中断」时 `cancel` 立即生效，不必等超时。超时只是最后
    /// 一道保险，避免 DNS 慢 / 连接挂住 / 信令卡住时 UI 永久停在「连接中」、会话任务与
    /// `pending_grant`/`active` 一起泄漏。无论走哪条退出路径，错误都由调用方的
    /// `finish_session` 收尾（清 `active`、清 `cmd_tx`），不留悬挂状态。
    async fn establish_guarded(
        &self,
        request: EstablishRequest,
        role: Role,
        cancel: &CancellationToken,
    ) -> RemoteResult<EstablishedStream> {
        let deadline = self.lock_inner().establish_timeout;
        let attempt = self.cfg.establisher.establish(request, role);
        tokio::select! {
            // 取消分支放前面：用户中断必须立刻生效，不能被超时拖住。
            () = cancel.cancelled() => Err(RemoteError::Cancelled),
            result = tokio::time::timeout(deadline, attempt) => match result {
                Ok(r) => r,
                Err(_) => Err(RemoteError::Signaling("建立数据面超时".to_owned())),
            },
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

    /// 把某会话标为 `Active`（若该槽位仍存在），并记下数据面实际走的路径。
    ///
    /// 这是「数据面已建立」的唯一判定点：槽位句柄的 `established`、会话信息的状态
    /// [`SessionState::Active`] 与该会话读数里的 `transport` 一并置位，随后重新投影。
    ///
    /// 按 `session_id` 落槽位天然自带守卫：会话已被中断/收尾（槽位不存在）时这里的写入直接
    /// 丢弃。`establish` 可能跑满 `establish_timeout`，期间会话可能已经结束；多开后更不能把
    /// 一条会话的路径写进另一条的槽位。
    fn mark_active(&self, session_id: &str, path: TransportPath) {
        let mut inner = self.lock_inner();
        let Some(slot) = inner.session_mut(session_id) else {
            return;
        };
        slot.handle.established = true;
        slot.info.state = SessionState::Active;
        slot.readings.transport = Some(path);
        self.refresh_ui_locked(&inner);
    }

    /// 会话收尾：只移除该 `session_id` 的槽位，写全局 `session_end` 事件，失败时写 `last_error`。
    ///
    /// 若结束的是**焦点会话**，焦点自动移交给剩余会话中 `started_at_ms` 最大的一个（否则
    /// `focus = None`），并重新投影 `ui_tx`。不属于当前任何活动会话的迟到 `finish_session`
    /// 直接忽略（不会误伤别的会话）。
    fn finish_session(&self, session_id: &str, result: RemoteResult<SessionEnd>) {
        // `Err` 一律视为「连接是断的/失败的」（`deliberate: false`），这是断线自动重连的唯一判据；
        // `Ok(SessionEnd)` 的 `deliberate` 由会话循环按结束原因给出。
        let (reason, failed, deliberate) = match result {
            Ok(end) => (end.reason, false, end.deliberate),
            Err(err) => (err.to_string(), true, false),
        };
        let mut inner = self.lock_inner();
        let Some(slot) = inner.remove_session(session_id) else {
            return;
        };
        if let Some(input) = slot.input.as_ref() {
            // 清掉残留输入：上一场没来得及发出的按键/移动不能带到下一场对端。
            input.clear();
        }
        // 防御性清理：正常情况下授权在 begin 时已消费、乱序暂存在 start 时已摘除。
        inner.pending_grants.retain(|g| g.session_id != session_id);
        inner.early_accepts.retain(|sid| sid.as_str() != session_id);
        if inner.focus.as_deref() == Some(session_id) {
            inner.reassign_focus();
        }
        self.send(ControlMessage::RemoteSessionEnd {
            session_id: session_id.to_owned(),
            reason: reason.clone(),
        });
        let sid = session_id.to_owned();
        let end = SessionEnd {
            reason: reason.clone(),
            deliberate,
        };
        let projection = Projection::from_inner(&inner);
        self.update_ui(move |s| {
            projection.apply(s);
            s.session_end = Some((sid, end));
            if failed {
                s.last_error = Some(reason);
            }
        });
    }

    /// 会话收尾的**唯一**清理路径：取消并移除匹配的槽位、清掉与之绑定的 `pending_grant` /
    /// `early_accept`，并按需记录错误。返回是否真的移除了一个会话槽位。
    ///
    /// - `Some(sid)`：只作用于该会话；
    /// - `None`：作用于**焦点会话**（旧的单会话语义）。
    ///
    /// # 为什么要收敛到一处
    ///
    /// 会话槽位一旦残留而没有定时器兜底（例如某条早退分支清了 `pending_grant` 却直接 `return`），
    /// UI 就会永久停在 `Negotiating`/`Connecting`——用户看到的是「卡住」。让所有结束分支都走
    /// 这里，就不可能出现「清了授权却漏了会话槽位」的组合。
    fn conclude_session(&self, session_id: Option<&str>, error: Option<String>) -> bool {
        let mut inner = self.lock_inner();
        let sid = if let Some(sid) = session_id {
            sid.to_owned()
        } else {
            let Some(sid) = inner.focus.clone() else {
                // 无焦点会话：仍清掉可能残留的授权/乱序暂存（与旧语义一致），不动任何槽位。
                inner.pending_grants.clear();
                inner.early_accepts.clear();
                return false;
            };
            sid
        };
        // 只清与目标会话绑定的授权 / 乱序暂存（其它会话的授权绝不能误伤）。
        inner.pending_grants.retain(|g| g.session_id != sid);
        inner.early_accepts.retain(|s| s != &sid);
        let Some(slot) = inner.remove_session(&sid) else {
            return false;
        };
        slot.handle.cancel.cancel();
        if let Some(input) = slot.input.as_ref() {
            input.clear();
        }
        if inner.focus.as_deref() == Some(sid.as_str()) {
            inner.reassign_focus();
        }
        let projection = Projection::from_inner(&inner);
        self.update_ui(move |s| {
            projection.apply(s);
            if let Some(err) = error {
                s.last_error = Some(err);
            }
        });
        true
    }

    /// 处理**未签发会话**的拒绝（`RemoteSessionResponse{accepted:false}` 且 `session_id` 为空）。
    ///
    /// 服务端在会话签发之前就会拒绝（目标离线 / 未开启被控，见
    /// `crates/server/src/control_plane/remote.rs::deny_connect`），此时响应里没有 id 可对号。
    ///
    /// 为什么不能直接「清掉任意会话」：本机完全可能在同一时刻已经跑着一条**已建立**的会话
    /// （例如用户正被远程控制着，又去点了一个离线对端），那条空 `session_id` 的拒绝与它毫无
    /// 关系，却会把它掐断、并把「对端离线」写成它的失败原因——用户看到的是「好好的会话被人
    /// 点没了」。
    ///
    /// 多开语义：只清**最早一个尚未建立的 pending grant / 占位会话**（没有时退而清最早一条
    /// 乱序暂存），并记 `last_error`；**已建立**的会话与其它在途协商原样保留——一条不带 id 的
    /// 拒绝只对应最早那一次未完成的请求。
    ///
    /// 返回是否清掉了一个占位会话。
    fn deny_unissued_request(&self, error: String) -> bool {
        let target = {
            let inner = self.lock_inner();
            // ① 最早一条尚未消费的授权（FIFO：`pending_grants` 按受理顺序追加）。
            inner
                .pending_grants
                .first()
                .map(|g| g.session_id.clone())
                .or_else(|| {
                    // ② 没有待确认授权时，找最早建立的「尚未建立数据面」的占位槽位。
                    inner
                        .sessions
                        .iter()
                        .filter(|slot| !slot.handle.established)
                        .min_by_key(|slot| slot.info.started_at_ms)
                        .map(|slot| slot.info.session_id.clone())
                })
                .or_else(|| {
                    // ③ 只有乱序暂存（确认先到、授权还没来）时清最早一条。
                    inner.early_accepts.first().cloned()
                })
        };
        let Some(sid) = target else {
            // 没有待决协商可清（本机若已有会话，那是**已建立**的一条）：只报错，不动会话。
            self.update_ui(move |s| s.last_error = Some(error));
            return false;
        };
        if self.conclude_session(Some(&sid), Some(error.clone())) {
            return true;
        }
        // 目标只有乱序暂存（还没有槽位）：conclude 不会写错误，这里补记。
        self.update_ui(move |s| s.last_error = Some(error));
        false
    }

    /// 处理 `RemoteCapability`。
    fn on_capability(&self, params: Option<RemoteParams>) {
        let filled = params.map(|mut p| {
            if p.rendezvous_host.is_empty() {
                p.rendezvous_host.clone_from(&self.cfg.server_host);
            }
            p
        });
        let capability = filled.is_some();
        {
            let mut inner = self.lock_inner();
            inner.params = filled;
        }
        self.update_ui(move |s| {
            s.capability = capability;
        });
        if capability {
            self.announce();
            // 提前登记到会合服务器。**这一步不能省**：控制器的中继请求若早于被控端登记到达
            // signal_server，会被静默丢弃（见 `TransportEstablisher::prepare` 的说明）。
            self.prewarm();
        }
    }

    /// 受理一次控制器会话（`RemoteConnectGrant`）。
    ///
    /// **多开语义**：不再中止已有控制器会话，直接为本次授权新建槽位并设为焦点。这里**不建立
    /// 数据面**：先记录授权、置 `Negotiating`，等被控端回 `accepted:true`（见
    /// [`Self::begin_controller_session`]）后才 `establish`。若被控端确认先于授权到达
    /// （乱序），立刻建立。
    fn start_controller(
        &self,
        session_id: &str,
        token: String,
        target_client: String,
        target_platform: &str,
        params: RemoteParams,
    ) {
        let mut filled = params;
        if filled.rendezvous_host.is_empty() {
            filled.rendezvous_host.clone_from(&self.cfg.server_host);
        }
        // `RemoteConnectGrant` 按客户端名寻址：回查可远程列表把展示名补上。
        let peer_name = {
            let ui = self.ui_tx.borrow();
            ui.peers
                .iter()
                .find(|p| p.client_name == target_client)
                .map_or_else(|| target_client.clone(), |p| p.display_name.clone())
        };
        // 槽位创建时就定下专属画面上报目标（factory 时序：收到授权即生成一次并固定给本会话）。
        // 在 `Inner` 锁外调用外部实现，避免 factory 回调里访问管理器时死锁。
        let frame_sink = self.frame_sink_for_session(session_id);
        let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CAPACITY);
        let cancel = CancellationToken::new();

        let already_accepted = {
            let mut inner = self.lock_inner();
            // 按 `target_client` 取最早一条匹配的请求还原模式；无匹配回退 `Control`。
            let mode = match inner
                .pending_connects
                .iter()
                .position(|req| req.target_client == target_client)
            {
                Some(pos) => inner
                    .pending_connects
                    .remove(pos)
                    .map_or(RemoteMode::Control, |req| req.mode),
                None => RemoteMode::Control,
            };
            // 同 id 的旧槽位（理论上不该出现，服务端按会话签发唯一 id）：先移除并取消，避免
            // 表里出现两个同 id 槽位让查找出现二义。
            if let Some(old) = inner.remove_session(session_id) {
                old.handle.cancel.cancel();
            }
            inner.pending_grants.retain(|g| g.session_id != session_id);
            debug!(target_platform = %target_platform, peer = %peer_name, "受理控制器会话，等待对端确认");
            let info = ActiveSessionInfo {
                session_id: session_id.to_owned(),
                role: SessionRole::Controller,
                peer_name,
                // 控制器侧已知对端的平台（来自授权消息/目标选择）。
                peer_platform: target_platform.to_owned(),
                mode,
                state: SessionState::Negotiating,
                started_at_ms: now_ms(),
            };
            inner.sessions.push(SessionSlot {
                handle: ActiveHandle {
                    role: SessionRole::Controller,
                    cancel: cancel.clone(),
                    established: false,
                },
                info,
                cmd_tx: Some(cmd_tx),
                input: Some(Arc::new(InputBuffer::new())),
                frame_sink: Some(frame_sink),
                peer_client: target_client.clone(),
                readings: SessionReadings::default(),
            });
            // 新会话成为焦点：单会话时与旧行为完全一致；多开时切到最新受理的一条。
            inner.focus = Some(session_id.to_owned());
            inner.pending_grants.push(PendingGrant {
                session_id: session_id.to_owned(),
                token,
                target_client,
                target_platform: target_platform.to_owned(),
                params: filled,
                mode,
                cancel,
                cmd_rx,
            });
            // 乱序防御：确认已先到则立刻消费该暂存并建立。
            let already_accepted =
                match inner.early_accepts.iter().position(|sid| sid == session_id) {
                    Some(pos) => {
                        inner.early_accepts.remove(pos);
                        true
                    }
                    None => false,
                };
            let projection = Projection::from_inner(&inner);
            self.update_ui(move |s| {
                projection.apply(s);
                s.last_error = None;
                // 新会话开始：清掉上一次会话的结束信息（与旧行为一致）。
                s.session_end = None;
            });
            already_accepted
        };
        if already_accepted {
            self.begin_controller_session(session_id);
        } else {
            self.arm_wait_timeout(session_id);
        }
    }

    /// 被控端确认后真正启动控制器会话：`Negotiating` → `Connecting`，派生 `controller_task`。
    ///
    /// 按 `session_id` 取对应授权——多开时各会话的确认互不干扰。
    fn begin_controller_session(&self, session_id: &str) {
        let (grant, input, sink) = {
            let mut inner = self.lock_inner();
            let Some(pos) = inner
                .pending_grants
                .iter()
                .position(|g| g.session_id == session_id)
            else {
                return;
            };
            let grant = inner.pending_grants.remove(pos);
            // 状态推进：`Negotiating` → `Connecting`；`mark_active` 会在 `establish` 返回后升到 `Active`。
            let (input, sink) = match inner.session_mut(session_id) {
                Some(slot) => {
                    slot.info.state = SessionState::Connecting;
                    (slot.input.clone(), slot.frame_sink.clone())
                }
                None => (None, None),
            };
            self.refresh_ui_locked(&inner);
            (grant, input, sink)
        };
        let Some(me) = self.self_weak.upgrade() else {
            warn!("管理器已释放，忽略连接确认");
            return;
        };
        debug!(target_platform = %grant.target_platform, "对端已确认，开始建立数据面");
        let sid = grant.session_id.clone();
        let cancel = grant.cancel.clone();
        // 槽位创建时已固定专属输入缓冲与画面上报目标；槽位意外缺失时用空实现兜底。
        let input = input.unwrap_or_else(|| Arc::new(InputBuffer::new()));
        let sink = sink.unwrap_or_else(|| Arc::new(NullFrameSink));
        let task = async move {
            let result = me
                .controller_task(
                    sid.clone(),
                    grant.token,
                    grant.target_client,
                    grant.params,
                    grant.mode,
                    grant.cmd_rx,
                    cancel,
                    input,
                    sink,
                )
                .await;
            me.finish_session(&sid, result);
        };
        self.spawn_detached(task);
    }

    /// 控制器会话任务体。
    #[expect(
        clippy::too_many_arguments,
        reason = "会话任务需要完整上下文；再包一层结构体反而增加无谓样板"
    )]
    async fn controller_task(
        self: &Arc<Self>,
        session_id: String,
        token: String,
        target_client: String,
        params: RemoteParams,
        mode: RemoteMode,
        cmd_rx: mpsc::Receiver<ControllerCommand>,
        cancel: CancellationToken,
        input: Arc<InputBuffer>,
        sink: Arc<dyn FrameSink>,
    ) -> RemoteResult<SessionEnd> {
        let local_name = self.local_name();
        let handshake = plan_controller_handshake(&session_id, &token, &local_name)?;
        // 迁移运行时需要这些；`request` 会把它们 move 走。
        let migrate_params = params.clone();
        let migrate_peer = target_client.clone();
        let request = EstablishRequest {
            session_id: session_id.clone(),
            local_name: local_name.clone(),
            peer_name: target_client,
            params,
            prefer_direct: true,
            early: handshake.hello_frame.clone(),
            // 打洞会话标识由一次性 token 派生：两端各自算出同一个值，signal_server 的明文会合流量里
            // 看不到它（见 `crate::punch`）。`token` 就在手边。
            punch_cookie: crate::punch::conn_id_from_token(&token).to_be_bytes(),
        };
        let established = self
            .establish_guarded(request, Role::Controller, &cancel)
            .await?;
        // 记录实际路径（打洞 / 直连 / 中继），供 UI 展示。迁移运行时也按它决定是否构造。
        let path = established.path;
        self.mark_active(&session_id, path);
        // 可靠层指标句柄（仅打洞路径）：会话循环每秒与上一份快照求差，上报重传/乱序增量。
        let reliable = established.reliable;
        let duplex = established.stream;
        // 会话内迁移：只有中继会话才值得尝试。控制器侧 token **预置好**（迁移 `conn_id` 由它
        // 派生）；统计上报端与会话循环共用同一个句柄。
        let stats = self.build_stats_reporter(cancel.clone(), &session_id);
        let migration = self.build_migration_runtime(
            Role::Controller,
            &session_id,
            path,
            migrate_params,
            migrate_peer,
            stats.clone(),
            cancel.clone(),
        );
        if let Some(rt) = migration.as_ref() {
            rt.set_token(&token);
        }
        // 落地目录可能还不存在（首次使用）；建不出来就让下载直接失败，别让它到 99% 才炸。
        if let Err(err) = tokio::fs::create_dir_all(&self.cfg.download_dir).await {
            warn!(error = %err, dir = %self.cfg.download_dir.display(), "创建下载目录失败");
        }
        let config = ControllerConfig {
            // 下面还要用 `session_id` 绑定统计/传输泵，这里克隆一份交给会话循环。
            session_id: session_id.clone(),
            // token 同时用于 KDF 认证，必须与被控端 `RemoteSessionIncoming` 收到的那个一致。
            token,
            local_name,
            mode,
            stats,
            h264_decoder_factory: self.cfg.h264_decoder_factory.clone(),
            h265_decoder_factory: self.cfg.h265_decoder_factory.clone(),
            prefer_h265: self.prefer_h265.load(Ordering::Relaxed),
            audio: self.cfg.audio_sink.clone(),
            audio_enabled: self.audio_enabled_pref.load(Ordering::Relaxed),
            reliable,
        };
        // 控制器不提供文件服务（`service: None`），只负责发起与落地。
        let transfer = self.build_transfer_hub(
            None,
            self.cfg.download_dir.clone(),
            cancel.clone(),
            &session_id,
        );
        // 输入走**本会话槽位**的独立缓冲（合并移动、抬起不丢）；`cmd_rx` 仍承载其它命令。
        // 管理器与这个会话循环共享同一个 `Arc`，`send_input_for` 直接 `push` + 唤醒，多开时
        // 各路输入互不串台。画面上报目标同样是槽位创建时固定下来的专属 sink。
        run_controller_inner(
            duplex, config, handshake, cmd_rx, input, transfer, sink, cancel, migration,
        )
        .await
    }

    /// 造一个传输状态机并把事件泵到 UI 状态（事件按 `session_id` 落入对应会话槽位）。
    fn build_transfer_hub(
        self: &Arc<Self>,
        service: Option<Arc<FileService>>,
        local_root: PathBuf,
        cancel: CancellationToken,
        session_id: &str,
    ) -> TransferHub {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let hub = TransferHub::new(service, local_root, event_tx);
        if let Some(me) = self.self_weak.upgrade() {
            let sid = session_id.to_owned();
            tokio::spawn(async move {
                pump_transfer_events(me, event_rx, cancel, sid).await;
            });
        }
        hub
    }

    /// 造一个统计上报句柄，并把事件泵进 UI 状态（事件按 `session_id` 落入对应会话槽位）。
    ///
    /// 与 [`Self::build_transfer_hub`] 同一套路：会话循环通过通道上报，泵任务（持弱指针，管理器
    /// 释放即退出）把事件写进对应槽位的 [`SessionReadings`]，仅当该槽位是焦点时同步投影到
    /// `ui_tx`。`cancel` 随会话结束触发，泵随之退出，不留悬挂任务。绑定 `session_id` 后，
    /// 旧会话的迟到事件只会因槽位不存在而被丢弃，绝不会写进新会话。
    fn build_stats_reporter(
        self: &Arc<Self>,
        cancel: CancellationToken,
        session_id: &str,
    ) -> SessionStatsReporter {
        let (tx, rx) = mpsc::unbounded_channel();
        if let Some(me) = self.self_weak.upgrade() {
            let sid = session_id.to_owned();
            tokio::spawn(async move {
                pump_session_stats(me, rx, cancel, sid).await;
            });
        }
        SessionStatsReporter::new(tx)
    }

    /// 按数据面建立结果构造会话内迁移运行时。
    ///
    /// 只有三个条件同时成立才构造（否则返回 `None`，会话循环的迁移路径零开销）：
    /// ① 实际路径是**中继**（打洞/直连没有可迁移的目标）；② 用户开关打开；
    /// ③ 本端建立器声明支持迁移（`always_use_relay`/对称 NAT 下不白付预算）。
    #[expect(
        clippy::too_many_arguments,
        reason = "这些参数一一对应会话上下文（角色/会话/token/参数/统计/取消），打包无收益"
    )]
    fn build_migration_runtime(
        &self,
        role: Role,
        session_id: &str,
        path: TransportPath,
        params: RemoteParams,
        peer_name: String,
        stats: SessionStatsReporter,
        cancel: CancellationToken,
    ) -> Option<Arc<MigrateRuntime>> {
        if path != TransportPath::Relay
            || !self.punch_migration.load(Ordering::Relaxed)
            || params.always_use_relay
            || !self.cfg.establisher.migration_supported()
        {
            return None;
        }
        Some(Arc::new(MigrateRuntime {
            role,
            establisher: Arc::clone(&self.cfg.establisher),
            params,
            session_id: session_id.to_owned(),
            local_name: self.local_name(),
            peer_name,
            // 控制器在构造后立刻 `set_token`；被控端的 token 只有 `authorize` 之后才有，
            // 由 `run_controlled_inner` 填写。
            token: std::sync::OnceLock::new(),
            initial_path: path,
            stats,
            cancel,
            timing: MigrateTiming::default(),
        }))
    }

    /// 处理 `RemoteSessionIncoming`（被控端）。
    ///
    /// 确认门控：`Auto` 或已信任对端直接接受；`Confirm` 且未信任则**不回响应、不登记 token、
    /// 不派生任务**，只挂起等用户（见 [`Self::approve_pending`] / [`Self::reject_pending`]），
    /// 并在 [`APPROVAL_TIMEOUT`] 后自动拒绝。
    fn handle_incoming(
        &self,
        session_id: String,
        token: String,
        from_name: String,
        mode: RemoteMode,
    ) {
        if !self.ui_tx.borrow().enabled {
            self.send(rejection(session_id, "被控端未开启远程控制"));
            return;
        }
        if self.lock_inner().read_only && mode != RemoteMode::ViewOnly {
            self.send(rejection(
                session_id,
                "被控端处于只读模式（登录窗口），只接受「仅观看」",
            ));
            return;
        }
        let Some((screen, input)) = self.platform_arc() else {
            self.send(rejection(session_id, "被控端缺少屏幕/输入实现"));
            return;
        };
        // 同一时刻只允许一个待确认请求，避免弹窗叠罗汉与「批准了哪一条」的歧义。
        if self.lock_inner().pending_request.is_some() {
            self.send(rejection(session_id, "被控端有待确认的接入请求"));
            return;
        }
        // 被控端同一时刻最多一个会话：已有被控会话时拒绝新的接入；但本机作为**控制端**的
        // 出站会话不占这个名额（多开后本机完全可以一边控制别人、一边被控）。
        let has_controlled = self.lock_inner().has_controlled_session();
        if has_controlled {
            self.send(rejection(session_id, "被控端已有进行中的会话"));
            return;
        }

        let (policy, trusted) = {
            let ui = self.ui_tx.borrow();
            (
                ui.approval_policy,
                ui.trusted_peers.iter().any(|n| n == &from_name),
            )
        };
        let req = PendingRequest {
            session_id: session_id.clone(),
            token,
            from_name,
            mode,
        };
        if policy == ApprovalPolicy::Auto || trusted {
            self.accept_incoming(req, screen, input);
            return;
        }

        // `Confirm` + 未信任：挂起等用户拍板。
        let timeout = self.lock_inner().approval_timeout;
        let deadline_ms =
            now_ms().saturating_add(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX));
        let pending_ui = PendingApproval {
            session_id: session_id.clone(),
            from_name: req.from_name.clone(),
            mode,
            deadline_ms,
        };
        self.lock_inner().pending_request = Some(req);
        self.update_ui(move |s| s.pending_approval = Some(pending_ui));
        self.arm_approval_timeout(&session_id);
    }

    /// 真正接受一次接入请求：登记一次性 token → 回 `accepted:true` → 置 active → 派生被控任务。
    fn accept_incoming(
        &self,
        req: PendingRequest,
        screen: Arc<dyn ScreenSource>,
        input: Arc<dyn InputSink>,
    ) {
        // **在 `req.token` 被 move 进 `PendingSession` 之前**算出打洞会话标识，作为参数传给
        // `controlled_task`（`PendingSession::new` 会 move 掉 `req.token`，顺序不能反）。
        let punch_cookie = crate::punch::conn_id_from_token(&req.token).to_be_bytes();
        // 登记一次性 token（握手时消费），再回 accepted。
        self.lock_inner().pending.insert(PendingSession::new(
            req.session_id.clone(),
            req.token,
            req.from_name.clone(),
            req.mode,
        ));
        self.send(ControlMessage::RemoteSessionResponse {
            session_id: req.session_id.clone(),
            accepted: true,
            reason: None,
        });
        let cancel = CancellationToken::new();
        let info = ActiveSessionInfo {
            session_id: req.session_id.clone(),
            role: SessionRole::Controlled,
            peer_name: req.from_name,
            // 被控端拿不到对端平台：`RemoteSessionIncoming` 只带 `from_name`。
            peer_platform: String::new(),
            mode: req.mode,
            state: SessionState::Connecting,
            started_at_ms: now_ms(),
        };
        {
            let mut inner = self.lock_inner();
            // 同 id 的旧槽位（理论不该出现）：先移除并取消，避免表里同 id 二义。
            if let Some(old) = inner.remove_session(&req.session_id) {
                old.handle.cancel.cancel();
            }
            inner.sessions.push(SessionSlot {
                handle: ActiveHandle {
                    role: SessionRole::Controlled,
                    cancel: cancel.clone(),
                    established: false,
                },
                info,
                // 被控端只发送画面：没有命令通道 / 输入缓冲 / 画面上报目标。
                cmd_tx: None,
                input: None,
                frame_sink: None,
                // 被控端会话的 `peer_client` 恒为空串（见 `SessionSummary`）。
                peer_client: String::new(),
                readings: SessionReadings::default(),
            });
            // 被控会话成为焦点（同旧行为：被控端同一时刻最多一个，它一建立就是当前会话）。
            inner.focus = Some(req.session_id.clone());
            let projection = Projection::from_inner(&inner);
            self.update_ui(move |s| {
                projection.apply(s);
                // 新会话开始：清掉上一次会话的结束信息（与旧行为一致）。
                s.session_end = None;
            });
        }

        let Some(me) = self.self_weak.upgrade() else {
            return;
        };
        let sid = req.session_id;
        let mode = req.mode;
        let release = ReleaseCaptureOnDrop(Arc::clone(&screen));
        let task = async move {
            let _release = release;
            let result = me
                .controlled_task(sid.clone(), mode, punch_cookie, screen, input, cancel)
                .await;
            me.finish_session(&sid, result);
        };
        self.spawn_detached(task);
    }

    /// 被控端会话任务体。
    #[expect(
        clippy::too_many_lines,
        reason = "握手 + 建立 + 会话循环 + 收尾是一段不可分割的控制流，拆开会丢掉时序全貌"
    )]
    async fn controlled_task(
        self: &Arc<Self>,
        session_id: String,
        mode: RemoteMode,
        punch_cookie: [u8; 8],
        screen: Arc<dyn ScreenSource>,
        input: Arc<dyn InputSink>,
        cancel: CancellationToken,
    ) -> RemoteResult<SessionEnd> {
        let pending = Arc::clone(&self.lock_inner().pending);
        // 迁移运行时需要一份 params；`request` 会把它 move 走。
        let params = self.current_params()?;
        let request = EstablishRequest {
            session_id: session_id.clone(),
            local_name: self.local_name(),
            peer_name: String::new(),
            params: params.clone(),
            prefer_direct: true,
            early: Vec::new(),
            // 与被控端 token 同源的打洞会话标识（在 `accept_incoming` 里、token 被 move 前算出）。
            punch_cookie,
        };
        let established = self
            .establish_guarded(request, Role::Controlled, &cancel)
            .await?;
        // 记录实际路径（打洞 / 直连 / 中继），供 UI 展示。
        let path = established.path;
        info!(?path, "被控端数据面已建立");
        // 诊断：每秒打印可靠层自己的状态（**debug**；默认 info 下静默）。与
        // `controlled.rs` 的 `QoS 调整` 日志（应用层心跳 RTT）对照，可区分
        // 「网络传输层慢」与「应用层排队/单帧过大」。
        let reliable_logger = established.reliable.as_ref().map(|metrics| {
            let metrics = Arc::clone(metrics);
            let cancel = cancel.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(1));
                tick.tick().await;
                let mut prev = metrics.snapshot();
                loop {
                    tokio::select! {
                        () = cancel.cancelled() => break,
                        _ = tick.tick() => {
                            let now = metrics.snapshot();
                            debug!(
                                srtt_ms = now.srtt_us / 1000,
                                rto_ms = now.rto_us / 1000,
                                cwnd_kb = now.cwnd_bytes / 1024,
                                inflight_kb = now.inflight_bytes / 1024,
                                peer_window = now.peer_window_segments,
                                rto_timeouts = now.rto_timeouts.saturating_sub(prev.rto_timeouts),
                                fast_retransmits =
                                    now.fast_retransmits.saturating_sub(prev.fast_retransmits),
                                out_of_order =
                                    now.out_of_order_segments.saturating_sub(prev.out_of_order_segments),
                                duplicate = now.duplicate_segments.saturating_sub(prev.duplicate_segments),
                                "可靠层状态"
                            );
                            prev = now;
                        }
                    }
                }
            })
        });
        self.mark_active(&session_id, path);
        let duplex = established.stream;
        // 会话内迁移：只有中继会话才值得尝试。被控端的 token 只有 `authorize` 之后才有，
        // 由 `run_controlled_inner` 填入运行时；统计上报端与会话循环共用同一个句柄。
        let stats = self.build_stats_reporter(cancel.clone(), &session_id);
        let migration = self.build_migration_runtime(
            Role::Controlled,
            &session_id,
            path,
            params,
            String::new(),
            stats.clone(),
            cancel.clone(),
        );
        let config = ControlledConfig {
            // 下面还要用 `session_id` 绑定传输泵，这里克隆一份交给会话循环。
            session_id: session_id.clone(),
            local_name: self.local_name(),
            mode,
            pending,
            encode: self.cfg.encode,
            native_resolution: self.native_resolution.load(Ordering::Relaxed),
            capture_watchdog: CAPTURE_WATCHDOG,
            unchanged_resend: UNCHANGED_RESEND_INTERVAL,
            stats,
            h264_encoder_factory: self.cfg.h264_encoder_factory.clone(),
            h265_encoder_factory: self.cfg.h265_encoder_factory.clone(),
            prefer_h265: self.prefer_h265.load(Ordering::Relaxed),
            prefer_444: self.prefer_444.load(Ordering::Relaxed),
            lock_on_disconnect: Arc::clone(&self.auto_lock_on_disconnect),
            audio: self.cfg.audio_source.clone(),
            audio_allowed: Arc::clone(&self.cfg.audio_allowed),
        };
        let clipboard = self
            .clipboard
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // 被控端只**应答**文件请求：共享目录未配置时传 `None`，一切请求都会被拒。
        //
        // 「仅观看」模式同样不给文件服务——这是权限边界，不只是 UI 偏好：否则控制器能在只读
        // 会话里下载被控端的文件（或写入）。真正的强制点在这里（被控端拒绝），控制器的 UI
        // 隐藏只是顺带的。
        let service = self
            .share
            .as_ref()
            .filter(|_| mode != RemoteMode::ViewOnly)
            .map(|s| Arc::clone(&s.service));
        let local_root = self
            .share
            .as_ref()
            .map_or_else(|| self.cfg.download_dir.clone(), |s| s.path.clone());
        let transfer = self.build_transfer_hub(service, local_root, cancel.clone(), &session_id);
        let result = run_controlled_inner(
            duplex, config, screen, input, clipboard, transfer, cancel, migration,
        )
        .await;
        if let Some(handle) = reliable_logger {
            handle.abort();
        }
        result
    }

    /// 处理 `RemoteSessionResponse`（控制器侧）。
    ///
    /// - `accepted:true` 命中该 `session_id` 的待确认授权 → 启动该会话的数据面；若授权尚未
    ///   到达（乱序）则按 sid 暂存，等 [`Self::start_controller`] 到达时立即建立。
    /// - 拒绝：`session_id` 非空时只收尾该 sid；**为空**时按「最早一个待决请求被拒」处理，
    ///   只清占位协商（见 [`Self::deny_unissued_request`]）。
    ///
    /// **拒绝路径的 `session_id` 可能是空串**（服务端在会话签发之前就拒绝了：目标离线/未开启
    /// 被控，见 `crates/server/src/control_plane/remote.rs::deny_connect`），因此不能拿它
    /// 去对号。多开后更不能假设「某个会话就是被拒的那一个」：已建立的会话一律保留，只清最早
    /// 一个未建立的占位。
    fn on_session_response(&self, session_id: &str, accepted: bool, reason: Option<String>) {
        if accepted {
            let matches_grant = self
                .lock_inner()
                .pending_grants
                .iter()
                .any(|g| g.session_id == session_id);
            if matches_grant {
                self.begin_controller_session(session_id);
            } else if !session_id.is_empty() {
                // 乱序防御：确认先于授权到达，按 sid 暂存，等授权到达时立即建立。按集合去重，
                // 服务端重发同一条确认不应堆积多条。
                let mut inner = self.lock_inner();
                if !inner.early_accepts.iter().any(|sid| sid == session_id) {
                    inner.early_accepts.push(session_id.to_owned());
                }
            }
            return;
        }

        let reason = reason.unwrap_or_else(|| "对端拒绝".to_owned());
        if session_id.is_empty() {
            // 未签发会话即可拒绝：响应里没有 id 可对号，只能按「当前待决请求被拒」处理。
            //
            // **关键**：必须连同 `active` 里的**占位会话**一起清——早退分支若只清授权就直接
            // return，兜底的 `on_wait_timeout` 会因 `pending_grant` 已空而失效，`active` 就永久
            // 停在 `Negotiating`。但**已建立**的会话不能清（它与这条拒绝无关），故走
            // [`Self::deny_unissued_request`] 而不是 `conclude_session(None, _)`。
            self.deny_unissued_request(reason);
            return;
        }
        // 非空 sid：按 id 对号清理；不属于当前会话（迟到的拒绝）则原样忽略。
        self.conclude_session(Some(session_id), Some(reason));
    }

    /// 处理 `RemoteSessionEnd`：中断匹配的会话且**不再回发**结束（避免回声）。
    fn on_remote_session_end(&self, session_id: &str, reason: &str) {
        // 会话已被服务端判死：挂起记录留着也不会再被消费。
        self.lock_inner().pending.remove(session_id);
        self.conclude_session(Some(session_id), Some(reason.to_owned()));
    }

    /// 取平台实现（若已安装）。
    fn platform_arc(&self) -> Option<(Arc<dyn ScreenSource>, Arc<dyn InputSink>)> {
        self.read_platform()
            .as_ref()
            .map(|p| (Arc::clone(&p.screen), Arc::clone(&p.input)))
    }

    /// 派生一个后台任务；优先用构造时捕获的运行时句柄（同步方法可能不在运行时内调用）。
    fn spawn_detached<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Some(rt) = self.rt.clone() {
            rt.spawn(fut);
        } else {
            warn!("无 Tokio 运行时句柄，无法派生远程会话任务");
        }
    }

    /// 取出并拒绝当前待确认的接入请求（无则返回 `false`）。**不登记 token**。
    fn reject_pending_request(&self, reason: &str) -> bool {
        let Some(req) = self.lock_inner().pending_request.take() else {
            return false;
        };
        self.update_ui(|s| s.pending_approval = None);
        self.send(ControlMessage::RemoteSessionResponse {
            session_id: req.session_id,
            accepted: false,
            reason: Some(reason.to_owned()),
        });
        true
    }

    /// 武装被控端确认超时：到点若**仍是同一条**请求，自动拒绝。
    fn arm_approval_timeout(&self, session_id: &str) {
        let Some(rt) = self.rt.clone() else {
            debug!("无 Tokio 运行时句柄，跳过确认超时计时");
            return;
        };
        let timeout = self.lock_inner().approval_timeout;
        let Some(me) = self.self_weak.upgrade() else {
            return;
        };
        let sid = session_id.to_owned();
        rt.spawn(async move {
            tokio::time::sleep(timeout).await;
            me.on_approval_timeout(&sid);
        });
    }

    /// 确认超时到点：仅当同一条请求仍在挂起时拒绝。
    fn on_approval_timeout(&self, session_id: &str) {
        let mut inner = self.lock_inner();
        let is_pending = inner
            .pending_request
            .as_ref()
            .is_some_and(|r| r.session_id == session_id);
        if !is_pending {
            return;
        }
        inner.pending_request = None;
        drop(inner);
        self.update_ui(|s| s.pending_approval = None);
        self.send(ControlMessage::RemoteSessionResponse {
            session_id: session_id.to_owned(),
            accepted: false,
            reason: Some("等待确认超时".to_owned()),
        });
    }

    /// 武装控制器等待确认超时：到点若授权仍未获确认，清理并报错。
    fn arm_wait_timeout(&self, session_id: &str) {
        let Some(rt) = self.rt.clone() else {
            debug!("无 Tokio 运行时句柄，跳过确认等待计时");
            return;
        };
        let timeout = self.lock_inner().approval_wait_timeout;
        let Some(me) = self.self_weak.upgrade() else {
            return;
        };
        let sid = session_id.to_owned();
        rt.spawn(async move {
            tokio::time::sleep(timeout).await;
            me.on_wait_timeout(&sid);
        });
    }

    /// 控制器等待确认超时：只清理该 `session_id` 的授权与占位槽位，记错误。
    ///
    /// 按 sid 精确清理（不再用「当前会话」泛指）：多开后某条会话的确认超时绝不能把焦点或其它
    /// 会话清掉。授权已被消费（确认已到、会话已建立）时本超时无操作。
    fn on_wait_timeout(&self, session_id: &str) {
        let is_pending = self
            .lock_inner()
            .pending_grants
            .iter()
            .any(|g| g.session_id == session_id);
        if !is_pending {
            return;
        }
        self.conclude_session(Some(session_id), Some("等待对端确认超时".to_owned()));
    }
}

/// 造一条拒绝响应。
fn rejection(session_id: String, reason: &str) -> ControlMessage {
    ControlMessage::RemoteSessionResponse {
        session_id,
        accepted: false,
        reason: Some(reason.to_owned()),
    }
}

impl RemoteBridge for RemoteManager {
    fn attach(&self, sender: mpsc::Sender<ControlMessage>) {
        *self.lock_upstream() = Some(sender);
        self.update_ui(|s| s.connected = true);
        // 重连后若已具备能力，重新上报开关与显示器数。
        if self.ui_tx.borrow().capability {
            self.announce();
        }
    }

    fn handle_control_message(&self, msg: ControlMessage) -> bool {
        match msg {
            ControlMessage::RemoteCapability { params } => {
                self.on_capability(params);
                true
            }
            // 这三个变体是「客户端 → 服务端」方向的，正常不会下发；认领并忽略。
            ControlMessage::RemoteAnnounce { .. }
            | ControlMessage::RemotePeerListRequest
            | ControlMessage::RemoteConnectRequest { .. } => true,
            ControlMessage::RemotePeerList { peers } => {
                self.update_ui(move |s| s.peers = peers);
                true
            }
            ControlMessage::RemoteConnectGrant {
                session_id,
                token,
                target_client,
                target_platform,
                params,
            } => {
                self.start_controller(&session_id, token, target_client, &target_platform, params);
                true
            }
            ControlMessage::RemoteSessionIncoming {
                session_id,
                token,
                from_name,
                mode,
            } => {
                self.handle_incoming(session_id, token, from_name, mode);
                true
            }
            ControlMessage::RemoteSessionResponse {
                session_id,
                accepted,
                reason,
            } => {
                self.on_session_response(&session_id, accepted, reason);
                true
            }
            ControlMessage::RemoteSessionEnd { session_id, reason } => {
                self.on_remote_session_end(&session_id, &reason);
                true
            }
            _ => false,
        }
    }

    fn on_disconnected(&self) {
        *self.lock_upstream() = None;
        // 控制通道已断，服务端会把这侧的会话判死：任何挂起请求/授权/连接请求都不可能再走通。
        // 待确认的接入请求**只本地清掉、不发拒绝**（没有通道可发；即便发出去，服务端也已
        // 回收该会话，只会记一条「未知 session」），否则用户点「接受」会给一个永远起不来的
        // 会话登记 token 并回 accepted:true。
        {
            let mut inner = self.lock_inner();
            // 取消并清空**全部**会话（多开后每一条都要收掉），同时清掉各会话的残留输入。
            for slot in inner.sessions.drain(..) {
                slot.handle.cancel.cancel();
                if let Some(input) = slot.input.as_ref() {
                    input.clear();
                }
            }
            inner.focus = None;
            inner.pending_request = None;
            inner.pending_grants.clear();
            inner.early_accepts.clear();
            inner.pending_connects.clear();
        }
        self.update_ui(|s| {
            s.connected = false;
            s.active = None;
            s.sessions.clear();
            s.pending_approval = None;
            // 控制通道已断：会话级读数不再可信，清掉。
            s.clear_session_readings();
        });
    }
}

/// 常驻出站泵：把 [`RemoteManager::out_backlog`] 里的积压消息**保序**转发到**当前**控制通道发送端。
///
/// # 性质
///
/// - **不丢（拥塞时）**：通道满时在 `Sender::send().await` 上等待，直到下游（客户端的控制通道
///   写循环）腾出位置。只有「未 attach / 已断开」（取不到发送端）或「发送端已关闭」才丢弃，
///   与旧 `try_send` 语义一致。这就是关键生命周期消息（`accepted:true`、`RemoteSessionEnd`…）
///   不再因瞬时拥塞消失的原因。
/// - **保序**：入队与「取件 + 置 `out_inflight`」在同一把积压锁内完成，泵单任务串行转发；
///   排空期间 `out_inflight` 恒为 `true`，[`RemoteManager::send`] 因而不会插入同步快路径。
/// - **不空转**：无积压时挂在 `notify.notified()` 上；被唤醒才排空。控制通道断开时同理（不忙等），
///   等下一次 `attach` 换上新的发送端后继续转发。这里选择「断开不退出」，好处是不必在
///   attach/disconnect 之间反复重建任务；代价是断开期间的消息会被丢弃（那时也确实发不出去）。
/// - **不拖住管理器**：每轮只在锁内取件，转发时 `drop(mgr)` 后才 `await`，不跨 await 持有 `Arc`。
async fn pump_outbound(mgr: Weak<RemoteManager>, notify: Arc<Notify>) {
    loop {
        // 无积压时在此挂起（不空转）；管理器释放后弱指针升级失败即退出。
        notify.notified().await;
        loop {
            let Some(mgr) = mgr.upgrade() else {
                return;
            };
            // 锁内「取件 + 标记在途」：与 `send` 的快路径判断互斥，保证任何两条消息不乱序。
            let next = {
                let mut backlog = mgr.lock_backlog();
                let item = backlog.pop_front();
                if item.is_some() {
                    mgr.out_inflight.store(true, Ordering::Release);
                }
                item
            };
            let Some(msg) = next else {
                // 排空：清除在途标记后再退出内层循环。因取件与本判断同锁，不会有消息被漏掉。
                mgr.out_inflight.store(false, Ordering::Release);
                break;
            };
            // 取当前发送端的克隆后释放 `Arc`，别跨 await 持有它（否则会拖住管理器的释放）。
            let tx = mgr.lock_upstream().clone();
            drop(mgr);
            if let Some(tx) = tx {
                // 阻塞点：通道满时在此等待；绝不因拥塞丢。
                if tx.send(msg).await.is_err() {
                    debug!("控制通道已关闭，丢弃远程消息");
                }
            } else {
                debug!("控制通道尚未就绪或已断开，丢弃远程消息");
            }
        }
    }
}

/// 把传输事件泵进对应会话槽位，直到会话结束（hub 被 drop，通道关闭）或管理器释放。
///
/// 绑定 `session_id`：旧会话的迟到事件只会落到旧会话的槽位（已不存在则丢弃），不会写进新会话。
async fn pump_transfer_events(
    mgr: Arc<RemoteManager>,
    mut rx: mpsc::UnboundedReceiver<TransferEvent>,
    cancel: CancellationToken,
    session_id: String,
) {
    loop {
        let event = tokio::select! {
            () = cancel.cancelled() => break,
            event = rx.recv() => match event {
                Some(event) => event,
                // hub 已随会话结束被 drop。
                None => break,
            },
        };
        apply_transfer_event(&mgr, &session_id, event);
    }
}

/// 把一条传输事件写进**指定会话**的读数（焦点会话会同步投影到 `ui_tx`）。
fn apply_transfer_event(mgr: &RemoteManager, session_id: &str, event: TransferEvent) {
    mgr.apply_readings(session_id, move |r| match event {
        TransferEvent::Listed { path, entries } => {
            r.remote_dir = path;
            r.remote_entries = entries;
        }
        TransferEvent::Started(progress) => {
            r.transfers.retain(|t| t.id != progress.id);
            r.transfers.push(progress);
            r.transfer_note = None;
        }
        TransferEvent::Progress { id, done, total } => {
            if let Some(t) = r.transfers.iter_mut().find(|t| t.id == id) {
                t.done = done;
                t.total = total;
            }
        }
        TransferEvent::Finished { id, path } => {
            r.transfers.retain(|t| t.id != id);
            r.transfer_note = Some(format!("已完成：{path}"));
        }
        TransferEvent::Failed { id, reason } => {
            r.transfers.retain(|t| t.id != id);
            r.transfer_note = Some(format!("失败：{reason}"));
        }
    });
}

/// 把会话统计事件泵进对应会话槽位，直到会话结束（reporter 被 drop，通道关闭）或管理器释放。
///
/// 绑定 `session_id`：旧会话的迟到事件只会落到旧会话的槽位（已不存在则丢弃），不会写进新会话。
async fn pump_session_stats(
    mgr: Arc<RemoteManager>,
    mut rx: mpsc::UnboundedReceiver<SessionStats>,
    cancel: CancellationToken,
    session_id: String,
) {
    loop {
        let event = tokio::select! {
            () = cancel.cancelled() => break,
            event = rx.recv() => match event {
                Some(event) => event,
                // reporter 已随会话结束被 drop。
                None => break,
            },
        };
        apply_session_stats(&mgr, &session_id, event);
    }
}

/// 把一条统计事件写进**指定会话**的读数（焦点会话会同步投影到 `ui_tx`，非焦点只更新摘要）。
#[expect(
    clippy::too_many_lines,
    reason = "一条事件一个分支的扁平 match；拆开只会让新增字段时漏改"
)]
fn apply_session_stats(mgr: &RemoteManager, session_id: &str, event: SessionStats) {
    match event {
        SessionStats::Rtt(rtt) => {
            // 毫秒足够 UI 展示；超长 RTT（> ~49 天）不可信，钳到 u32 上限即可，不 panic。
            let sample = u32::try_from(rtt.as_millis()).unwrap_or(u32::MAX);
            mgr.apply_readings(session_id, move |r| {
                // EMA 平滑：`new = (old * 3 + sample) / 4`，无旧值时直接用样本。用 u64 中间量
                // 避免 `old * 3` 溢出 u32；结果恒 <= 二者最大值，`try_from` 必成功。
                r.latency_ms = Some(match r.latency_ms {
                    Some(old) => u32::try_from((u64::from(old) * 3 + u64::from(sample)) / 4)
                        .unwrap_or(u32::MAX),
                    None => sample,
                });
            });
        }
        SessionStats::Encode {
            encode_ms,
            capture_us,
            fps,
            bitrate_kbps,
            skipped,
            keyframes,
            idr_kbps,
            idr_bytes,
            p_kbps,
            changed_permille,
        } => {
            // 被控端编码侧读数：直接写入，不做平滑（数值本身已是 1s 窗口的平均）。
            mgr.apply_readings(session_id, move |r| {
                r.encode_ms = Some(encode_ms);
                r.encode_capture_us = Some(capture_us);
                r.encode_skipped = Some(skipped);
                r.encode_fps = Some(fps);
                r.encode_kbps = Some(bitrate_kbps);
                r.encode_keyframes = Some(keyframes);
                r.encode_idr_kbps = Some(idr_kbps);
                r.encode_idr_bytes = Some(idr_bytes);
                r.encode_p_kbps = Some(p_kbps);
                r.encode_changed_permille = Some(changed_permille);
            });
        }
        SessionStats::KeyframeRequest { reason } => {
            // 按原因累计。UI 跨轮询求差得到每秒速率（见 `RemoteView::poll_keyframe_rate`）。
            let index = reason.index();
            mgr.apply_readings(session_id, move |r| {
                if let Some(slot) = r.keyframe_requests.get_mut(index) {
                    *slot = slot.saturating_add(1);
                }
            });
        }
        SessionStats::Decode {
            decode_ms,
            recv_kbps,
            frames,
            packets,
            dropped,
            patches,
            e2e_ms,
            backlog,
            jitter_ms,
            clock_offset_us,
        } => {
            mgr.apply_readings(session_id, move |r| {
                r.decode_ms = Some(decode_ms);
                r.recv_kbps = Some(recv_kbps);
                r.decode_frames = Some(frames);
                r.decode_packets = Some(packets);
                r.decode_dropped = Some(dropped);
                r.decode_patches = Some(patches);
                r.e2e_ms = Some(e2e_ms);
                r.decode_backlog = Some(backlog);
                r.jitter_ms = Some(jitter_ms);
                // `UNKNOWN_OFFSET` 是「尚未估计」的哨兵：UI 要显示「—」，不能拿去算延迟。
                r.clock_offset_us =
                    (clock_offset_us != crate::clock::UNKNOWN_OFFSET).then_some(clock_offset_us);
            });
        }
        SessionStats::Codec { codec } => {
            mgr.apply_readings(session_id, move |r| r.codec = Some(codec));
        }
        SessionStats::EncodeDims { width, height } => {
            mgr.apply_readings(session_id, move |r| r.encode_dims = Some((width, height)));
        }
        SessionStats::DecoderInfo {
            backend,
            adapter,
            hardware,
        } => {
            mgr.apply_readings(session_id, move |r| {
                r.decode_backend = Some(backend);
                r.decode_adapter = if adapter.is_empty() {
                    None
                } else {
                    Some(adapter)
                };
                r.decode_hardware = Some(hardware);
            });
        }
        SessionStats::Host(host) => {
            // 整机遥测：直接覆盖（字段本身是 1s 窗口读数）。`Box` 在这里解引用。
            mgr.apply_readings(session_id, move |r| r.host = Some(*host));
        }
        SessionStats::Transport(stats) => {
            mgr.apply_readings(session_id, move |r| r.transport_stats = Some(stats));
        }
        SessionStats::Audio(state) => {
            mgr.apply_readings(session_id, move |r| {
                r.audio_available = state.available;
                r.audio_enabled = state.enabled;
                r.audio_reason.clone_from(&state.reason);
            });
        }
        SessionStats::AudioPlayback(stats) => {
            mgr.apply_readings(session_id, move |r| {
                r.audio_received = stats.received;
                r.audio_dropped = stats.dropped;
                r.audio_underruns = stats.underruns;
                r.audio_buffer_ms = stats.buffer_ms;
            });
        }
        SessionStats::TransportPath {
            session_id: event_sid,
            path,
        } => {
            // **按会话守卫**：事件自带的 sid 必须与泵绑定的 sid 一致（迟到的旧事件不得把路径
            // 写进别的会话）；再按槽位落库（槽位不存在即丢弃）。
            if event_sid == session_id {
                mgr.apply_readings(session_id, move |r| r.transport = Some(path));
            }
        }
    }
}

/// 当前时间（毫秒，自 epoch）。
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::{DecodedFrame, DisplayInfo};
    use crate::transport::{EstablishedStream, TransportPath};
    use async_trait::async_trait;

    /// 一个永不成功的建立器（仅用于状态机单测，不触发真实会话）。
    struct NeverEstablisher;

    #[async_trait]
    impl TransportEstablisher for NeverEstablisher {
        async fn establish(
            &self,
            _request: EstablishRequest,
            _role: Role,
        ) -> RemoteResult<EstablishedStream> {
            Err(RemoteError::Signaling("测试用建立器".to_owned()))
        }
    }

    /// 记录 `prepare` 调用的建立器替身（验证预登记时序）。
    #[derive(Default)]
    struct SpyEstablisher {
        /// 已收到的 `prepare` 调用：(本端客户端名, 会合主机)。
        prepared: std::sync::Mutex<Vec<(String, String)>>,
    }

    impl SpyEstablisher {
        /// 取已记录调用的快照。
        fn calls(&self) -> Vec<(String, String)> {
            self.prepared.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl TransportEstablisher for SpyEstablisher {
        async fn prepare(&self, params: &RemoteParams, local_name: &str) -> RemoteResult<()> {
            self.prepared
                .lock()
                .unwrap()
                .push((local_name.to_owned(), params.rendezvous_host.clone()));
            Ok(())
        }

        async fn establish(
            &self,
            _request: EstablishRequest,
            _role: Role,
        ) -> RemoteResult<EstablishedStream> {
            Err(RemoteError::Signaling("测试用建立器".to_owned()))
        }
    }

    /// 捕获 `EstablishRequest` 的建立器替身（验证 `punch_cookie` 传递）。
    #[derive(Default)]
    struct CaptureEstablisher {
        /// 收到的全部建立请求。
        requests: std::sync::Mutex<Vec<EstablishRequest>>,
    }

    impl CaptureEstablisher {
        /// 取已捕获请求的 `punch_cookie` 快照。
        fn cookies(&self) -> Vec<[u8; 8]> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .map(|r| r.punch_cookie)
                .collect()
        }
    }

    #[async_trait]
    impl TransportEstablisher for CaptureEstablisher {
        async fn establish(
            &self,
            request: EstablishRequest,
            _role: Role,
        ) -> RemoteResult<EstablishedStream> {
            self.requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(request);
            Err(RemoteError::Signaling("测试用建立器".to_owned()))
        }
    }

    /// 以指定建立器构造管理器（`server_host` 固定为 `tunnel.example:8080`）。
    fn manager_with(
        enabled: bool,
        establisher: Arc<dyn TransportEstablisher>,
    ) -> Arc<RemoteManager> {
        RemoteManager::new(RemoteManagerConfig {
            server_host: "tunnel.example:8080".to_owned(),
            self_client_name: "home-nas".to_owned(),
            platform: "linux".to_owned(),
            displays: 1,
            enabled,
            establisher,
            native_resolution: false,
            encode: EncodeOptions::default(),
            share_dir: None,
            download_dir: std::path::PathBuf::from("/tmp/rt-remote-test"),
            approval_policy: ApprovalPolicy::Auto,
            h264_encoder_factory: None,
            h264_decoder_factory: None,
            h265_encoder_factory: None,
            h265_decoder_factory: None,
            prefer_h265: true,
            prefer_444: false,
            audio_source: None,
            audio_sink: None,
            audio_enabled: false,
            audio_allowed: Arc::new(AtomicBool::new(true)),
            punch_migration: false,
        })
    }

    /// 轮询等待条件成立（`prewarm` 在派生任务里跑，需要让出调度）。
    async fn wait_until(mut cond: impl FnMut() -> bool) -> bool {
        for _ in 0..200 {
            if cond() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        cond()
    }

    /// `RemoteCapability` 到达且本端允许被控时，应**提前**登记数据面。
    ///
    /// 回归用例：signal_server 会静默丢弃「目标尚未登记」的中继请求，而控制器的请求往往在被控端登记
    /// 之前就发出（控制器只需一个 RTT，被控端要等用户/桥接接受）。不预登记则会话必现超时。
    #[tokio::test]
    async fn capability_prewarms_data_plane_when_enabled() {
        let spy = Arc::new(SpyEstablisher::default());
        let mgr = manager_with(true, spy.clone());

        mgr.handle_control_message(ControlMessage::RemoteCapability {
            params: Some(params()),
        });

        assert!(
            wait_until(|| !spy.calls().is_empty()).await,
            "允许被控时应预登记数据面"
        );
        assert_eq!(
            spy.calls(),
            vec![("home-nas".to_owned(), "tunnel.example:8080".to_owned())],
            "预登记应带上本端客户端名与补齐后的会合主机"
        );
    }

    /// 未开启「允许被远程控制」时不应登记（默认关闭，不该对外宣告在线）。
    #[tokio::test]
    async fn capability_does_not_prewarm_when_disabled() {
        let spy = Arc::new(SpyEstablisher::default());
        let mgr = manager_with(false, spy.clone());

        mgr.handle_control_message(ControlMessage::RemoteCapability {
            params: Some(params()),
        });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(spy.calls().is_empty(), "未开启被控时不应预登记");
    }

    /// `punch_cookie` 必须是**会话一次性 token** 派生的打洞标识——控制器与被控端两条路径都要在
    /// `EstablishRequest` 里带上它，否则打洞会话无法建立（`PunchHole` 协议本身不带任何会话标识，
    /// 两端只能各自从 token 算出同一个值来对上会话）。
    #[tokio::test]
    async fn establish_request_carries_punch_cookie_from_session_token() {
        let cap = Arc::new(CaptureEstablisher::default());
        let mgr = manager_with(true, cap.clone());

        // 控制器路径：capability → grant(token = "t1") → accepted。
        mgr.handle_control_message(ControlMessage::RemoteCapability {
            params: Some(params()),
        });
        mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
            session_id: "s-ctl".to_owned(),
            token: "t1".to_owned(),
            target_client: "987654321".to_owned(),
            target_platform: "linux".to_owned(),
            params: params(),
        });
        mgr.handle_control_message(ControlMessage::RemoteSessionResponse {
            session_id: "s-ctl".to_owned(),
            accepted: true,
            reason: None,
        });
        assert!(
            wait_until(|| !cap.cookies().is_empty()).await,
            "控制器应发起建立并带上 punch_cookie"
        );
        assert!(
            wait_until(|| mgr.snapshot().active.is_none()).await,
            "控制器会话应先收尾，被控端才不会被「已有进行中的会话」拒掉"
        );

        // 被控端路径：装平台 → RemoteSessionIncoming(token = "t2")（Auto 策略直接接受）。
        mgr.install_platform(
            Arc::new(crate::controlled::EmptyScreenSource),
            Arc::new(crate::controlled::NullInputSink),
        );
        mgr.handle_control_message(ControlMessage::RemoteSessionIncoming {
            session_id: "s-ctl2".to_owned(),
            token: "t2".to_owned(),
            from_name: "peer".to_owned(),
            mode: RemoteMode::Control,
        });
        assert!(
            wait_until(|| cap.cookies().len() >= 2).await,
            "被控端也应发起建立并带上 punch_cookie，实得 {:?}",
            cap.cookies()
        );

        let cookies = cap.cookies();
        assert!(
            cookies.contains(&crate::punch::conn_id_from_token("t1").to_be_bytes()),
            "控制器侧 cookie 应由 token t1 派生，实得 {cookies:?}"
        );
        assert!(
            cookies.contains(&crate::punch::conn_id_from_token("t2").to_be_bytes()),
            "被控端侧 cookie 应由 token t2 派生，实得 {cookies:?}"
        );
    }

    /// 先收到能力、后打开开关：打开时应补登记（托盘/UI 切换路径）。
    #[tokio::test]
    async fn enabling_after_capability_prewarms() {
        let spy = Arc::new(SpyEstablisher::default());
        let mgr = manager_with(false, spy.clone());

        mgr.handle_control_message(ControlMessage::RemoteCapability {
            params: Some(params()),
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(spy.calls().is_empty(), "关闭状态不应预登记");

        mgr.set_enabled(true);
        assert!(
            wait_until(|| !spy.calls().is_empty()).await,
            "打开开关应补一次预登记"
        );
        assert_eq!(spy.calls().len(), 1, "只应登记一次");
    }

    /// 记录调用的假 FrameSink。
    #[derive(Default)]
    struct RecordingSink;

    impl FrameSink for RecordingSink {
        fn on_displays(&self, _displays: Vec<DisplayInfo>) {}
        fn on_frame(&self, _frame: DecodedFrame) {}
        fn on_closed(&self, _reason: String) {}
    }

    fn manager(enabled: bool) -> Arc<RemoteManager> {
        RemoteManager::new(RemoteManagerConfig {
            server_host: "tunnel.example:8080".to_owned(),
            self_client_name: "home-nas".to_owned(),
            platform: "linux".to_owned(),
            displays: 1,
            enabled,
            establisher: Arc::new(NeverEstablisher),
            native_resolution: false,
            encode: EncodeOptions::default(),
            share_dir: None,
            download_dir: std::path::PathBuf::from("/tmp/rt-remote-test"),
            approval_policy: ApprovalPolicy::Auto,
            h264_encoder_factory: None,
            h264_decoder_factory: None,
            h265_encoder_factory: None,
            h265_decoder_factory: None,
            prefer_h265: true,
            prefer_444: false,
            audio_source: None,
            audio_sink: None,
            audio_enabled: false,
            audio_allowed: Arc::new(AtomicBool::new(true)),
            punch_migration: false,
        })
    }

    fn params() -> RemoteParams {
        RemoteParams {
            rendezvous_host: String::new(),
            rendezvous_port: 21116,
            relay_port: 21117,
            relay_server: String::new(),
            always_use_relay: false,
        }
    }

    #[test]
    fn capability_triggers_announce_with_expected_fields() {
        let mgr = manager(true);
        let (tx, mut rx) = mpsc::channel(8);
        mgr.attach(tx);

        let consumed = mgr.handle_control_message(ControlMessage::RemoteCapability {
            params: Some(params()),
        });
        assert!(consumed, "远程变体应被消费");

        let sent = rx.try_recv().expect("应回发 RemoteAnnounce");
        match sent {
            ControlMessage::RemoteAnnounce {
                enabled,
                platform,
                displays,
            } => {
                assert!(enabled, "enabled 应来自初始配置");
                assert_eq!(platform, "linux");
                assert_eq!(displays, 1);
            }
            other => panic!("应为 RemoteAnnounce，实得 {other:?}"),
        }

        // capability 应写入 UI 状态，rendezvous_host 用本机 server 补齐。
        let snap = mgr.snapshot();
        assert!(snap.capability);
        assert_eq!(
            mgr.current_params().unwrap().rendezvous_host,
            "tunnel.example:8080"
        );
    }

    #[test]
    fn non_remote_messages_are_not_consumed() {
        let mgr = manager(true);
        // 明确的非远程消息返回 false（交给调用方的兜底分支）。
        assert!(
            !mgr.handle_control_message(ControlMessage::ClientMappingSummary {
                summary: rust_tunnel_common::protocol::MappingSummary {
                    connected_at: None,
                    active_tunnels: 0,
                    rtt_ms: None,
                    rules: Vec::new(),
                    truncated: false,
                },
            })
        );
    }

    #[tokio::test]
    async fn all_nine_remote_variants_are_consumed() {
        let mgr = manager(true);
        let variants = vec![
            ControlMessage::RemoteCapability { params: None },
            ControlMessage::RemoteAnnounce {
                enabled: false,
                platform: "linux".into(),
                displays: 0,
            },
            ControlMessage::RemotePeerListRequest,
            ControlMessage::RemotePeerList { peers: vec![] },
            ControlMessage::RemoteConnectRequest {
                target_client: "peer".into(),
                mode: RemoteMode::Control,
            },
            ControlMessage::RemoteConnectGrant {
                session_id: "s".into(),
                token: "t".into(),
                target_client: "1".into(),
                target_platform: "linux".into(),
                params: params(),
            },
            ControlMessage::RemoteSessionIncoming {
                session_id: "s".into(),
                token: "t".into(),
                from_name: "peer".into(),
                mode: RemoteMode::Control,
            },
            ControlMessage::RemoteSessionResponse {
                session_id: "s".into(),
                accepted: true,
                reason: None,
            },
            ControlMessage::RemoteSessionEnd {
                session_id: "s".into(),
                reason: "x".into(),
            },
        ];
        for msg in variants {
            assert!(
                mgr.handle_control_message(msg.clone()),
                "变体应被消费: {msg:?}"
            );
        }
    }

    #[test]
    fn set_enabled_announces_and_updates_state() {
        let mgr = manager(false);
        let (tx, mut rx) = mpsc::channel(8);
        mgr.attach(tx);
        mgr.handle_control_message(ControlMessage::RemoteCapability {
            params: Some(params()),
        });
        let _ = rx.try_recv(); // 丢弃 capability 触发的 announce

        mgr.set_enabled(true);
        assert!(mgr.snapshot().enabled);
        match rx.try_recv().expect("set_enabled 应上报") {
            ControlMessage::RemoteAnnounce { enabled, .. } => assert!(enabled),
            other => panic!("应为 RemoteAnnounce，实得 {other:?}"),
        }
    }

    /// 控制器会话的 `peer_name` 应是**展示名**，不是数字 ID。
    #[tokio::test]
    async fn grant_resolves_peer_display_name_from_list() {
        let mgr = manager(true);
        mgr.handle_control_message(ControlMessage::RemoteCapability {
            params: Some(params()),
        });
        mgr.handle_control_message(ControlMessage::RemotePeerList {
            peers: vec![RemotePeerInfo {
                client_name: "office-pc".into(),
                display_name: "Office PC".into(),
                platform: "windows".into(),
                displays: 2,
            }],
        });
        mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
            session_id: "s1".into(),
            token: "t1".into(),
            target_client: "office-pc".into(),
            target_platform: "windows".into(),
            params: params(),
        });

        let active = mgr.snapshot().active.expect("应进入控制器会话");
        assert_eq!(active.peer_name, "Office PC", "应显示对端展示名");
    }

    /// 列表里查不到（对端刚离线）时回落到客户端名，而不是留空。
    #[tokio::test]
    async fn grant_falls_back_to_client_name_when_peer_unknown() {
        let mgr = manager(true);
        mgr.handle_control_message(ControlMessage::RemoteCapability {
            params: Some(params()),
        });
        mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
            session_id: "s1".into(),
            token: "t1".into(),
            target_client: "987654321".into(),
            target_platform: "windows".into(),
            params: params(),
        });

        let active = mgr.snapshot().active.expect("应进入控制器会话");
        assert_eq!(active.peer_name, "987654321");
    }

    #[test]
    fn peer_list_updates_state() {
        let mgr = manager(true);
        mgr.handle_control_message(ControlMessage::RemotePeerList {
            peers: vec![RemotePeerInfo {
                client_name: "peer-a".into(),
                display_name: "Peer A".into(),
                platform: "macos".into(),
                displays: 2,
            }],
        });
        let peers = mgr.snapshot().peers;
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].client_name, "peer-a");
    }

    #[test]
    fn request_connect_without_capability_sets_error() {
        let mgr = manager(true);
        let (tx, mut rx) = mpsc::channel(8);
        mgr.attach(tx);
        mgr.request_connect("peer-a", RemoteMode::Control);
        assert!(mgr.snapshot().last_error.is_some(), "无能力时应记错误");
        assert!(rx.try_recv().is_err(), "不应发出连接请求");
    }

    #[test]
    fn incoming_while_disabled_is_rejected() {
        let mgr = manager(false);
        let (tx, mut rx) = mpsc::channel(8);
        mgr.attach(tx);
        mgr.handle_control_message(ControlMessage::RemoteSessionIncoming {
            session_id: "s1".into(),
            token: "t".into(),
            from_name: "peer".into(),
            mode: RemoteMode::Control,
        });
        match rx.try_recv().expect("应回一条拒绝") {
            ControlMessage::RemoteSessionResponse {
                accepted, reason, ..
            } => {
                assert!(!accepted);
                assert!(reason.is_some());
            }
            other => panic!("应为 RemoteSessionResponse，实得 {other:?}"),
        }
    }

    #[test]
    fn incoming_without_platform_is_rejected() {
        let mgr = manager(true);
        let (tx, mut rx) = mpsc::channel(8);
        mgr.attach(tx);
        mgr.handle_control_message(ControlMessage::RemoteSessionIncoming {
            session_id: "s1".into(),
            token: "t".into(),
            from_name: "peer".into(),
            mode: RemoteMode::Control,
        });
        match rx.try_recv().expect("应回一条拒绝") {
            ControlMessage::RemoteSessionResponse { accepted, .. } => assert!(!accepted),
            other => panic!("应为 RemoteSessionResponse，实得 {other:?}"),
        }
    }

    /// 只读模式（macOS 登录窗口）只接受「仅观看」：完全控制/文件传输在
    /// `RemoteSessionIncoming` 阶段就被明确拒绝，而不是让控制器拿到会话后输入全落空。
    #[test]
    fn read_only_accepts_view_only_and_rejects_control_and_file_transfer() {
        let mgr = manager(true);
        mgr.set_read_only(true);
        let (tx, mut rx) = mpsc::channel(8);
        mgr.attach(tx);
        for mode in [RemoteMode::Control, RemoteMode::FileTransfer] {
            mgr.handle_control_message(ControlMessage::RemoteSessionIncoming {
                session_id: "s1".into(),
                token: "t".into(),
                from_name: "peer".into(),
                mode,
            });
            match rx.try_recv().expect("只读模式下应拒绝") {
                ControlMessage::RemoteSessionResponse {
                    accepted,
                    reason: Some(reason),
                    ..
                } => {
                    assert!(!accepted);
                    assert!(reason.contains("只读"), "拒绝原因应说明只读：{reason}");
                }
                other => panic!("应为带原因的拒绝，实得 {other:?}"),
            }
        }
        // ViewOnly 不被只读策略拦下；这里没有安装平台实现，落到「缺少屏幕/输入实现」。
        mgr.handle_control_message(ControlMessage::RemoteSessionIncoming {
            session_id: "s1".into(),
            token: "t".into(),
            from_name: "peer".into(),
            mode: RemoteMode::ViewOnly,
        });
        match rx.try_recv().expect("无平台实现仍应拒绝") {
            ControlMessage::RemoteSessionResponse {
                accepted,
                reason: Some(reason),
                ..
            } => {
                assert!(!accepted);
                assert!(
                    !reason.contains("只读"),
                    "ViewOnly 不应被只读策略拒绝：{reason}"
                );
            }
            other => panic!("应为带原因的拒绝，实得 {other:?}"),
        }
    }

    #[test]
    fn on_disconnected_clears_connection_state() {
        let mgr = manager(true);
        let (tx, _rx) = mpsc::channel(8);
        mgr.attach(tx);
        assert!(mgr.snapshot().connected);
        mgr.on_disconnected();
        assert!(!mgr.snapshot().connected);
        assert!(mgr.snapshot().active.is_none());
    }

    #[test]
    fn frame_sink_default_is_installed() {
        let mgr = manager(true);
        // 未安装 sink 时不应 panic（走 NullFrameSink）。
        let _ = mgr.frame_sink_arc();
        mgr.install_frame_sink(Arc::new(RecordingSink));
    }

    // ── 加固用例 ───────────────────────────────────────────────────────

    /// `establish` 永久挂起的建立器，模拟 DNS 慢 / 连接挂住 / 信令卡死。
    #[derive(Clone)]
    struct HangingEstablisher {
        /// 是否已进入 `establish`（测试据此确认建立阶段已开始，再触发取消/超时）。
        entered: Arc<std::sync::atomic::AtomicBool>,
    }

    impl HangingEstablisher {
        fn new() -> Self {
            Self {
                entered: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }
        }
    }

    #[async_trait]
    impl TransportEstablisher for HangingEstablisher {
        async fn establish(
            &self,
            _request: EstablishRequest,
            _role: Role,
        ) -> RemoteResult<EstablishedStream> {
            self.entered
                .store(true, std::sync::atomic::Ordering::SeqCst);
            // 永不返回：只有取消或超时才能让这个 future 结束。
            std::future::pending::<RemoteResult<EstablishedStream>>().await
        }
    }

    /// 把控制器会话推进到「正在建立数据面」（capability → grant → accepted）。
    fn drive_controller_to_establish(mgr: &Arc<RemoteManager>) {
        mgr.handle_control_message(ControlMessage::RemoteCapability {
            params: Some(params()),
        });
        mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
            session_id: "s1".to_owned(),
            token: "t1".to_owned(),
            target_client: "987654321".to_owned(),
            target_platform: "linux".to_owned(),
            params: params(),
        });
        mgr.handle_control_message(ControlMessage::RemoteSessionResponse {
            session_id: "s1".to_owned(),
            accepted: true,
            reason: None,
        });
    }

    /// 建立阶段必须**可取消**：`establish` 挂起时点「中断」应立即结束任务并清空 active，
    /// 而不是永久停在「连接中」（旧实现把取消令牌漏给了建立阶段）。
    #[tokio::test]
    async fn establish_is_cancellable() {
        let est = Arc::new(HangingEstablisher::new());
        let mgr = manager_with(true, est.clone());
        drive_controller_to_establish(&mgr);
        assert!(
            wait_until(|| est.entered.load(std::sync::atomic::Ordering::SeqCst)).await,
            "应进入建立阶段（establish 已被调用）"
        );

        // 只取消令牌（不调 abort_active），以验证会话任务自身对取消敏感并完成收尾。
        let cancel = mgr
            .lock_inner()
            .session("s1")
            .expect("应处于控制器会话")
            .handle
            .cancel
            .clone();
        cancel.cancel();

        assert!(
            wait_until(|| mgr.snapshot().active.is_none()).await,
            "取消后应清空 active，UI 回到无会话"
        );
        assert!(
            mgr.snapshot().last_error.is_some(),
            "取消应记为一次会话失败"
        );
    }

    /// 建立阶段必须有**超时兜底**：即使无人取消，挂起的 `establish` 也应在超时后收尾。
    #[tokio::test]
    async fn establish_times_out_and_cleans_up() {
        let est = Arc::new(HangingEstablisher::new());
        let mgr = manager_with(true, est.clone());
        mgr.set_establish_timeout(Duration::from_millis(80));
        drive_controller_to_establish(&mgr);
        assert!(
            wait_until(|| est.entered.load(std::sync::atomic::Ordering::SeqCst)).await,
            "应进入建立阶段"
        );

        assert!(
            wait_until(|| mgr.snapshot().active.is_none()).await,
            "超时后应清空 active，不留悬挂会话"
        );
        assert!(
            mgr.snapshot().last_error.is_some(),
            "超时应记为一次会话失败"
        );
    }

    /// 关键生命周期消息**不因控制通道拥塞而丢**：容量 1 的通道先塞满，随后触发的
    /// `accepted:true` 仍会在通道腾出后按序到达。旧实现用 `try_send` 会在此静默丢弃，
    /// 控制器只能白等到 `APPROVAL_WAIT_TIMEOUT`。
    #[tokio::test]
    async fn lifecycle_message_survives_upstream_congestion() {
        let mgr = manager(true);
        let (tx, mut rx) = mpsc::channel(1);
        // 占满容量为 1 的控制通道（模拟隧道/心跳/agent 流量抢占带宽）。
        tx.send(ControlMessage::RemotePeerListRequest)
            .await
            .unwrap();
        mgr.attach(tx);

        // 触发一条关键生命周期消息（控制器侧的 accepted 响应）。
        mgr.send(ControlMessage::RemoteSessionResponse {
            session_id: "s1".to_owned(),
            accepted: true,
            reason: None,
        });

        // 开始 drain：占位消息先出来，随后那条 accepted 必须到达（保序、未丢）。
        match rx.recv().await.unwrap() {
            ControlMessage::RemotePeerListRequest => {}
            other => panic!("首条应为占位消息，实得 {other:?}"),
        }
        let arrived = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("关键生命周期消息不能因拥塞被丢弃")
            .unwrap();
        match arrived {
            ControlMessage::RemoteSessionResponse {
                accepted,
                session_id,
                ..
            } => {
                assert!(accepted, "应收到 accepted:true");
                assert_eq!(session_id, "s1");
            }
            other => panic!("应为 accepted 响应，实得 {other:?}"),
        }
    }

    /// 关闭「允许被远程控制」**不得**中断本机作为**控制方**的会话，也不得动它的待确认授权。
    #[tokio::test]
    async fn disabling_does_not_abort_controller_session() {
        let mgr = manager(true);
        mgr.handle_control_message(ControlMessage::RemoteCapability {
            params: Some(params()),
        });
        mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
            session_id: "s-control".to_owned(),
            token: "t".to_owned(),
            target_client: "987654321".to_owned(),
            target_platform: "linux".to_owned(),
            params: params(),
        });
        assert_eq!(
            mgr.snapshot().active.as_ref().map(|a| a.role),
            Some(SessionRole::Controller)
        );

        mgr.set_enabled(false);

        assert!(!mgr.snapshot().enabled, "开关应已关闭");
        assert_eq!(
            mgr.snapshot().active.as_ref().map(|a| a.role),
            Some(SessionRole::Controller),
            "关闭被控开关不得中断本机作为控制方的会话"
        );
        assert!(
            mgr.lock_inner()
                .pending_grants
                .iter()
                .any(|g| g.session_id == "s-control"),
            "也不得清掉控制器会话的待确认授权"
        );
    }

    /// 关闭开关应中断本机作为**被控端**的会话（与上一条形成对照）。
    #[tokio::test]
    async fn disabling_aborts_controlled_session() {
        let mgr = manager(true);
        // 安装空平台实现，让被控端路径可用。
        mgr.install_platform(
            Arc::new(crate::controlled::EmptyScreenSource),
            Arc::new(crate::controlled::NullInputSink),
        );
        mgr.handle_control_message(ControlMessage::RemoteCapability {
            params: Some(params()),
        });
        // 策略为 Auto + 已装平台：直接接受，进入被控 active（未 attach，不会真发消息）。
        mgr.handle_control_message(ControlMessage::RemoteSessionIncoming {
            session_id: "s-ctl".to_owned(),
            token: "t".to_owned(),
            from_name: "peer".to_owned(),
            mode: RemoteMode::Control,
        });
        assert_eq!(
            mgr.snapshot().active.as_ref().map(|a| a.role),
            Some(SessionRole::Controlled),
            "应进入被控会话"
        );

        mgr.set_enabled(false);

        assert!(mgr.snapshot().active.is_none(), "关闭开关应中断被控会话");
    }

    /// 空 `session_id` 的拒绝也必须清掉 active：它会把 `pending_grant` 清空，使兜底的
    /// `on_wait_timeout` 失效；若在这里直接 `return`，UI 将永久停在 `Negotiating`。
    #[tokio::test]
    async fn empty_sid_rejection_clears_active() {
        let mgr = manager(true);
        mgr.handle_control_message(ControlMessage::RemoteCapability {
            params: Some(params()),
        });
        // 请求 A 先拿到授权。
        mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
            session_id: "s-a".to_owned(),
            token: "t".to_owned(),
            target_client: "987654321".to_owned(),
            target_platform: "linux".to_owned(),
            params: params(),
        });
        // 请求 B 到来：多开后两条并存（不再取代 A），焦点落在最新的 B。
        mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
            session_id: "s-b".to_owned(),
            token: "t".to_owned(),
            target_client: "987654321".to_owned(),
            target_platform: "linux".to_owned(),
            params: params(),
        });
        assert_eq!(
            mgr.snapshot()
                .active
                .as_ref()
                .map(|a| a.session_id.as_str()),
            Some("s-b")
        );

        // 服务端在会话签发前拒绝（空 sid，如目标离线/未开启被控）：只清**最早一个**未建立的
        // 占位（s-a），后来的 s-b 不受影响。
        mgr.handle_control_message(ControlMessage::RemoteSessionResponse {
            session_id: String::new(),
            accepted: false,
            reason: Some("目标不在线".to_owned()),
        });

        let sids: Vec<String> = mgr
            .snapshot()
            .sessions
            .iter()
            .map(|s| s.session_id.clone())
            .collect();
        assert_eq!(
            sids,
            vec!["s-b".to_owned()],
            "空 sid 拒绝应只清最早的占位 s-a"
        );
        assert_eq!(
            mgr.snapshot()
                .active
                .as_ref()
                .map(|a| a.session_id.as_str()),
            Some("s-b"),
            "s-b 应保留且仍是焦点"
        );
        assert_eq!(
            mgr.snapshot().last_error.as_deref(),
            Some("目标不在线"),
            "应记录拒绝原因"
        );
        {
            let inner = mgr.lock_inner();
            assert!(
                inner.pending_grants.iter().all(|g| g.session_id != "s-a"),
                "s-a 的授权应被清掉"
            );
            assert!(
                inner.pending_grants.iter().any(|g| g.session_id == "s-b"),
                "s-b 的授权不得被误伤"
            );
        }

        // 单会话场景（唯一占位）：空 sid 拒绝后会话清空、不留 Negotiating（与旧行为等价）。
        let mgr = manager(true);
        mgr.handle_control_message(ControlMessage::RemoteCapability {
            params: Some(params()),
        });
        mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
            session_id: "s-only".to_owned(),
            token: "t".to_owned(),
            target_client: "987654321".to_owned(),
            target_platform: "linux".to_owned(),
            params: params(),
        });
        mgr.handle_control_message(ControlMessage::RemoteSessionResponse {
            session_id: String::new(),
            accepted: false,
            reason: Some("目标不在线".to_owned()),
        });
        assert!(
            mgr.snapshot().active.is_none(),
            "空 sid 拒绝后不得把 active 留在 Negotiating"
        );
        assert_eq!(mgr.snapshot().sessions.len(), 0, "单会话占位清掉后应无会话");
        assert_eq!(
            mgr.snapshot().last_error.as_deref(),
            Some("目标不在线"),
            "应记录拒绝原因"
        );
    }

    /// 空 `session_id` 的拒绝只该清「尚未建立」的占位协商，**不得**掐断已建立的会话。
    ///
    /// 回归用例：控制器在一条会话正跑着时又去点另一个离线对端，服务端在签发会话之前就拒绝
    /// （`session_id` 为空）。`conclude_session(None, _)` 的 `None` 语义是「当前任意会话」，于是
    /// 会把那条**已建立**的会话一并中断，还把「对端离线」写成它的失败原因——用户看到的是
    /// 「好好的会话被人点没了」。
    #[tokio::test]
    async fn empty_sid_denial_keeps_established_session() {
        for role in [SessionRole::Controller, SessionRole::Controlled] {
            let mgr = manager(true);
            // 直接摆出「已建立」状态（真实路径由 `mark_active` 置位，这里不必跑真实会话）。
            let cancel = mgr.seed_session("s1", role, true);

            mgr.handle_control_message(ControlMessage::RemoteSessionResponse {
                session_id: String::new(),
                accepted: false,
                reason: Some("对端离线".to_owned()),
            });

            let snap = mgr.snapshot();
            assert!(
                snap.active.is_some(),
                "{role:?} 已建立的会话不得被空 sid 拒绝掐断"
            );
            assert_eq!(
                snap.active.expect("应保留会话").session_id,
                "s1",
                "{role:?} 应保留原会话"
            );
            assert_eq!(
                snap.last_error.as_deref(),
                Some("对端离线"),
                "用户仍应看到拒绝原因"
            );
            assert!(!cancel.is_cancelled(), "{role:?} 的中断信号不得被触发");
        }
    }

    /// 乱序防御（被控端确认先于授权到达）：确认按 sid 暂存，授权后到时立即消费并建立，
    /// 不得退化成空等 `approval_wait_timeout`（60s）。
    #[tokio::test]
    async fn early_accept_survives_grant_start() {
        let mgr = manager(true);
        mgr.handle_control_message(ControlMessage::RemoteCapability {
            params: Some(params()),
        });
        // 确认先到（授权还没来）→ 按 sid 暂存。
        mgr.handle_control_message(ControlMessage::RemoteSessionResponse {
            session_id: "s3".into(),
            accepted: true,
            reason: None,
        });
        assert!(
            mgr.lock_inner().early_accepts.iter().any(|s| s == "s3"),
            "确认应先被暂存"
        );

        // 授权后到 → 必须立即建立（授权当场被消费），而不是重新武装等待。
        mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
            session_id: "s3".into(),
            token: "t3".into(),
            target_client: "987654321".into(),
            target_platform: "linux".into(),
            params: params(),
        });

        assert!(
            mgr.lock_inner().pending_grants.is_empty(),
            "确认已到，授权应被立即消费（修复前会退化成 arm_wait_timeout 空等 60s）"
        );
        assert!(
            mgr.lock_inner().early_accepts.is_empty(),
            "暂存应被消费掉，不留残留"
        );
    }

    /// `finish_session` 按输入定 `deliberate`：`Ok(deliberate:true)` → `true`（主动结束）；
    /// `Ok(deliberate:false)` 与 `Err(_)` → `false`（连接是断的/失败的）。`false` 是断线自动
    /// 重连的唯一判据，判错会让「用户主动挂断」被当成断线而自动重连回来。
    #[tokio::test]
    async fn finish_session_records_end_and_deliberate_flag() {
        let cases = [
            (
                Ok(SessionEnd {
                    reason: "用户中断".to_owned(),
                    deliberate: true,
                }),
                true,
            ),
            (
                Ok(SessionEnd {
                    reason: "对端已关闭连接".to_owned(),
                    deliberate: false,
                }),
                false,
            ),
            (Err(RemoteError::Signaling("boom".to_owned())), false),
        ];
        for (input, expected_deliberate) in cases {
            let mgr = manager(true);
            // 摆出一个已建立的会话槽位；会话级读数现在存在槽位的 `SessionReadings` 里。
            let _cancel = mgr.seed_session("s1", SessionRole::Controller, true);
            mgr.apply_readings("s1", |r| {
                r.latency_ms = Some(42);
                r.transport = Some(TransportPath::Relay);
                // 阶段 3 的编解码读数同样是**会话级**的，必须一起清（曾经漏掉，旧值跨会话残留）。
                r.encode_ms = Some(8);
                r.encode_capture_us = Some(5000);
                r.encode_skipped = Some(7);
                r.encode_fps = Some(12);
                r.encode_kbps = Some(4000);
                r.encode_keyframes = Some(1);
                r.encode_idr_kbps = Some(300);
                r.encode_p_kbps = Some(3700);
                r.encode_changed_permille = Some(30);
                r.decode_ms = Some(11);
                r.recv_kbps = Some(3800);
                r.decode_frames = Some(55);
                r.decode_packets = Some(400);
                r.decode_dropped = Some(3);
                // v8 新增的会话级读数同样必须被清（否则角标会显示上一场的「对端平台/编码器」）。
                r.codec = Some(crate::session::CodecId::H264);
                r.encode_dims = Some((1920, 1080));
                r.decode_backend = Some("MF DXVA".to_owned());
                r.decode_adapter = Some("NVIDIA".to_owned());
                r.decode_hardware = Some(true);
                r.host = Some(crate::session::HostStats::default());
                r.transport_stats = Some(crate::stats::TransportStats::default());
                r.e2e_ms = Some(42);
                r.jitter_ms = Some(3);
                r.decode_backlog = Some(2);
                r.clock_offset_us = Some(1234);
            });

            mgr.finish_session("s1", input);

            let snap = mgr.snapshot();
            assert!(snap.active.is_none(), "会话应被清空");
            assert!(snap.sessions.is_empty(), "会话摘要列表应清空");
            assert_eq!(snap.latency_ms, None, "延迟读数应清零");
            assert_eq!(snap.transport, None, "路径应清零");
            assert_eq!(snap.encode_ms, None, "编码耗时读数应清零");
            assert_eq!(snap.encode_capture_us, None, "采集耗时读数应清零");
            assert_eq!(snap.encode_skipped, None, "跳过帧数读数应清零");
            assert_eq!(snap.encode_fps, None, "编码帧率读数应清零");
            assert_eq!(snap.encode_kbps, None, "编码码率读数应清零");
            assert_eq!(snap.encode_keyframes, None, "关键帧数读数应清零");
            assert_eq!(snap.encode_idr_kbps, None, "关键帧码率读数应清零");
            assert_eq!(snap.encode_p_kbps, None, "普通帧码率读数应清零");
            assert_eq!(snap.encode_changed_permille, None, "变化面积读数应清零");
            assert_eq!(snap.decode_ms, None, "解码耗时读数应清零");
            assert_eq!(snap.recv_kbps, None, "收码率读数应清零");
            assert_eq!(snap.decode_frames, None, "解码帧数读数应清零");
            assert_eq!(snap.decode_packets, None, "收包数读数应清零");
            assert_eq!(snap.decode_dropped, None, "丢包数读数应清零");
            assert_eq!(snap.codec, None, "codec 读数应清零");
            assert_eq!(snap.encode_dims, None, "编码尺寸读数应清零");
            assert_eq!(snap.decode_backend, None, "解码后端读数应清零");
            assert_eq!(snap.decode_adapter, None, "解码适配器读数应清零");
            assert_eq!(snap.decode_hardware, None, "硬件解码标志应清零");
            assert_eq!(snap.host, None, "对端遥测应清零");
            assert_eq!(snap.transport_stats, None, "可靠层读数应清零");
            assert_eq!(snap.e2e_ms, None, "端到端读数应清零");
            assert_eq!(snap.jitter_ms, None, "抖动读数应清零");
            assert_eq!(snap.decode_backlog, None, "解码积压应清零");
            assert_eq!(snap.clock_offset_us, None, "时钟偏差应清零");
            let (sid, end) = snap.session_end.expect("应写入 session_end");
            assert_eq!(sid, "s1");
            assert_eq!(
                end.deliberate, expected_deliberate,
                "deliberate 判定错误：{end:?}"
            );
        }
    }

    // ── 多开（多会话）用例 ─────────────────────────────────────────────

    /// 注入一次控制器授权（`RemoteConnectGrant`）。
    fn grant_controller(mgr: &Arc<RemoteManager>, session_id: &str, target: &str) {
        mgr.handle_control_message(ControlMessage::RemoteConnectGrant {
            session_id: session_id.to_owned(),
            token: format!("tok-{session_id}"),
            target_client: target.to_owned(),
            target_platform: "linux".to_owned(),
            params: params(),
        });
    }

    /// ① 两个控制器会话并发存在且互不干扰：统计事件按 sid 写进各自槽位，摘要/投影各归各的。
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "用例要一次性覆盖槽位隔离、投影、摘要与错位事件防御，拆开反而看不出全貌"
    )]
    async fn two_controller_sessions_coexist_with_isolated_readings() {
        let mgr = manager(true);
        mgr.handle_control_message(ControlMessage::RemoteCapability {
            params: Some(params()),
        });
        grant_controller(&mgr, "s-a", "peer-a");
        grant_controller(&mgr, "s-b", "peer-b");

        let snap = mgr.snapshot();
        assert_eq!(snap.sessions.len(), 2, "两个控制器会话应并存");
        assert_eq!(snap.sessions[0].session_id, "s-a");
        assert_eq!(snap.sessions[1].session_id, "s-b");
        assert!(!snap.sessions[0].focused, "a 不应是焦点");
        assert!(snap.sessions[1].focused, "最新受理的 b 应为焦点");
        assert_eq!(
            snap.active.as_ref().map(|a| a.session_id.as_str()),
            Some("s-b")
        );
        assert_eq!(snap.sessions[0].peer_client, "peer-a");
        assert_eq!(snap.sessions[1].peer_client, "peer-b");

        // 统计事件按会话写进各自槽位。
        apply_session_stats(&mgr, "s-a", SessionStats::Rtt(Duration::from_millis(120)));
        apply_session_stats(&mgr, "s-b", SessionStats::Rtt(Duration::from_millis(40)));
        apply_session_stats(
            &mgr,
            "s-a",
            SessionStats::TransportPath {
                session_id: "s-a".to_owned(),
                path: TransportPath::Relay,
            },
        );
        apply_session_stats(
            &mgr,
            "s-b",
            SessionStats::TransportPath {
                session_id: "s-b".to_owned(),
                path: TransportPath::Direct,
            },
        );
        // 事件自带的 sid 与泵绑定 sid 不一致时不得写入（迟到/错位事件防御）。
        apply_session_stats(
            &mgr,
            "s-b",
            SessionStats::TransportPath {
                session_id: "s-a".to_owned(),
                path: TransportPath::Punch,
            },
        );

        let snap_b = mgr.snapshot();
        assert_eq!(snap_b.latency_ms, Some(40), "焦点 b 应投影 b 的延迟");
        assert_eq!(snap_b.transport, Some(TransportPath::Direct));
        assert_eq!(
            snap_b
                .sessions
                .iter()
                .find(|s| s.session_id == "s-a")
                .and_then(|s| s.latency_ms),
            Some(120),
            "摘要里 a 的延迟应来自 a 的槽位"
        );
        assert_eq!(
            snap_b
                .sessions
                .iter()
                .find(|s| s.session_id == "s-a")
                .and_then(|s| s.transport),
            Some(TransportPath::Relay),
            "摘要里 a 的路径应来自 a 的槽位"
        );

        let snap_a = mgr.snapshot_for("s-a").expect("a 应存在");
        assert_eq!(
            snap_a.latency_ms,
            Some(120),
            "snapshot_for(a) 应取 a 的读数"
        );
        assert_eq!(
            snap_a.transport,
            Some(TransportPath::Relay),
            "错位事件不得覆盖 a 的路径"
        );
        assert_eq!(
            snap_a.active.as_ref().map(|a| a.session_id.as_str()),
            Some("s-a")
        );
        assert!(
            snap_a
                .sessions
                .iter()
                .any(|s| s.session_id == "s-b" && s.focused),
            "focused 标志按真实焦点保留"
        );
        assert!(
            mgr.snapshot_for("nope").is_none(),
            "不存在的会话应返回 None"
        );
        assert_eq!(
            mgr.snapshot()
                .active
                .as_ref()
                .map(|a| a.session_id.as_str()),
            Some("s-b"),
            "snapshot_for 只读，焦点仍是 b"
        );
        {
            let inner = mgr.lock_inner();
            assert_eq!(
                inner
                    .session("s-a")
                    .expect("a 槽位应存在")
                    .readings
                    .latency_ms,
                Some(120)
            );
            assert_eq!(
                inner
                    .session("s-b")
                    .expect("b 槽位应存在")
                    .readings
                    .latency_ms,
                Some(40)
            );
        }
    }

    /// ② focus 切换后 `snapshot()` / `active` 投影到新焦点，`snapshot_for` 各取各的；不存在返回 false。
    #[tokio::test]
    async fn focus_switch_projects_new_focus() {
        let mgr = manager(true);
        grant_controller(&mgr, "s-a", "peer-a");
        grant_controller(&mgr, "s-b", "peer-b");
        apply_session_stats(&mgr, "s-a", SessionStats::Rtt(Duration::from_millis(90)));
        apply_session_stats(&mgr, "s-b", SessionStats::Rtt(Duration::from_millis(30)));

        assert!(mgr.focus_session("s-a"), "切入已存在的会话应成功");
        let snap = mgr.snapshot();
        assert_eq!(
            snap.active.as_ref().map(|a| a.session_id.as_str()),
            Some("s-a")
        );
        assert_eq!(snap.latency_ms, Some(90), "切焦点后读数应投影到新焦点");
        assert_eq!(mgr.focused_session().as_deref(), Some("s-a"));
        let a = snap
            .sessions
            .iter()
            .find(|s| s.session_id == "s-a")
            .expect("摘要应含 a");
        let b = snap
            .sessions
            .iter()
            .find(|s| s.session_id == "s-b")
            .expect("摘要应含 b");
        assert!(a.focused && !b.focused, "摘要 focused 标记应同步");

        assert!(
            mgr.focus_session("s-a"),
            "已在焦点的会话仍返回 true（幂等）"
        );
        assert!(!mgr.focus_session("missing"), "不存在的会话返回 false");
        assert_eq!(
            mgr.focused_session().as_deref(),
            Some("s-a"),
            "失败的切换不改变焦点"
        );

        // snapshot_for(b) 给出 b 自己的读数与 active 信息，但 focused 标记仍是真实焦点 a。
        let sb = mgr.snapshot_for("s-b").expect("b 应存在");
        assert_eq!(
            sb.active.as_ref().map(|a| a.session_id.as_str()),
            Some("s-b")
        );
        assert_eq!(sb.latency_ms, Some(30));
        assert!(sb
            .sessions
            .iter()
            .any(|s| s.session_id == "s-a" && s.focused));
        assert!(sb
            .sessions
            .iter()
            .any(|s| s.session_id == "s-b" && !s.focused));
        assert_eq!(
            mgr.snapshot()
                .active
                .as_ref()
                .map(|a| a.session_id.as_str()),
            Some("s-a"),
            "snapshot_for 不改焦点"
        );
    }

    /// ③ `abort_session(a)` 只结束 a：b 不受影响并接管焦点；会话句柄随状态同步。
    #[tokio::test]
    async fn abort_session_only_ends_that_session() {
        let mgr = manager(true);
        let (tx, mut rx) = mpsc::channel(16);
        mgr.attach(tx);
        grant_controller(&mgr, "s-a", "peer-a");
        grant_controller(&mgr, "s-b", "peer-b");

        let handle_a = mgr.session_handle("s-a");
        assert_eq!(handle_a.id(), "s-a");
        assert!(handle_a.is_alive());
        assert!(handle_a.snapshot().active.is_some());

        assert_eq!(
            mgr.snapshot()
                .active
                .as_ref()
                .map(|a| a.session_id.as_str()),
            Some("s-b")
        );
        mgr.abort_session("s-a");

        // 只发了 a 的 RemoteSessionEnd。
        let mut ended = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let ControlMessage::RemoteSessionEnd { session_id, reason } = msg {
                ended.push((session_id, reason));
            }
        }
        assert_eq!(ended, vec![("s-a".to_owned(), "用户中断".to_owned())]);

        let snap = mgr.snapshot();
        assert_eq!(snap.sessions.len(), 1, "只应剩 b");
        assert_eq!(snap.sessions[0].session_id, "s-b");
        assert!(snap.sessions[0].focused);
        assert_eq!(
            snap.active.as_ref().map(|a| a.session_id.as_str()),
            Some("s-b"),
            "b 不受影响且成为焦点"
        );
        assert!(!handle_a.is_alive(), "a 的句柄应报告不再存活");
        assert!(mgr.session_handle("s-b").is_alive());
        assert!(mgr.snapshot_for("s-a").is_none());
        {
            let inner = mgr.lock_inner();
            assert!(
                inner.pending_grants.iter().all(|g| g.session_id != "s-a"),
                "a 的待确认授权应一并清掉"
            );
            assert!(
                inner.pending_grants.iter().any(|g| g.session_id == "s-b"),
                "b 的待确认授权不得被误伤"
            );
        }
        // 幂等：重复中止不 panic、不影响 b。
        mgr.abort_session("s-a");
        assert_eq!(mgr.snapshot().sessions.len(), 1);
        assert!(mgr.session_handle("s-b").is_alive());
    }

    /// ④ request_connect 可并发多次：各 grant 按 target_client 取各自最早一条请求的 mode。
    #[tokio::test]
    async fn request_connect_matches_each_grant_by_target_fifo() {
        let mgr = manager(true);
        mgr.handle_control_message(ControlMessage::RemoteCapability {
            params: Some(params()),
        });
        let (tx, mut rx) = mpsc::channel(32);
        mgr.attach(tx);
        let _ = rx.try_recv(); // attach 的 announce

        mgr.request_connect("peer-a", RemoteMode::ViewOnly);
        mgr.request_connect("peer-b", RemoteMode::FileTransfer);
        mgr.request_connect("peer-a", RemoteMode::Control);

        // 发出的连接请求按调用顺序，且没有被后续请求中止/覆盖。
        let mut sent = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let ControlMessage::RemoteConnectRequest {
                target_client,
                mode,
            } = msg
            {
                sent.push((target_client, mode));
            }
        }
        assert_eq!(
            sent,
            vec![
                ("peer-a".to_owned(), RemoteMode::ViewOnly),
                ("peer-b".to_owned(), RemoteMode::FileTransfer),
                ("peer-a".to_owned(), RemoteMode::Control),
            ]
        );

        // 先授权 peer-b：取到 FileTransfer，且不消耗 peer-a 的请求。
        grant_controller(&mgr, "s-b", "peer-b");
        assert_eq!(
            mgr.snapshot_for("s-b")
                .expect("b 应存在")
                .active
                .expect("b 应有 active")
                .mode,
            RemoteMode::FileTransfer
        );
        // 两次授权 peer-a：分别取到最早的 ViewOnly 与随后的 Control。
        grant_controller(&mgr, "s-a1", "peer-a");
        grant_controller(&mgr, "s-a2", "peer-a");
        assert_eq!(
            mgr.snapshot_for("s-a1")
                .expect("a1 应存在")
                .active
                .expect("a1 应有 active")
                .mode,
            RemoteMode::ViewOnly
        );
        assert_eq!(
            mgr.snapshot_for("s-a2")
                .expect("a2 应存在")
                .active
                .expect("a2 应有 active")
                .mode,
            RemoteMode::Control
        );

        // 没有匹配请求的授权回退 Control。
        grant_controller(&mgr, "s-unknown", "peer-z");
        assert_eq!(
            mgr.snapshot_for("s-unknown")
                .expect("unknown 应存在")
                .active
                .expect("unknown 应有 active")
                .mode,
            RemoteMode::Control
        );
        assert_eq!(mgr.snapshot().sessions.len(), 4, "四次授权应并存四个会话");
    }

    /// ⑤ 会话结束自动转移焦点：交给剩余会话中 `started_at_ms` 最大的一个；全部结束则回到无会话。
    #[tokio::test]
    async fn finish_session_transfers_focus() {
        let mgr = manager(true);
        grant_controller(&mgr, "s-a", "peer-a");
        grant_controller(&mgr, "s-b", "peer-b");
        grant_controller(&mgr, "s-c", "peer-c");
        assert_eq!(
            mgr.snapshot()
                .active
                .as_ref()
                .map(|a| a.session_id.as_str()),
            Some("s-c")
        );

        // 结束焦点 c：移交给剩下 a/b 中 started_at_ms 最大的（b）。
        mgr.finish_session(
            "s-c",
            Ok(SessionEnd {
                reason: "对端已关闭连接".to_owned(),
                deliberate: false,
            }),
        );
        let snap = mgr.snapshot();
        assert_eq!(
            snap.active.as_ref().map(|a| a.session_id.as_str()),
            Some("s-b"),
            "焦点应移交给最新的剩余会话 b"
        );
        assert_eq!(snap.sessions.len(), 2);
        assert_eq!(
            snap.session_end,
            Some((
                "s-c".to_owned(),
                SessionEnd {
                    reason: "对端已关闭连接".to_owned(),
                    deliberate: false,
                }
            ))
        );
        assert_eq!(snap.last_error, None, "正常结束不记 last_error");

        // 结束非焦点会话 a：焦点不动，失败写 last_error。
        mgr.finish_session("s-a", Err(RemoteError::Signaling("boom".to_owned())));
        let snap = mgr.snapshot();
        assert_eq!(
            snap.active.as_ref().map(|a| a.session_id.as_str()),
            Some("s-b"),
            "结束非焦点会话不动焦点"
        );
        assert_eq!(snap.last_error.as_deref(), Some("signaling error: boom"));
        assert_eq!(snap.sessions.len(), 1);

        // 结束最后一个：焦点清空、active 为 None、读数清零。
        mgr.finish_session(
            "s-b",
            Ok(SessionEnd {
                reason: "用户中断".to_owned(),
                deliberate: true,
            }),
        );
        let snap = mgr.snapshot();
        assert!(snap.active.is_none());
        assert_eq!(snap.sessions.len(), 0, "全部结束后会话列表应为空");
        assert_eq!(mgr.focused_session(), None);
        // 迟到的 finish 不改变任何状态。
        mgr.finish_session("s-b", Err(RemoteError::Signaling("late".to_owned())));
        assert_eq!(mgr.snapshot().sessions.len(), 0, "迟到 finish 不得复活会话");
    }

    /// `abort_active` 只中止焦点会话（单会话时与旧行为一致）；`on_disconnected` 清空全部会话。
    #[tokio::test]
    async fn abort_active_is_focus_only_and_disconnect_clears_all() {
        let mgr = manager(true);
        let (tx, _rx) = mpsc::channel(16);
        mgr.attach(tx);
        grant_controller(&mgr, "s-a", "peer-a");
        grant_controller(&mgr, "s-b", "peer-b");
        assert_eq!(
            mgr.snapshot()
                .active
                .as_ref()
                .map(|a| a.session_id.as_str()),
            Some("s-b")
        );

        mgr.abort_active();
        let snap = mgr.snapshot();
        assert_eq!(
            snap.sessions
                .iter()
                .map(|s| s.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["s-a"],
            "只应中止焦点的 b"
        );
        assert_eq!(
            snap.active.as_ref().map(|a| a.session_id.as_str()),
            Some("s-a"),
            "焦点自动移交给剩下的 a"
        );
        assert!(mgr.session_handle("s-a").is_alive());

        // 控制通道断开：取消并清空全部会话与 pending 状态。
        grant_controller(&mgr, "s-c", "peer-c");
        mgr.on_disconnected();
        let snap = mgr.snapshot();
        assert!(!snap.connected);
        assert!(snap.sessions.is_empty(), "断开后应清空全部会话");
        assert!(snap.active.is_none());
        assert!(mgr.focused_session().is_none());
        let inner = mgr.lock_inner();
        assert_eq!(inner.sessions.len(), 0, "断开后槽位表应为空");
        assert_eq!(inner.pending_grants.len(), 0, "断开后授权表应为空");
        assert_eq!(inner.early_accepts.len(), 0, "断开后乱序暂存应为空");
        assert_eq!(
            inner.pending_connects.len(),
            0,
            "断开后待匹配连接请求应为空"
        );
    }

    /// 画面上报目标按会话独立：factory 在槽位创建时按 session_id 调用一次并固定给该会话。
    #[tokio::test]
    async fn frame_sink_factory_is_called_once_per_session() {
        let mgr = manager(true);
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = Arc::clone(&seen);
        mgr.install_frame_sink_factory(Arc::new(move |session_id: &str| {
            recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(session_id.to_owned());
            Arc::new(RecordingSink) as Arc<dyn FrameSink>
        }));
        grant_controller(&mgr, "s-a", "peer-a");
        grant_controller(&mgr, "s-b", "peer-b");
        let got = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(got, vec!["s-a".to_owned(), "s-b".to_owned()]);
        // 每个槽位各自持有 sink（两个不同实例，不是共享单例）。
        let inner = mgr.lock_inner();
        let a = inner.session("s-a").and_then(|s| s.frame_sink.clone());
        let b = inner.session("s-b").and_then(|s| s.frame_sink.clone());
        let (Some(a), Some(b)) = (a, b) else {
            panic!("两个控制器槽位都应持有 frame_sink");
        };
        assert!(
            !Arc::ptr_eq(&a, &b),
            "不同会话应各自持有专属 sink，而不是共享单例"
        );
    }

    /// 会话作用域命令互不串台：输入缓冲、显示器选择、命令通道都按会话独立。
    #[tokio::test]
    async fn session_scoped_commands_do_not_leak_between_sessions() {
        let mgr = manager(true);
        grant_controller(&mgr, "s-a", "peer-a");
        grant_controller(&mgr, "s-b", "peer-b"); // 焦点 = b

        // 输入：只投给 a 的事件不得出现在 b 的缓冲里。
        let mv = InputEvent::MouseMove {
            x: 7,
            y: 9,
            display: 0,
        };
        mgr.send_input_for("s-a", mv);
        {
            let inner = mgr.lock_inner();
            let a = inner.session("s-a").expect("a 槽位应存在");
            let b = inner.session("s-b").expect("b 槽位应存在");
            assert!(
                a.input.as_ref().is_some_and(|i| i.has_pending()),
                "a 的输入缓冲应有事件"
            );
            assert!(
                !b.input.as_ref().is_some_and(|i| i.has_pending()),
                "b 的输入缓冲不得收到 a 的事件"
            );
        }

        // 显示器选择：只写 a 的读数并发命令到 a 的命令通道。
        mgr.select_display_for("s-a", 2);
        assert_eq!(
            mgr.snapshot_for("s-a").expect("a 应存在").selected_display,
            2
        );
        assert_eq!(
            mgr.snapshot_for("s-b").expect("b 应存在").selected_display,
            0,
            "b 的读数不受 a 的命令影响"
        );
        assert_eq!(
            mgr.snapshot().selected_display,
            0,
            "焦点 b 的投影仍是 b 的读数"
        );

        // 命令通道：a 的命令只到 a 的 cmd_rx。
        mgr.send_clipboard_for("s-a", "hello-a".to_owned());
        let mut inner = mgr.lock_inner();
        let grant_a = inner
            .pending_grants
            .iter_mut()
            .find(|g| g.session_id == "s-a")
            .expect("a 的授权应存在");
        assert!(matches!(
            grant_a.cmd_rx.try_recv(),
            Ok(ControllerCommand::SelectDisplay(2))
        ));
        assert!(matches!(
            grant_a.cmd_rx.try_recv(),
            Ok(ControllerCommand::Clipboard(text)) if text == "hello-a"
        ));
        let grant_b = inner
            .pending_grants
            .iter_mut()
            .find(|g| g.session_id == "s-b")
            .expect("b 的授权应存在");
        assert!(
            grant_b.cmd_rx.try_recv().is_err(),
            "b 的命令通道不得收到 a 的命令"
        );
    }
}
