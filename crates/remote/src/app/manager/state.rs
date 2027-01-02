//! 管理器状态与配置类型：会话阶段枚举、UI 快照、构造参数、内部状态与平台句柄。

use crate::approval::{ApprovalPolicy, PendingApproval};
use crate::audio::{AudioSink, AudioSource};
use crate::auth::PendingSessions;
use crate::codec::{VideoDecoderFactory, VideoEncoderFactory};
use crate::controller::ControllerCommand;
use crate::file::FileService;
use crate::input_buffer::InputBuffer;
use crate::screen::{EncodeOptions, FileEntry, FrameSink, InputSink, QualityPreset, ScreenSource};
use crate::session::{CodecId, HostStats, SessionEnd};
use crate::stats::TransportStats;
use crate::transfer::TransferProgress;
use crate::transport::{TransportEstablisher, TransportPath};
use rust_tunnel_common::protocol::{RemoteMode, RemoteParams, RemotePeerInfo};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// 会话命令队列容量。
pub(super) const COMMAND_CAPACITY: usize = 256;

/// 待匹配连接请求（`request_connect`）队列的上限。
///
/// 只为防止服务端长期不回应（目标离线且未回拒绝）时队列无限增长；正常多开远达不到。
pub(super) const MAX_PENDING_CONNECTS: usize = 64;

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
pub(super) const ESTABLISH_TIMEOUT: Duration = Duration::from_secs(45);

/// 本端在会话中的角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionRole {
    /// 控制方。
    Controller,
    /// 被控方。
    Controlled,
}

/// 会话生命周期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
/// [`crate::manager::RemoteManager::snapshot_for`] 按会话现取。列表由 [`RemoteUiState::sessions`] 按
/// `started_at_ms` 升序给出，`focused` 标记当前焦点会话。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    /// 多开语义：它等于 [`crate::manager::RemoteManager::focused_session`] 指向的那一条；
    /// 其余会话的摘要见 [`Self::sessions`]，指定会话的完整快照用
    /// [`crate::manager::RemoteManager::snapshot_for`]。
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
    /// 会话进行中改它也立即生效（[`crate::manager::RemoteManager::set_auto_lock_on_disconnect`] 写的是原子位，
    /// 被控端会话收尾守卫实时读取）。
    pub auto_lock_on_disconnect: bool,
    /// **控制端**是否**请求优先 H.265/HEVC**（用户偏好；会话开始时读入 `CodecOffer`）。
    pub controller_prefer_h265: bool,
    /// **控制端**是否**请求文字优先 4:4:4**（用户偏好；会话开始时读入 `CodecOffer.want_444`）。
    pub controller_prefer_444: bool,
    /// 被控端是否**允许对端请求 4:4:4**（上限开关；会话开始时读入 `ControlledConfig.allow_444`）。
    pub allow_444: bool,
    /// 被控端是否**允许对端请求原生分辨率**（4K；上限开关；会话开始时读入
    /// `ControlledConfig.allow_native_resolution`）。
    pub allow_native_resolution: bool,
    /// 待本机确认的接入请求（UI 弹窗数据；无则为 `None`）。
    pub pending_approval: Option<PendingApproval>,
    /// 已信任的对端客户端名：命中后不再弹窗、直接接受。
    ///
    /// **以客户端名为键**：`RemoteSessionIncoming` 只带 `from_name`、不带对方 ID，
    /// 没有别的标识可用——服务端管理员把客户端改名后该条目即失效（新名字不在表里，
    /// 会重新弹窗）。引擎自身只存内存；GUI 负责把它持久化到 `gui.toml` 并在启动时
    /// 经 [`crate::manager::RemoteManager::trust_peer`] 种回，用户可在 UI 逐条撤销。
    pub trusted_peers: Vec<String>,
    /// 最近实测延迟（毫秒，EMA 平滑）；无样本或会话已结束时为 `None`。
    pub latency_ms: Option<u32>,
    /// 被控端最近上报的**编码侧**读数（见 [`crate::stats::SessionStats::Encode`]）：平均单帧编码耗时（毫秒）。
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
    /// 本端**自己**收尾的路径（用户点中断/关窗走 [`crate::manager::RemoteManager::abort_active`]、服务端下发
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
    pub(super) fn clear_session_readings(&mut self) {
        SessionReadings::default().apply_to(self);
    }
}

