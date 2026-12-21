//! 管理器状态与配置类型：会话阶段枚举、UI 快照、构造参数、内部状态与平台句柄。

use crate::approval::{ApprovalPolicy, PendingApproval};
use crate::audio::{AudioSink, AudioSource};
use crate::auth::PendingSessions;
use crate::codec::{VideoDecoderFactory, VideoEncoderFactory};
use crate::controller::ControllerCommand;
use crate::file::FileService;
use crate::screen::{EncodeOptions, FileEntry, InputSink, QualityPreset, ScreenSource};
use crate::session::{CodecId, HostStats, SessionEnd};
use crate::stats::TransportStats;
use crate::transfer::TransferProgress;
use crate::transport::{TransportEstablisher, TransportPath};
use rust_tunnel_common::protocol::{RemoteMode, RemoteParams, RemotePeerInfo};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// 会话命令队列容量。
pub(super) const COMMAND_CAPACITY: usize = 256;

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
    /// 当前会话（无则为 `None`）。
    pub active: Option<ActiveSessionInfo>,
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
    /// **新增会话级读数时把它加到这里**，不要在几个调用点各抄一遍——`latency_ms` 当初就是那样
    /// 抄了五处，阶段 3 加编解码读数时漏掉了四处，于是旧值跨会话残留。
    pub(super) fn clear_session_readings(&mut self) {
        self.latency_ms = None;
        self.transport = None;
        self.encode_ms = None;
        self.encode_capture_us = None;
        self.encode_skipped = None;
        self.encode_fps = None;
        self.encode_kbps = None;
        self.encode_keyframes = None;
        self.encode_idr_kbps = None;
        self.encode_idr_bytes = None;
        self.encode_p_kbps = None;
        self.encode_changed_permille = None;
        self.keyframe_requests = [0; 7];
        self.decode_ms = None;
        self.recv_kbps = None;
        self.decode_frames = None;
        self.decode_packets = None;
        self.decode_dropped = None;
        self.decode_patches = None;
        self.codec = None;
        self.encode_dims = None;
        self.decode_backend = None;
        self.decode_adapter = None;
        self.decode_hardware = None;
        self.host = None;
        self.transport_stats = None;
        self.e2e_ms = None;
        self.jitter_ms = None;
        self.decode_backlog = None;
        self.clock_offset_us = None;
        self.audio_available = false;
        self.audio_enabled = false;
        self.audio_reason = None;
        self.audio_received = 0;
        self.audio_dropped = 0;
        self.audio_underruns = 0;
        self.audio_buffer_ms = 0;
    }
}

/// [`crate::manager::RemoteManager`] 的构造参数。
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
    /// [`crate::manager::RemoteManager::set_native_resolution`]，只对**下一次会话**生效。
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
    /// 运行中修改经 [`crate::manager::RemoteManager::set_prefer_h265`]，只对**下一次会话**生效。
    pub prefer_h265: bool,
    /// 是否**优先 4:4:4（VP9 profile 1）**（默认 `false`，由 GUI 层决定）。
    ///
    /// 开启后即使控制器也支持 H.264/H.265，被控端仍优先协商 VP9——VP9 的 I444 色度不子采样，
    /// ClearType 文字的彩边最少；代价是软件编码、CPU 占用更高。优先级**高于**
    /// [`Self::prefer_h265`]。运行中修改经 [`crate::manager::RemoteManager::set_prefer_444`]，只对**下一次会话**
    /// 生效。
    pub prefer_444: bool,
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
    /// 会话 ID。
    pub(super) session_id: String,
    /// 本端角色（关闭被控开关时据此判断是否该中断）。
    pub(super) role: SessionRole,
    /// 中断信号。
    pub(super) cancel: CancellationToken,
    /// 数据面是否**已建立**（`establish` 返回后才置位，见 [`RemoteManager::mark_active`]）。
    ///
    /// 用来区分「已跑起来的会话」与「刚受理、还在协商的占位会话」：针对**未签发**会话的空
    /// `session_id` 拒绝只该清掉后者，不该顺手掐断前者（见 `deny_unissued_request`）。
    pub(super) established: bool,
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
    /// 当前会话句柄。
    pub(super) active: Option<ActiveHandle>,
    /// 被控端挂起会话表。
    pub(super) pending: Arc<PendingSessions>,
    /// 最近一次请求的会话模式（`RemoteConnectGrant` 不携带模式）。
    pub(super) last_requested_mode: Option<RemoteMode>,
    /// 被控端待用户确认的接入请求。
    pub(super) pending_request: Option<PendingRequest>,
    /// 控制器已受理、等待被控端确认的授权。
    pub(super) pending_grant: Option<PendingGrant>,
    /// 乱序防御：被控端 `accepted` 先于授权到达时暂存的 `session_id`。
    pub(super) early_accept: Option<String>,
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