/// `(H.264 解码器, H.265 解码器)` 工厂对（控制器侧）。
pub type DecoderFactoryPair = (
    Option<Arc<dyn VideoDecoderFactory>>,
    Option<Arc<dyn VideoDecoderFactory>>,
);

/// 控制器解码器工厂的**惰性探测**回调（见
/// [`RemoteManagerConfig::lazy_decoder_factories`]）。
pub type DecoderFactoryProbe = Arc<dyn Fn() -> DecoderFactoryPair + Send + Sync>;

/// [`crate::manager::RemoteManager`] 的构造参数。
#[expect(
    clippy::struct_excessive_bools,
    reason = "这些是彼此独立的用户/平台开关（被控端上限：允许原生分辨率、允许 4:4:4；控制端请求：\
              H.265、4:4:4；以及音频等），合并不是一个布尔位"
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
    /// 被控端是否**允许对端请求原生分辨率**（4K）编码（默认 `false`）。
    ///
    /// 被控端只保留「允许/上限」：控制端经 `SetQuality` 显式选 [`QualityPreset::Native`] 档且
    /// 本开关打开时才生效（仅硬件 H.264/H.265）：编码宽度上限从 1920 放宽到 3840，档位码率按
    /// 显示器面积放大（封顶 60 Mbps）；VP9 与其它档位仍按 1920 封顶。运行中修改经
    /// [`crate::manager::RemoteManager::set_allow_native_resolution`]，只对**下一次会话**生效。
    pub allow_native_resolution: bool,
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
    /// `None` = 本端没有 H.265 编码器，协商时不会选 H.265。是否选它由**控制端**的请求
    /// （`CodecOffer.h265`）决定；被控端只提供编码能力（另需 [`Self::allow_444`] 才放行 4:4:4）。
    pub h265_encoder_factory: Option<Arc<dyn VideoEncoderFactory>>,
    /// 可选的 H.265/HEVC 解码器工厂（控制器用）。
    ///
    /// `None` = 本端不能解 H.265，协商时不会向被控端声明 H.265 能力。
    pub h265_decoder_factory: Option<Arc<dyn VideoDecoderFactory>>,
    /// 控制器解码器工厂的**惰性探测**回调（`None` = 直接由上两个字段给定）。
    ///
    /// 为什么惰性：解码器能力探测要真实创建 `MSH264DecoderMFT` / `MSH265DecoderMFT` 再丢弃，
    /// 厂商驱动下这份内存放弃实例后也不回收（Intel 核显实测 H.264 约 23 MB、HEVC 约 34 MB），
    /// 而 GUI 用户开机后往往很久才第一次当控制端（甚至从不当）。给 `Some` 后，管理器在
    /// **第一次构造控制器会话配置**（`start_controller`）前调用一次并缓存结果；
    /// 此时 `h264_decoder_factory` / `h265_decoder_factory` 应留 `None`（被控端与
    /// 无人值守实例永远不需要它们，因此可以一直不探测）。
    pub lazy_decoder_factories: Option<DecoderFactoryProbe>,
    /// **控制端**是否**请求优先 H.265/HEVC**（默认 `true`，由 GUI 层决定）。
    ///
    /// 这是控制端的请求偏好：本端作为控制器发起会话时经 `CodecOffer.h265` / `h265_444` 上线；
    /// 被控端只按自己的编码能力与上限决定是否接受。运行中修改经
    /// [`crate::manager::RemoteManager::set_controller_prefer_h265`]，只对**下一次会话**生效。
    pub controller_prefer_h265: bool,
    /// **控制端**是否**请求文字优先 4:4:4**（默认 `false`，由 GUI 层决定）。
    ///
    /// 控制端的请求偏好：经 `CodecOffer.want_444` 上线。被控端仅在自己 [`Self::allow_444`]
    /// 打开时才理会：优先 HEVC 4:4:4 硬件编码（还需控制端声明 H.265 与 4:4:4 能力），否则回退
    /// VP9 profile 1 软件 4:4:4（ClearType 文字彩边最少，代价是软件编码 CPU 占用更高）；
    /// 被控端不允许或能力不足时按普通优先级回退 H.265/H.264/VP9。运行中修改经
    /// [`crate::manager::RemoteManager::set_controller_prefer_444`]，只对**下一次会话**生效。
    pub controller_prefer_444: bool,
    /// 被控端是否**允许对端请求 4:4:4**（文字优先；默认 `false`）。
    ///
    /// 被控端只保留「允许/上限」：关闭时完全忽略控制端的 `CodecOffer.want_444`，照常按普通
    /// 优先级协商 H.265/H.264/VP9；打开后控制端请求 4:4:4 才会被采纳。运行中修改经
    /// [`crate::manager::RemoteManager::set_allow_444`]，只对**下一次会话**生效。
    pub allow_444: bool,
    /// 可选的音频采集源（被控端用；Windows GUI/实例注入，其它平台为 `None`）。
    pub audio_source: Option<Arc<dyn AudioSource>>,
    /// 可选的音频播放目标（控制端用；`None` = 本端不请求对端采集声音）。
    pub audio_sink: Option<Arc<dyn AudioSink>>,
    /// 控制端会话开始时是否请求转发声音（用户偏好；运行中静音走
    /// [`crate::manager::RemoteManager::set_audio_enabled`]）。
    pub audio_enabled: bool,
    /// 运行期「允许被控端转发声音」开关（用户设置 + 本会话否决位）。
    ///
    /// 被控端音频任务每帧读取；置 false 时立即停止采集并上报带原因的状态。
    pub audio_allowed: Arc<AtomicBool>,
    /// 是否允许**会话内路径迁移**（中继 → P2P 打洞，协议 v12；默认 `true`，由 GUI 层决定）。
    ///
    /// 只在建立时实际走了**中继**、且本端建立器
    /// [`TransportEstablisher::migration_supported`] 为真时才可能发生；运行中修改经
    /// [`crate::manager::RemoteManager::set_punch_migration`]，只对**下一次会话**生效。
    pub punch_migration: bool,
}

/// 正在进行的会话句柄。
pub(super) struct ActiveHandle {
    /// 本端角色（关闭被控开关时据此判断是否该中断）。
    ///
    /// 会话 ID 不在这里重复存：槽位的 `info.session_id` 是唯一真源（避免两份 id 漂移）。
    pub(super) role: SessionRole,
    /// 中断信号。
    pub(super) cancel: CancellationToken,
    /// 数据面是否**已建立**（`establish` 返回后才置位，见 [`crate::manager::RemoteManager::mark_active`]）。
    ///
    /// 用来区分「已跑起来的会话」与「刚受理、还在协商的占位会话」：针对**未签发**会话的空
    /// `session_id` 拒绝只该清掉后者，不该顺手掐断前者（见 `deny_unissued_request`）。
    pub(super) established: bool,
}

/// 一个活动会话槽位（控制端 / 被控端共用）。
///
/// # 为什么需要槽位
///
/// 单会话时代，命令通道、输入缓冲、画面上报目标、UI 读数都挂在 `RemoteManager` 的单例字段
/// 上，于是「同一时刻只能有一个会话」被写死在结构里。多开要求每个控制器会话各自独立持有一套
/// 资源：集中到槽位后，中断 / 收尾 / 投影 / 命令投递全部按 `session_id` 落到具体槽位，
/// 互不干扰。
pub(super) struct SessionSlot {
    /// 基础句柄（取消令牌、是否已建立、角色）。
    pub(super) handle: ActiveHandle,
    /// UI 展示用的会话信息（含生命周期状态）。
    pub(super) info: ActiveSessionInfo,
    /// 控制端命令投递端；被控端没有 `ControllerCommand` 通道，为 `None`。
    pub(super) cmd_tx: Option<mpsc::Sender<ControllerCommand>>,
    /// 控制端输入缓冲（**每会话独立**）；被控端为 `None`。
    ///
    /// 输入不走 `cmd_tx`：那条通道满即静默丢，而按键抬起丢了会让远端永久卡键。
    /// 见 [`crate::input_buffer::InputBuffer`]。
    pub(super) input: Option<Arc<InputBuffer>>,
    /// 控制端画面上报目标（来自 frame-sink factory / 全局 sink / 空实现）；被控端为 `None`。
    pub(super) frame_sink: Option<Arc<dyn FrameSink>>,
    /// 控制端目标客户端名（`RemoteConnectGrant.target_client`）；被控端为空串。
    pub(super) peer_client: String,
    /// 本会话的会话级读数（统计 / 传输事件按 `session_id` 写进这里）。
    pub(super) readings: SessionReadings,
}

/// 一次已发出、尚未匹配到授权的连接请求。
///
/// `RemoteConnectGrant` 不携带会话模式，控制器只能按目标客户端名回查自己当初请求的模式。
/// 多开后同一目标可能被连续请求多次（例如「仅观看」后再「完全控制」），故用 FIFO 队列保留
/// 全部请求、授权到达时取**最早一条**匹配项。
pub(super) struct PendingConnectRequest {
    /// 目标客户端名。
    pub(super) target_client: String,
    /// 请求的会话模式。
    pub(super) mode: RemoteMode,
    /// 是否后台重连（断线自动重试 / 重连条「立即重试」）：授权到达时**不抢焦点**，
    /// 免得用户正看着另一条会话时被后台会话的重连强行切走。
    pub(super) background: bool,
}

/// 被控端当前待用户确认的接入请求（内部）。
///
/// `token` 是握手凭证，**绝不进 UI 状态**——[`PendingApproval`] 只带展示字段。
pub(super) struct PendingRequest {
    /// 会话 ID。
    pub(super) session_id: String,
    /// 服务端下发的一次性 token。
    pub(super) token: String,
    /// 发起方客户端名。
    pub(super) from_name: String,
    /// 会话模式。
    pub(super) mode: RemoteMode,
}

/// 控制器已受理、等待被控端确认的授权（内部）。
pub(super) struct PendingGrant {
    /// 会话 ID。
    pub(super) session_id: String,
    /// 服务端下发的一次性 token。
    pub(super) token: String,
    /// 被控端 远程接入 ID。
    pub(super) target_client: String,
    /// 被控端平台标识（仅日志）。
    pub(super) target_platform: String,
    /// 会合/中继参数（已补齐 host）。
    pub(super) params: RemoteParams,
    /// 会话模式。
    pub(super) mode: RemoteMode,
    /// 中断信号（等待期间与建立后共用同一个）。
    pub(super) cancel: CancellationToken,
    /// 会话命令接收端，建立后交给 `controller_task`。
    pub(super) cmd_rx: mpsc::Receiver<ControllerCommand>,
}

/// 管理器内部可变状态。
#[derive(Default)]
pub(super) struct Inner {
    /// 服务端下发的会合/中继参数（已补齐 host）。
    pub(super) params: Option<RemoteParams>,
    /// 活动会话槽位表（按建立顺序追加）。
    pub(super) sessions: Vec<SessionSlot>,
    /// **焦点会话** ID（`None` = 无会话；有会话时恒指向某个槽位，见 [`Inner::reassign_focus`]）。
    ///
    /// UI 的 `active` 与全部会话级读数投影的就是这一个槽位；`focus_session` 切换它。
    pub(super) focus: Option<String>,
    /// 被控端挂起会话表。
    pub(super) pending: Arc<PendingSessions>,
    /// 待匹配的连接请求（`RemoteConnectGrant` 不携带模式，授权到达时按 `target_client` 回查）。
    pub(super) pending_connects: VecDeque<PendingConnectRequest>,
    /// 被控端待用户确认的接入请求。
    pub(super) pending_request: Option<PendingRequest>,
    /// 控制器已受理、等待被控端确认的授权（多会话并发时按 sid 各存一条）。
    pub(super) pending_grants: Vec<PendingGrant>,
    /// 乱序防御：被控端 `accepted` 先于授权到达时暂存的 `session_id` 集合（按 sid）。
    pub(super) early_accepts: Vec<String>,
    /// 被控端等待确认的时限（默认 [`APPROVAL_TIMEOUT`]，测试可注入）。
    pub(super) approval_timeout: Duration,
    /// 控制器等待确认的时限（默认 [`APPROVAL_WAIT_TIMEOUT`]，测试可注入）。
    pub(super) approval_wait_timeout: Duration,
    /// 建立数据面的整体超时（默认 [`ESTABLISH_TIMEOUT`]，测试可注入）。
    pub(super) establish_timeout: Duration,
    /// 只读模式：拒绝「完全控制 / 仅文件传输」，只接受「仅观看」。
    ///
    /// 由 macOS 登录窗口 agent 打开（见 `RemoteManager::set_read_only`）：登录窗口没有
    /// 可用的注入通道，也绝不能回传文件；与其让控制器以为拿到了完全控制，不如在
    /// `RemoteSessionIncoming` 阶段就明确拒绝。
    pub(super) read_only: bool,
}

impl Inner {
    /// 按 `session_id` 查槽位。
    pub(super) fn session(&self, session_id: &str) -> Option<&SessionSlot> {
        self.sessions
            .iter()
            .find(|slot| slot.info.session_id == session_id)
    }

    /// 按 `session_id` 查可变槽位。
    pub(super) fn session_mut(&mut self, session_id: &str) -> Option<&mut SessionSlot> {
        self.sessions
            .iter_mut()
            .find(|slot| slot.info.session_id == session_id)
    }

    /// 移除并返回指定会话槽位（焦点移交由调用方按需处理，见 [`Self::reassign_focus`]）。
    pub(super) fn remove_session(&mut self, session_id: &str) -> Option<SessionSlot> {
        let pos = self
            .sessions
            .iter()
            .position(|slot| slot.info.session_id == session_id)?;
        Some(self.sessions.remove(pos))
    }

    /// 当前是否已有被控端会话（被控端同一时刻最多一个，见 [`crate::manager::RemoteManager::handle_incoming`]）。
    pub(super) fn has_controlled_session(&self) -> bool {
        self.sessions
            .iter()
            .any(|slot| slot.handle.role == SessionRole::Controlled)
    }

    /// 焦点会话被移除后，把焦点移交给剩余会话中 `started_at_ms` 最大的一个（否则清空）。
    ///
    /// 选最新建立的一条：多开时用户刚开的会话最可能是他还在看的那条；全部结束则回到 `None`。
    pub(super) fn reassign_focus(&mut self) {
        self.focus = self
            .sessions
            .iter()
            .max_by_key(|slot| slot.info.started_at_ms)
            .map(|slot| slot.info.session_id.clone());
    }

    /// 当前全部活动会话的摘要（按 `started_at_ms` 升序，同刻保持插入顺序）。
    pub(super) fn summaries(&self) -> Vec<SessionSummary> {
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
/// [`crate::manager::RemoteManager::refresh_ui_locked`] 一次写入 `ui_tx`。这样「UI 里的 `active` 与读数恒等于
/// 焦点槽位」是结构性保证，而不是靠每个调用点记得同步。
pub(super) struct Projection {
    /// 焦点会话信息。
    pub(super) active: Option<ActiveSessionInfo>,
    /// 焦点会话读数（无焦点时为默认值 = 空读数）。
    pub(super) readings: SessionReadings,
    /// 全部会话摘要。
    pub(super) sessions: Vec<SessionSummary>,
}

impl Projection {
    /// 按当前 `Inner` 计算投影。
    pub(super) fn from_inner(inner: &Inner) -> Self {
        let focused = inner.focus.as_deref().and_then(|sid| inner.session(sid));
        Self {
            active: focused.map(|slot| slot.info.clone()),
            readings: focused.map_or_else(SessionReadings::default, |slot| slot.readings.clone()),
            sessions: inner.summaries(),
        }
    }

    /// 写进 UI 状态（只覆写会话级字段，不碰全局字段）。
    pub(super) fn apply(self, s: &mut RemoteUiState) {
        s.sessions = self.sessions;
        s.active = self.active;
        self.readings.apply_to(s);
    }
}

/// 已安装的平台实现。
pub(super) struct PlatformHandles {
    /// 屏幕采集源。
    pub(super) screen: Arc<dyn ScreenSource>,
    /// 输入注入目标。
    pub(super) input: Arc<dyn InputSink>,
}

/// 被控会话任务退出（正常结束、中断、取消、panic）时释放会话级采集句柄的 RAII 守卫。
///
/// 采集源由 `RemoteManager` 跨会话持有，平台实现会把打开的捕获会话缓存到下一次采集；
/// 不在任务退出时显式释放，`GraphicsCaptureSession` / `SCStream` 等会话级资源会跨会话
/// 残留，系统层面的「正在被采集」指示（Windows 11 的黄色捕获边框）也跟着不消失。
pub(super) struct ReleaseCaptureOnDrop(pub(super) Arc<dyn ScreenSource>);

impl Drop for ReleaseCaptureOnDrop {
    fn drop(&mut self) {
        self.0.release_capture();
    }
}

/// 按会话 ID 生成专属 [`FrameSink`] 的工厂类型（见 [`crate::manager::RemoteManager::install_frame_sink_factory`]）。
pub(super) type FrameSinkFactory = dyn Fn(&str) -> Arc<dyn FrameSink> + Send + Sync;

/// 被控端共享目录（构造一次，会话间复用）。
pub(super) struct ShareDir {
    /// 受限文件服务。
    pub(super) service: Arc<FileService>,
    /// 原始路径（仅用于日志/UI 展示）。
    pub(super) path: PathBuf,
}

/// 当前时间（毫秒，自 epoch）。
pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
