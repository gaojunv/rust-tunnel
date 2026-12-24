//! 控制器侧会话循环：握手 → 收画面 → 回传输入 → 心跳。
//!
//! 传输建立阶段已把 `Hello` 帧与中继的 `RequestRelay` 帧合并写出（见 [`crate::transport`]），
//! 因此这里**只等 `HelloAck`**。收到后派生会话密钥、装上 [`crate::crypto::Cipher`]，
//! 之后的帧全部加密。

mod decode;
mod keyframe;
mod loop_ops;
mod rate;

use crate::audio::{AudioSink, AudioState, ReceivedAudio};
use crate::clock::{clock_offset_us, now_us};
use crate::codec::VideoDecoderFactory;
use crate::error::{RemoteError, RemoteResult};
use crate::input_buffer::InputBuffer;
use crate::latency::{self, Stage};
use crate::migrate::{recv_migrate_event, tick_migrate, MigrateHandle, MigrateRuntime};
use crate::outbound::send_file_errors;
use crate::reliable::{ReliableMetrics, ReliableSnapshot};
use crate::screen::{FrameSink, InputEvent, QualityPreset};
use crate::session::{
    trusted_rtt, CodecId, ControllerHandshake, SessionEnd, SessionFrame, SessionMessage,
    HEARTBEAT_INTERVAL, LIVENESS_TIMEOUT,
};
use crate::stats::{KeyframeReason, SessionStats, SessionStatsReporter};
use crate::transfer::{TransferCommand, TransferHub, CHUNK_PAUSE};
use crate::transport::{BoxDuplex, Role, TransportPath};
pub use decode::set_slow_decode_threshold_us;
use decode::{DecodeJob, DecodeNotice, PushOutcome};
use futures_util::StreamExt as _;
use keyframe::{
    dispatch_keyframe_request, ChainGate, FreezeWatchdog, KeyframeGate, KEYFRAME_REQUEST_INTERVAL,
};
use loop_ops::{
    finish_controller_session, publish_periodic_qos, run_migration_actions,
    setup_controller_session, tick_freeze_watchdog, ControllerSetup, IngestPipeline,
};
use rate::QosSampler;
use rust_tunnel_common::protocol::RemoteMode;
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{interval_at, Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// 等待 `HelloAck` 的超时。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// 收尾 `Bye` 的发送上限。对端可能已停读（写缓冲满），不加限时会让 teardown 永久卡住、`on_closed`
/// 永不投递；`Bye` 只是尽力通知，超时丢弃即可。
const BYE_TIMEOUT: Duration = Duration::from_secs(2);

/// 在途心跳时刻队列的上限（1s 探测、10s 可信上限 ⇒ 8 个足够覆盖任何可信延迟）。
const HEARTBEAT_SENT_CAP: usize = 8;

/// 会话内路径迁移的驱动节拍。
///
/// 迁移状态机的每个等待态超时是 2 s（[`crate::migrate::MigrateTiming::state_timeout`]），
/// 必须明显小于 [`LIVENESS_TIMEOUT`]（4 s）才不会把一次迁移卡顿误判成链路死亡。200 ms 的
/// tick 让超时判定最多晚 200 ms 生效，同时足够便宜（没有迁移时可迁移会话里也只是一次空转）。
const MIGRATE_TICK: Duration = Duration::from_millis(200);

/// QoS 反馈间隔（秒级）。每秒向被控端发一条 `QosFeedback`（含 RTT / 收码率 / 解码耗时 / 积压），
/// 驱动被控端的 AIMD 闭环（见 [`crate::qos`]）。同时按同一节拍把解码侧读数经进程内
/// [`SessionStatsReporter`] 送到 UI。
const QOS_INTERVAL: Duration = Duration::from_secs(1);

/// 积压触发的**即时 `QosFeedback`** 门槛（待解码队列帧数）。
///
/// 正常的 1 s 节拍对持续拥塞够用，但 Wi-Fi 毛刺 / 传输停顿后的突发只持续 100–300 ms：
/// 解码队列已经堆起一批迟到帧时，等下一个 1 s tick 再报，被控端只能事后降码率。积压达到
/// 本阈值即额外发一条 `QosFeedback`（自带 `backlog` 与短窗 `recv_kbps`），被控端
/// [`crate::qos::RateController::on_feedback`] 以**每条反馈**推进 `backlog_streak`，于是 2 条
/// 连续压力反馈（≥ [`URGENT_FEEDBACK_MIN_INTERVAL`] 间隔）即可在几百毫秒内判定拥塞。
///
/// 取 4 帧：60 fps 下约 66 ms 的排队，既明显超过正常抖动（稳态 backlog 0–1），又远低于
/// 队列容量（24 帧），在溢出之前就能刹车。
const URGENT_BACKLOG_FRAMES: u32 = 4;

/// 两条即时 `QosFeedback` 之间的最小间隔，也决定 1 s 节拍与即时反馈共用统计口径时的最短窗口。
///
/// 150 ms：短于一次典型传输停顿（~190 ms）可覆盖「积压 → 继续积压」的两连击，又不会每帧
/// 都发反馈把被控端 AIMD 的逐步长/乘性降打成噪声。
const URGENT_FEEDBACK_MIN_INTERVAL: Duration = Duration::from_millis(150);

/// UI 投递给控制器会话的一条命令。
///
/// 会话循环只有一个输入口：把输入事件与「切显示器 / 切画质 / 剪贴板 / 文件」放在同一个通道里，
/// 顺序天然与用户操作一致（例如先切显示器再点鼠标，不会被重排到切换之前）。
#[derive(Debug)]
pub enum ControllerCommand {
    /// 一条输入事件。
    Input(InputEvent),
    /// 切换观看的显示器。
    SelectDisplay(u32),
    /// 切换画质档位。
    SetQuality(QualityPreset),
    /// 切换帧率上限（30 / 60；被控端会钳到 `[min_fps, 120]`）。
    SetFrameRate(u8),
    /// 把本机剪贴板文本发给被控端。
    Clipboard(String),
    /// 请求被控端把它的剪贴板发过来。
    ClipboardRequest,
    /// 文件传输操作。
    File(TransferCommand),
    /// 请求被控端**锁定屏幕**（纯 UI 动作；被控端只在完全控制模式下执行）。
    LockScreen,
    /// 请求被控端启停音频采集。
    ///
    /// `false` 同时是「控制端静音」：停止采集能省下 ~100 kbps，也少一份隐私暴露；
    /// 控制端本地的音量/静音是另一件事（播放侧增益），不经过协议。
    SetAudioEnabled {
        /// 是否请求开启。
        enabled: bool,
    },
    /// 立即探测一次延迟（**纯进程内命令，不上线**）。
    ///
    /// **仅当当前无在途心跳样本时**才真正发一次 `Heartbeat`：否则会覆盖既有样本，让那次往返
    /// 的读数作废。用户切到会话窗口时 UI 可据此立刻刷一个读数，不必等下一个 [`HEARTBEAT_INTERVAL`]。
    Ping,
    /// 立即尝试一次会话内路径迁移（中继 → P2P 打洞；**纯进程内命令，不上线**）。
    ///
    /// 忽略自动尝试的首次延迟与退避，只在迁移状态机空闲时生效；当前路径不是中继、或本会话
    /// 没有迁移运行时时静默无操作（见 [`crate::migrate`]）。
    MigrateNow,
    /// 暂停/恢复本会话的视频解码（**纯进程内命令，不上线**）。
    ///
    /// 控制端会话窗口被用户关闭/隐藏时由 UI 置 `true`：主循环此后丢弃画面包与补丁、
    /// 解码任务跳过失联前已入队的积压，窗口不可见时不再为画面消耗 CPU/GPU。恢复 `false`
    /// 时主循环请求一张关键帧，画面从那张 IDR 重建。
    SetVideoPaused(bool),
}

/// 控制器会话配置。
#[derive(Clone)]
pub struct ControllerConfig {
    /// 会话 ID。
    pub session_id: String,
    /// 服务端下发的一次性会话 token。**同时用于 KDF 认证**（见 [`crate::crypto`] 模块文档），
    /// 必须与被控端持有的那个一致，否则会话密钥不一致、第一帧即认证失败。
    pub token: String,
    /// 本端（控制器）远程接入 ID。
    pub local_name: String,
    /// 会话模式。
    pub mode: RemoteMode,
    /// 统计数据上报句柄（延迟读数）；无管理端时用 [`SessionStatsReporter::noop`]。
    pub stats: SessionStatsReporter,
    /// 可选的 H.264 解码器工厂（通常由 `crates/win-video` 注入）。
    ///
    /// `None` = 本端不能解 H.264，`CodecOffer.h264` 因此为 `false`，被控端不会选 H.264。
    pub h264_decoder_factory: Option<Arc<dyn VideoDecoderFactory>>,
    /// 可选的 H.265/HEVC 解码器工厂（通常由 `crates/win-video` 注入）。
    ///
    /// `None` = 本端不能解 H.265。是否向被控端**声明**该能力还取决于 [`Self::prefer_h265`]：
    /// `CodecOffer.h265 = prefer_h265 && h265_decoder_factory.is_some()`。
    pub h265_decoder_factory: Option<Arc<dyn VideoDecoderFactory>>,
    /// 控制端是否**请求优先 H.265/HEVC**（默认 `true`）；`false` 时 offer 里不声明 H.265。
    ///
    /// 这是**控制端的请求偏好**：经 `CodecOffer.h265` / `h265_444` 上线，被控端只按自身能力
    /// 与允许开关决定是否接受。只在会话开始时读一次。
    pub prefer_h265: bool,
    /// 控制端是否**请求文字优先 4:4:4**（默认 `false`）；`false` 时 offer 的 `want_444` 为 false。
    ///
    /// 这是**控制端的请求偏好**：经 `CodecOffer.want_444` 上线，被控端只有在自己
    /// `allow_444` 打开时才理会（优先 HEVC 4:4:4、回退 VP9，见被控端 `choose_codec`）。
    /// 即便请求了，被控端不允许或双方能力不足时也按普通优先级自动回退 H.265/H.264/VP9。
    /// 只在会话开始时读一次。
    pub prefer_444: bool,
    /// 可选的音频播放目标（控制端注入；`None` = 本端不能播放，不会请求对端采集）。
    pub audio: Option<Arc<dyn AudioSink>>,
    /// 会话开始时是否请求转发声音（用户偏好）。
    ///
    /// 只在收到被控端 `AudioStatus{available:true}` 后生效；运行中静音走
    /// [`ControllerCommand::SetAudioEnabled`]。
    pub audio_enabled: bool,
    /// 数据面可靠层指标句柄（仅 UDP 打洞路径为 `Some`，见
    /// [`crate::transport::EstablishedStream::reliable`]）。
    ///
    /// 主循环每秒取一份快照与上一份求差，上报 [`SessionStats::Transport`]（A7 的重传/乱序
    /// 读数）。直连/中继路径没有本端可靠层，为 `None` 时**不发**该事件（没有数据就不该显示 0）。
    pub reliable: Option<Arc<ReliableMetrics>>,
}

/// 迁移成功后的路径与可靠层指标收尾（四个动作执行点共用）。
///
/// - 记录新路径：`current_path` 决定还要不要继续自动尝试（只有 `Relay` 才值得）；
/// - 清掉旧可靠层快照：换流之后旧快照不可比，首个差分会下溢；
/// - 把可靠层句柄换成新流的（中继路径原本是 `None`，打洞路径有）。
fn apply_path_report(
    reported: Option<TransportPath>,
    handle: Option<&MigrateHandle>,
    current_path: &mut TransportPath,
    reliable_metrics: &mut Option<Arc<ReliableMetrics>>,
    last_transport: &mut Option<ReliableSnapshot>,
) {
    let Some(reported) = reported else { return };
    // 以包装层**实际装好**的路径为准：`ReportPath` 只是状态机的事件，两者不一致说明有 bug。
    // 这里选择相信包装层，避免 UI/后续决策拿到一条从未真正切换的路径。
    *current_path = handle
        .and_then(MigrateHandle::pending_path)
        .unwrap_or(reported);
    *last_transport = None;
    if let Some(metrics) = handle.and_then(MigrateHandle::pending_metrics) {
        *reliable_metrics = Some(metrics);
    }
}

/// 跑一次控制器会话，直到取消、对端关闭或出错（**不注入外部输入来源**）。
///
/// 这是 [`run_controller_with_input`] 的兼容入口：生产路径（[`crate::manager::RemoteManager`]）
/// 走带 [`InputBuffer`] 的那条，UI 输入因此合并鼠标移动、且抬起永不丢。这里保留旧签名给单测
/// 与无 UI 的调用方——输入仍可经 [`ControllerCommand::Input`] 投递。
///
/// # Errors
/// 同 [`run_controller_with_input`]。
pub async fn run_controller(
    duplex: BoxDuplex,
    config: ControllerConfig,
    handshake: ControllerHandshake,
    cmd_rx: mpsc::Receiver<ControllerCommand>,
    transfer: TransferHub,
    sink: std::sync::Arc<dyn FrameSink>,
    cancel: CancellationToken,
) -> RemoteResult<SessionEnd> {
    run_controller_with_input(
        duplex,
        config,
        handshake,
        cmd_rx,
        Arc::new(InputBuffer::new()),
        transfer,
        sink,
        cancel,
    )
    .await
}

/// 跑一次控制器会话，直到取消、对端关闭或出错（**带外部输入来源**）。
///
/// `input` 是 UI 经 [`crate::manager::RemoteManager::send_input`] 投递的输入缓冲：主循环用
/// **biased 优先**分支每轮先把它 drain 干净，因此按键按下/抬起不会被背压丢掉（鼠标移动则合并、
/// 满时只挤掉最旧的移动，见 [`InputBuffer`]）。`cmd_rx` 仍承载显示器/画质/剪贴板/文件等命令；
/// `sink` 接收已解码画面（[`FrameSink::on_frame`] 拿到的是 RGBA，不在 UI 线程解码）。
///
/// # Errors
/// 握手被拒、编解码失败、IO 失败时返回 [`RemoteError`]；正常结束（收到 `Bye` / 对端关闭 /
/// 取消 / 心跳超时）返回 `Ok(`[`SessionEnd`]`)`，由调用方据此判定是否需要自动重连。
#[expect(
    clippy::too_many_arguments,
    reason = "会话循环需要完整上下文；输入缓冲与命令通道必须分开（见 `InputBuffer`）"
)]
pub(crate) async fn run_controller_with_input(
    duplex: BoxDuplex,
    config: ControllerConfig,
    handshake: ControllerHandshake,
    cmd_rx: mpsc::Receiver<ControllerCommand>,
    input: Arc<InputBuffer>,
    transfer: TransferHub,
    sink: std::sync::Arc<dyn FrameSink>,
    cancel: CancellationToken,
) -> RemoteResult<SessionEnd> {
    // 兼容入口：不启用会话内路径迁移。生产路径（`manager`）在会话确实跑在中继上时直接调
    // [`run_controller_inner`] 并传入迁移运行时。
    run_controller_inner(
        duplex, config, handshake, cmd_rx, input, transfer, sink, cancel, None,
    )
    .await
}

/// 控制器会话循环本体（带可选的会话内路径迁移运行时）。
///
/// `migration` 为 `Some` 时：把 duplex 包进 [`MigratableDuplex`]，并在 `select!` 里增加迁移
/// 状态机的驱动分支；为 `None` 时**不建通道、不建定时器、不包流**，行为与迁移引入前逐字节一致。
///
/// # Errors
/// 同 [`run_controller_with_input`]；迁移在提交点之后超时/失败会以 [`RemoteError::Signaling`]
/// 结束会话（交给既有自动重连），绝不回滚旧流。
#[expect(
    clippy::too_many_lines,
    reason = "握手校验 + 画面/输入/剪贴板/文件/心跳的单会话循环，拆开反而丢失控制流全貌"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "会话循环需要完整上下文；输入缓冲与命令通道必须分开（见 `InputBuffer`）"
)]
pub(crate) async fn run_controller_inner(
    duplex: BoxDuplex,
    config: ControllerConfig,
    handshake: ControllerHandshake,
    mut cmd_rx: mpsc::Receiver<ControllerCommand>,
    input: Arc<InputBuffer>,
    mut transfer: TransferHub,
    sink: std::sync::Arc<dyn FrameSink>,
    cancel: CancellationToken,
    migration: Option<Arc<MigrateRuntime>>,
) -> RemoteResult<SessionEnd> {
    let Some(setup) = setup_controller_session(
        duplex,
        &config,
        handshake,
        &sink,
        &cancel,
        migration.as_ref(),
    )
    .await?
    else {
        return Ok(SessionEnd {
            reason: "用户中断".to_owned(),
            deliberate: true,
        });
    };
    let ControllerSetup {
        mut queues,
        mut reader,
        writer_task,
        decode_queue,
        decode_shared,
        decode_task,
        mut notice_rx,
        notice_tx: _notice_tx,
        mut machine,
        mig_evt_tx,
        mut mig_evt_rx,
        mig_handle,
        mut selected_display,
    } = setup;

    // 3) 主循环。
    // 起点取 `now` 而非 `now + HEARTBEAT_INTERVAL`：**首个 tick 因此立即到期**（起点已过去），
    // 会话一建立就发一次心跳，用户开窗即有读数，不必空等一个 [`HEARTBEAT_INTERVAL`]。
    let mut heartbeat = interval_at(Instant::now(), HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // 出站文件块：只在「有在途传输或有暂存块」时启用（否则该分支不被轮询，不产生空转）。
    let mut file_tick = interval_at(Instant::now(), CHUNK_PAUSE);
    file_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // QoS 反馈节拍：每秒一条 `QosFeedback`（驱动被控端 AIMD）+ 一次解码侧读数上报。
    // 起点取 `now + QOS_INTERVAL`：第一个样本要有一整秒的统计窗口才有意义。
    let mut qos_tick = interval_at(Instant::now() + QOS_INTERVAL, QOS_INTERVAL);
    qos_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // RTT 样本：发 `Heartbeat` 时把 `(发出时刻, t1_us)` 压入队列，收到 `HeartbeatAck` 时从队首
    // 弹出配对。`t1_us` 是本端单调时钟读数，用于估计两端时钟偏差（见 [`crate::clock`]）。
    //
    // 用队列而不是单个 `Option`：1s 探测在高 RTT 链路上会有多个心跳同时在途，单槽位会把迟到的
    // ack 与更新的心跳配错对。FIFO 配对最坏只让样本旧一个周期；上限 8 防止对端不应答时无限增长。
    let mut heartbeat_sent: VecDeque<(Instant, u64)> = VecDeque::new();
    // 时钟偏差估计状态：当前 offset + 对应的最小 RTT 样本。最小 RTT 样本直接覆盖，其余样本
    // 走 EMA（排队不对称会污染单次估计，最小 RTT 的那个样本污染最小）。
    let mut clock_sync: Option<(Duration, i64)> = None;
    // 最近一次收到 `HeartbeatAck` 的时刻：仅用于超时告警里区分「从未通过」与「刚刚断掉」，
    // 便于现场判断（不上线、不进协议）。
    let mut last_ack_at: Option<Instant> = None;
    // QoS/带宽采样状态（收码率窗口、带宽估计、到达抖动、RTT 与积压窗口计数等）。
    let mut qos = QosSampler::new();
    // 已上报给 UI 的编码尺寸（去重：`ScreenConfig` 与每个 `VideoPacket` 都会声明它）。
    let mut reported_dims: Option<(u32, u32)> = None;
    // 可靠层上一份快照（每秒求差 → `SessionStats::Transport`）。
    let mut last_transport: Option<ReliableSnapshot> = None;
    // 可靠层指标句柄。建立时取一次，但**迁移成功后必须换掉**：中继路径没有本端可靠层（`None`），
    // 切换到打洞路径后会多出一个。旧实现直接读 `config.reliable`，迁移后就永远看不到新路径的
    // 重传/乱序读数。切换时把 `last_transport` 一并清掉，避免跨流求差。
    let mut reliable_metrics = config.reliable.clone();
    // 迁移：本端角色与「值不值得迁」的初值。真正允许发起还要求 `current_path == Relay`
    // （迁移的目标就是脱离中继；打洞/直连会话不需要迁移）。
    let mig_role = migration.as_ref().map(|rt| rt.role);
    let mig_initial_relay = migration
        .as_ref()
        .is_some_and(|rt| rt.initial_path == TransportPath::Relay);
    // 当前数据面路径。初值取建立时报告的路径，`ReportPath` 动作执行后更新。
    let mut current_path = migration
        .as_ref()
        .map_or(TransportPath::Relay, |rt| rt.initial_path);
    // 迁移驱动节拍。只在迁移运行时存在时才创建（为 `None` 时不引入任何定时器）。
    let mut migrate_tick = migration.as_ref().map(|_| {
        let mut tick = interval_at(Instant::now() + MIGRATE_TICK, MIGRATE_TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        tick
    });
    // 最近一次收到画面帧的时刻（「长时间无帧」看门狗用）。
    let mut last_frame_at = Instant::now();
    // 无帧看门狗的分级自愈状态（方案 W7-2）：第 1 级请求关键帧 → 第 2 级重置解码链路 →
    // 第 3 级结束会话交给上层重连。它同时承担原 `last_keyframe_request_at` 的 3 s 限频。
    // 收到任何画面帧即清零（见 `FreezeWatchdog::on_frame`）。
    let mut freeze = FreezeWatchdog::default();
    // 主循环独占的「参考链已断」闸门：见 [`ChainGate`]。
    let mut chain = ChainGate::default();
    // 关键帧请求闸门（单飞 + 去重 + 重试）：见 [`KeyframeGate`]。**只有它**发 `RequestKeyframe`，
    // 解码任务只负责把「链断了 / IDR 解出来了」告诉主循环。
    let mut keyframe_gate = KeyframeGate::default();
    // 重试节拍：只在等待期间被轮询（`if keyframe_gate.is_waiting()`），空闲时不产生唤醒。
    let mut keyframe_tick = interval_at(
        Instant::now() + KEYFRAME_REQUEST_INTERVAL,
        KEYFRAME_REQUEST_INTERVAL,
    );
    keyframe_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // 被控端通告的 codec（收到 `CodecSelect` 之前为 `None`）。用于校验后续帧的声明。
    let mut selected_codec: Option<CodecId> = None;
    // 当前**用户意图**：是否希望转发声音。会话开始时取配置，之后由
    // `ControllerCommand::SetAudioEnabled` 改写。
    let mut audio_desired = config.audio_enabled;
    // 本会话是否已经发过 `SetAudioEnabled{true}`。它只用来保证「首次可用时自动请求一次」，
    // **绝不能拿 `audio_desired` 兼任**：静音会把意图置成 false，若自动请求也看这个标志，
    // 被控端回报 `enabled:false` 的那一刻就会被当成「还没请求过」而立刻重发 true——静音
    // 在一来一回后自行撤销（真机现象：点静音后图标闪一下就回到扬声器）。
    let mut audio_request_sent = false;
    let mut reason = String::from("会话结束");

    let result: RemoteResult<SessionEnd> = 'session: loop {
        tokio::select! {
            // 取消优先（`biased`）：收尾时 `cancel.cancel()` 与 `lock_cmd().take()` 是背靠背的两条
            // 语句，本循环下一次轮询时两个分支**同时就绪**，而默认的随机轮询会任选其一——于是同一次
            // 「用户主动挂断」有一半概率走下面 `recv() == None` 那条，被记成 `deliberate: false`。
            // 那个 `false` 正是断线自动重连的唯一判据，本端会去重连用户刚刚亲手结束的会话；发给对端的
            // `Bye.reason` 也会变成「会话命令通道已关闭」。`biased` 让取消分支恒定胜出，判定不再随机
            // （与 `send_cancellable` 同一手法，见 `crates/remote/src/signaling.rs` 的取消优先）。
            // 命令通道**单独**关闭（未取消）仍走原分支：那是上层异常丢弃，不是用户中断。
            biased;
            () = cancel.cancelled() => {
                "用户中断".clone_into(&mut reason);
                break Ok(SessionEnd { reason: reason.clone(), deliberate: true });
            }
            // 输入**优先于**定时器与读分支：UI 产生的按键抬起不能被心跳/QoS 的投递挡在后面。
            // `drain` 一次性取走整批并按入队顺序写出，因此「先移动、再按下」的先后关系不变；
            // 输入走控制队列（写任务里优先级最高的一档），可取消地等空位、绝不丢弃。
            () = input.notified(), if input.has_pending() => {
                // 诊断：最老一条事件在本地缓冲里等了多久（UI 线程 → 会话循环）。
                // 正常应接近 0；持续偏大说明会话循环被别的分支占住。
                let (events, oldest_wait) = input.drain_with_oldest_age();
                if latency::enabled() {
                    if let Some(wait) = oldest_wait {
                        latency::record(
                            &decode_shared.latency,
                            Stage::InputQueue,
                            u64::try_from(wait.as_micros()).unwrap_or(u64::MAX),
                        );
                    }
                }
                for event in events {
                    if let Err(err) = queues
                        .enqueue_ctrl(&cancel, SessionFrame::control(SessionMessage::Input(event)))
                        .await
                    {
                        break 'session Err(err);
                    }
                }
            }
            _ = heartbeat.tick() => {
                // 存活检测：队首是最老的未应答心跳。超过 `LIVENESS_TIMEOUT` 还没配对，说明链路
                // 已经断了（中继停转发但 TCP 未断、接收方零窗口时对端不会给我们任何错误）。
                // **必须在下面容量上限的 `pop_front` 之前判**——上限（8）大于超时对应的 4 个周期，
                // 正常配置挤不到队首，但把判据放在前面才不会在将来调参后悄悄把超时掩盖掉。
                // 队列空（还没发过心跳）时 `front()` 为 `None`，不判。
                if heartbeat_sent.front().is_some_and(|(sent, _)| sent.elapsed() >= LIVENESS_TIMEOUT) {
                    let last_ack_ms = last_ack_at
                        .map(|at| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX));
                    warn!(?last_ack_ms, "对端心跳超时（链路可能已中断），结束会话");
                    "对端心跳超时（链路可能已中断）".clone_into(&mut reason);
                    break Ok(SessionEnd { reason: reason.clone(), deliberate: false });
                }
                // FIFO 配对：迟到的 ack 认领最老的未应答心跳，而不是最新那个。
                if heartbeat_sent.len() >= HEARTBEAT_SENT_CAP {
                    heartbeat_sent.pop_front();
                }
                let t1_us = now_us();
                heartbeat_sent.push_back((Instant::now(), t1_us));
                if let Err(err) = queues
                    .enqueue_ctrl(
                        &cancel,
                        SessionFrame::control(SessionMessage::Heartbeat { t1_us }),
                    )
                    .await
                {
                    break Err(err);
                }
            }
            _ = qos_tick.tick() => {
                if let Err(err) = publish_periodic_qos(
                    &config,
                    &mut queues,
                    &cancel,
                    decode_queue.as_ref(),
                    decode_shared.as_ref(),
                    reliable_metrics.as_ref(),
                    &mut last_transport,
                    &mut qos,
                )
                .await
                {
                    break Err(err);
                }
                match tick_freeze_watchdog(
                    &config,
                    &mut queues,
                    &cancel,
                    decode_queue.as_ref(),
                    &mut freeze,
                    last_frame_at,
                    selected_display,
                    &mut chain,
                    &mut keyframe_gate,
                )
                .await
                {
                    Ok(None) => {}
                    Ok(Some(end)) => {
                        end.reason.clone_into(&mut reason);
                        break Ok(end);
                    }
                    Err(err) => break Err(err),
                }
            }
            maybe_cmd = cmd_rx.recv() => {
                // 发送端被 drop = 会话已被上层收走，按正常结束处理。**不能 `continue`**：已关闭的
                // `mpsc::Receiver::recv()` 每次都立刻返回 `Ready(None)`，继续轮询会 100% 空转。
                let Some(cmd) = maybe_cmd else {
                    "会话命令通道已关闭".clone_into(&mut reason);
                    break Ok(SessionEnd { reason: reason.clone(), deliberate: false });
                };
                match cmd {
                    ControllerCommand::Input(event) => {
                        // 兼容入口（无 UI 的调用方仍可经命令通道投递输入）。生产路径走
                        // `InputBuffer`，两者最终都进控制队列。
                        if let Err(err) = queues
                            .enqueue_ctrl(&cancel, SessionFrame::control(SessionMessage::Input(event)))
                            .await
                        {
                            break Err(err);
                        }
                    }
                    ControllerCommand::SelectDisplay(display) => {
                        if let Err(err) = queues
                            .enqueue_ctrl(
                                &cancel,
                                SessionFrame::control(SessionMessage::SelectDisplay { display }),
                            )
                            .await
                        {
                            break Err(err);
                        }
                        // 记住当前观看的显示器：`RequestKeyframe` 要指名道姓（被控端只认自己正在
                        // 采集的那台）。
                        selected_display = display;
                    }
                    ControllerCommand::SetQuality(preset) => {
                        if let Err(err) = queues
                            .enqueue_ctrl(
                                &cancel,
                                SessionFrame::control(SessionMessage::SetQuality { preset }),
                            )
                            .await
                        {
                            break Err(err);
                        }
                    }
                    ControllerCommand::SetFrameRate(fps) => {
                        if let Err(err) = queues
                            .enqueue_ctrl(
                                &cancel,
                                SessionFrame::control(SessionMessage::SetFrameRate { fps }),
                            )
                            .await
                        {
                            break Err(err);
                        }
                        // 同时告知解码任务更新 operating-rate/PTS 节奏（Android MediaCodec
                        // 按期望帧率选解码性能档位；120 档位沿用 60 档配置会掉到 ~90 fps）。
                        let _ = decode_queue.push(DecodeJob::SetFrameRate(u32::from(fps)));
                    }
                    ControllerCommand::Clipboard(text) => {
                        if let Err(err) = queues
                            .enqueue_ctrl(&cancel, SessionFrame::control(SessionMessage::Clipboard { text }))
                            .await
                        {
                            break Err(err);
                        }
                    }
                    ControllerCommand::ClipboardRequest => {
                        if let Err(err) = queues
                            .enqueue_ctrl(&cancel, SessionFrame::control(SessionMessage::ClipboardRequest))
                            .await
                        {
                            break Err(err);
                        }
                    }
                    ControllerCommand::LockScreen => {
                        // v7 的锁屏是控制帧，走控制队列（与其它小控制消息同一优先级）。
                        if let Err(err) = queues
                            .enqueue_ctrl(&cancel, SessionFrame::control(SessionMessage::LockScreen))
                            .await
                        {
                            break Err(err);
                        }
                    }
                    ControllerCommand::SetAudioEnabled { enabled } => {
                        audio_desired = enabled;
                        if enabled {
                            // 显式请求过了；此后被控端的 `enabled:false`（设备故障/本地否决）
                            // 不再触发自动请求，避免和用户/对端拉锯。
                            audio_request_sent = true;
                        }
                        if let Err(err) = queues
                            .enqueue_ctrl(
                                &cancel,
                                SessionFrame::control(SessionMessage::SetAudioEnabled { enabled }),
                            )
                            .await
                        {
                            break Err(err);
                        }
                    }
                    ControllerCommand::File(cmd) => match transfer.on_command(cmd).await {
                        // 按 `outbound_class` 分流：Chunk/Done/Error 走 file（可暂存），其余走控制队列。
                        Ok(Some(msg)) => {
                            if let Err(err) = queues
                                .dispatch_frame(&cancel, SessionFrame::file(msg))
                                .await
                            {
                                break Err(err);
                            }
                        }
                        Ok(None) => {}
                        Err(err) => warn!(error = %err, "文件操作发起失败"),
                    },
                    ControllerCommand::Ping => {
                        // 已有在途样本时不打扰：否则会多一条在途心跳，让用户此刻想要的读数被推迟。
                        if heartbeat_sent.is_empty() {
                            let t1_us = now_us();
                            heartbeat_sent.push_back((Instant::now(), t1_us));
                            if let Err(err) = queues
                                .enqueue_ctrl(
                                    &cancel,
                                    SessionFrame::control(SessionMessage::Heartbeat { t1_us }),
                                )
                                .await
                            {
                                break Err(err);
                            }
                        }
                    }
                    ControllerCommand::SetVideoPaused(paused) => {
                        let was_paused = decode_shared.paused.swap(paused, Ordering::Relaxed);
                        if paused && !was_paused {
                            // 暂停：参考链作废（暂停期间丢弃一切画面包/补丁，见
                            // `IngestPipeline`），等恢复时重新请求关键帧。
                            chain.on_drop();
                        } else if !paused && was_paused {
                            // 恢复：请求一张关键帧，窗口重开后从那张 IDR 整帧重建画面。
                            if let Some(request) = keyframe_gate.on_break(
                                selected_display,
                                KeyframeReason::Manual,
                                Instant::now(),
                            ) {
                                if let Err(err) = dispatch_keyframe_request(
                                    &mut queues,
                                    &cancel,
                                    &config.stats,
                                    request,
                                )
                                .await
                                {
                                    break 'session Err(err);
                                }
                            }
                        }
                    }
                    ControllerCommand::MigrateNow => {
                        // 手动「立即尝试 P2P」：忽略首次延迟与退避，但仍在空闲且**确实走中继**时
                        // 才发起（打洞/直连会话没有可迁移的目标）。
                        let migrate_ok = migration.is_some()
                            && mig_initial_relay
                            && current_path == TransportPath::Relay;
                        if migrate_ok {
                            if let Some(machine) = machine.as_mut() {
                                let now = Instant::now();
                                let actions = machine.force_start(now);
                                if let Err(err) = run_migration_actions(
                                    actions,
                                    migration.as_ref(),
                                    mig_handle.as_ref(),
                                    mig_evt_tx.as_ref(),
                                    &mut queues,
                                    &cancel,
                                    &mut current_path,
                                    &mut reliable_metrics,
                                    &mut last_transport,
                                )
                                .await
                                {
                                    break Err(err);
                                }
                            }
                        } else {
                            debug!("当前不在中继路径或未启用迁移，忽略手动迁移请求");
                        }
                    }
                }
            }
            // 解码任务的通知：参考链断了（需要一张 IDR）/ 关键帧已解出（等待结束）。
            // `notice_tx` 常驻于本函数 → `recv()` 不会返回 `None`，本分支只在真有事件时触发。
            // 原因只进管理面（进程内上报），线上 `RequestKeyframe` 仍只有 `display` 一个字段。
            Some(notice) = notice_rx.recv() => {
                match notice {
                    DecodeNotice::Broken { display, reason } => {
                        // 解码侧发现参考链断了：闸门立刻开始丢后续 P 帧（直到下一张关键帧
                        // **入队**为止，见 [`ChainGate`]），并按 [`KeyframeGate`] 的去重/重试
                        // 规则决定现在要不要真的发一次请求。
                        //
                        // 但队列里**已经排着**一张关键帧时不能关闸门：那条通知已经过时
                        // （关键帧一到就恢复），关上去反而会一直关到下一张关键帧*入队*，
                        // 把「一张 IDR 就能恢复」拖成两次 IDR。
                        if !decode_queue.has_keyframe() {
                            chain.on_drop();
                        }
                        if let Some(request) = keyframe_gate.on_break(display, reason, Instant::now()) {
                            if let Err(err) =
                                dispatch_keyframe_request(&mut queues, &cancel, &config.stats, request)
                                    .await
                            {
                                break 'session Err(err);
                            }
                        }
                    }
                    // 只有参考链确实恢复才算结束等待：`Satisfied` 可能来自闸门关闭之前
                    // 就已取出的那张 IDR（见 [`KeyframeGate::satisfied`]）。
                    DecodeNotice::Satisfied => keyframe_gate.satisfied(chain.is_broken()),
                }
            }
            // 等待 IDR 期间的定时重试：**保证只要还在等就一定有请求在路上**。
            //
            // 旧实现把重试放在解码任务里（`kf_tick`），而解码任务正卡在几百毫秒的
            // `spawn_blocking` 里，重试被一起挡住；主循环侧又有三个互不相干的限频器，
            // 请求被任何一个吞掉都没有人补发。现在只有 [`KeyframeGate`] 一处状态。
            //
            // 分支带 `if` 守卫：不等待时不轮询该 interval（不产生空闲唤醒）。
            _ = keyframe_tick.tick(), if keyframe_gate.is_waiting() => {
                if let Some(request) = keyframe_gate.on_tick(Instant::now()) {
                    if let Err(err) =
                        dispatch_keyframe_request(&mut queues, &cancel, &config.stats, request).await
                    {
                        break 'session Err(err);
                    }
                }
            }
            // 文件块生产**永不阻塞主循环**：先补投暂存区，再在 file 队列确实有空位时才读下一块。
            // `dispatch_frame` 对 File 类只做 `try_send`（满了留暂存区），绝不 `.await` 空位，
            // 因此上传/下载期间画面读取、输入与心跳都不会被文件传输堵住。
            _ = file_tick.tick(), if transfer.has_outgoing() || queues.has_staged_file() => {
                if let Err(err) = queues.drain_file() {
                    break Err(err);
                }
                if queues.file_has_room() && transfer.has_outgoing() {
                    match transfer.next_outbound().await {
                        Ok(Some(msg)) => {
                            if let Err(err) = queues
                                .dispatch_frame(&cancel, SessionFrame::file(msg))
                                .await
                            {
                                break Err(err);
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            warn!(error = %err, "文件读取失败，中断该次传输");
                            // 回发 `FileError`：发送方不再有 chunk 流动，对端的 `Incoming` 会一直挂着。
                            if let Err(send_err) =
                                send_file_errors(&mut queues, &cancel, transfer.abort_all(&err.to_string())).await
                            {
                                break Err(send_err);
                            }
                        }
                    }
                }
            }
            // 会话内路径迁移：周期 tick（到点自动尝试 + 各状态超时）。仅在**会话仍在中继上**
            // 时启用——迁移的目标就是脱离中继，打洞/直连会话无需尝试。
            () = tick_migrate(&mut migrate_tick),
                if match mig_role {
                    Some(Role::Controller) => {
                        mig_initial_relay
                            && current_path == TransportPath::Relay
                            // 只在「还在等下一次尝试」或「有进行中的尝试」时 tick；一次都
                            // 不重试的空闲态（失败已退避/次数用尽）不再产生 200 ms 唤醒。
                            && machine.as_ref().is_some_and(|m| {
                                !m.is_done() && (m.next_attempt_at().is_some() || !m.is_idle())
                            })
                    }
                    // 被控端没有「自动发起」，但仍要 tick 来判各状态的超时；空闲时一律不碰
                    // （否则 `on_tick` 会在空闲态替它「发起」一次，见 `MigrateMachine::on_tick`）。
                    Some(Role::Controlled) => {
                        machine.as_ref().is_some_and(|m| !m.is_idle() && !m.is_done())
                    }
                    None => false,
                } =>
            {
                let now = Instant::now();
                let actions = machine.as_mut().map_or_else(Vec::new, |m| m.on_tick(now));
                if let Err(err) = run_migration_actions(
                    actions,
                    migration.as_ref(),
                    mig_handle.as_ref(),
                    mig_evt_tx.as_ref(),
                    &mut queues,
                    &cancel,
                    &mut current_path,
                    &mut reliable_metrics,
                    &mut last_transport,
                )
                .await
                {
                    break Err(err);
                }
            }
            // 迁移建立任务 / 写任务的事件（进程内，不上线）。
            Some(ev) = recv_migrate_event(&mut mig_evt_rx), if migration.is_some() => {
                let now = Instant::now();
                let actions = machine
                    .as_mut()
                    .map_or_else(Vec::new, |m| m.on_event(ev, now));
                if let Err(err) = run_migration_actions(
                    actions,
                    migration.as_ref(),
                    mig_handle.as_ref(),
                    mig_evt_tx.as_ref(),
                    &mut queues,
                    &cancel,
                    &mut current_path,
                    &mut reliable_metrics,
                    &mut last_transport,
                )
                .await
                {
                    break Err(err);
                }
            }
            incoming = reader.next() => {
                match incoming {
                    Some(Ok(frame)) => {
                        // 迁移消息优先：六个 `Path*` 变体只由状态机消费，其余原样落到下面的既有
                        // 处理。动作在这里**同步执行**——`ActivateRead` 必须在本轮 `reader.next()`
                        // 之前生效，否则下一次读还会从旧流取值（对端已经切到新流上写了）。
                        if let Some(machine) = machine.as_mut() {
                            let now = Instant::now();
                            if let Some(actions) = machine.on_message(&frame.message, now) {
                                if let Err(err) = run_migration_actions(
                                    actions,
                                    migration.as_ref(),
                                    mig_handle.as_ref(),
                                    mig_evt_tx.as_ref(),
                                    &mut queues,
                                    &cancel,
                                    &mut current_path,
                                    &mut reliable_metrics,
                                    &mut last_transport,
                                )
                                .await
                                {
                                    break Err(err);
                                }
                                continue;
                            }
                        }
                        match frame.message {
                        SessionMessage::VideoPacket {
                            display,
                            seq,
                            codec,
                            flags,
                            width,
                            height,
                            data,
                            capture_ts_us,
                        } => {
                            let mut ctx = IngestPipeline {
                                config: &config,
                                queues: &mut queues,
                                cancel: &cancel,
                                decode_queue: decode_queue.as_ref(),
                                decode_shared: decode_shared.as_ref(),
                                freeze: &mut freeze,
                                last_frame_at: &mut last_frame_at,
                                chain: &mut chain,
                                keyframe_gate: &mut keyframe_gate,
                                reported_dims: &mut reported_dims,
                                selected_codec,
                                qos: &mut qos,
                                paused: decode_shared.paused.load(Ordering::Relaxed),
                            };
                            if let Err(err) = ctx
                                .on_video_packet(
                                    display,
                                    seq,
                                    codec,
                                    flags,
                                    width,
                                    height,
                                    data,
                                    capture_ts_us,
                                )
                                .await
                            {
                                break Err(err);
                            }
                        }
                        // `display` 会与 tracing 宏展开里引入的 `field::display` 撞名，故绑定名用 monitor。
                        SessionMessage::RegionUpdate {
                            display: monitor,
                            width,
                            height,
                            rects,
                            capture_ts_us,
                        } => {
                            let mut ctx = IngestPipeline {
                                config: &config,
                                queues: &mut queues,
                                cancel: &cancel,
                                decode_queue: decode_queue.as_ref(),
                                decode_shared: decode_shared.as_ref(),
                                freeze: &mut freeze,
                                last_frame_at: &mut last_frame_at,
                                chain: &mut chain,
                                keyframe_gate: &mut keyframe_gate,
                                reported_dims: &mut reported_dims,
                                selected_codec,
                                qos: &mut qos,
                                paused: decode_shared.paused.load(Ordering::Relaxed),
                            };
                            if let Err(err) = ctx
                                .on_region_update(monitor, width, height, rects, capture_ts_us)
                                .await
                            {
                                break Err(err);
                            }
                        }
                        // `display` 会与 tracing 宏展开里引入的 `field::display` 撞名，故绑定名用 monitor。
                        SessionMessage::ScreenConfig { display: monitor, codec, width, height } => {
                            // 编码尺寸/codec 的通告。解码器本身能在关键帧处跟随分辨率变化
                            // （由 `video` 的单测锁定），故这里只记录、不重建。
                            if selected_codec.is_some_and(|selected| selected != codec) {
                                debug!(monitor, ?codec, ?selected_codec, "ScreenConfig codec 与已选 codec 不一致");
                            }
                            if reported_dims != Some((width, height)) {
                                reported_dims = Some((width, height));
                                config.stats.report(SessionStats::EncodeDims { width, height });
                            }
                            debug!(monitor, ?codec, width, height, "收到屏幕配置");
                        }
                        SessionMessage::CodecSelect { codec } => {
                            // 被控端在开始出帧前通告最终 codec（运行时回退时也可能在会话中重发，
                            // 见 `CodecSelect` 文档）。本端必须真的能解它；否则继续解码只会每帧
                            // 失败并无限请求关键帧，不如明确报协议错误。
                            let missing = match codec {
                                CodecId::H264 => config.h264_decoder_factory.is_none(),
                                CodecId::H265 => config.h265_decoder_factory.is_none(),
                                CodecId::Vp9 => false,
                            };
                            if missing {
                                break Err(RemoteError::Codec(format!(
                                    "被控端选择了本端未提供的 {codec:?} 编解码器"
                                )));
                            }
                            if selected_codec != Some(codec) {
                                // 换 codec 意味着参考链作废：解码任务会重置解码器并等关键帧。
                                selected_codec = Some(codec);
                                if matches!(
                                    decode_queue.push(DecodeJob::SelectCodec(codec)),
                                    PushOutcome::Closed
                                ) {
                                    break Err(RemoteError::Platform(
                                        "画面解码任务已结束".to_owned(),
                                    ));
                                }
                                // 换 codec 后解码器是新的，下一张关键帧之前不能解码任何 P 帧。
                                chain.on_drop();
                                // A1：协商结果上报本端 UI（角标显示 codec）。
                                config.stats.report(SessionStats::Codec { codec });
                            }
                            info!("编解码协商完成（控制器） codec={codec:?}");
                        }
                        SessionMessage::RequestKeyframe { .. } => {
                            // 该变体只应由**控制器**发出；收到即说明对端实现异常。
                            debug!("控制器收到 RequestKeyframe，忽略");
                        }
                        SessionMessage::QosFeedback { .. } => {
                            // 该变体只应由**控制器**发出；收到即说明对端实现异常。
                            debug!("控制器收到 QosFeedback，忽略");
                        }
                        SessionMessage::DisplayList(list) => sink.on_displays(list),
                        SessionMessage::Clipboard { text } => sink.on_clipboard(text),
                        SessionMessage::ClipboardRequest => {
                            // 引擎里**没有**任何路径会让被控端发出该请求（它只负责应答），且控制器
                            // 侧根本没有 `Clipboard` 实现可应答。收到即说明对端实现异常，记一条日志。
                            debug!("控制器收到 ClipboardRequest，但控制器不实现剪贴板应答，忽略");
                        }
                        SessionMessage::Heartbeat { .. } => {
                            // 本端是**应答方**：t2 = 收到时刻、t3 = 发出时刻（都是本端单调时钟）。
                            // 发起方用 t1..t4 估计两端时钟偏差（见 [`crate::clock`]）。
                            let t2_us = now_us();
                            let ack = SessionMessage::HeartbeatAck {
                                t2_us,
                                t3_us: now_us(),
                            };
                            if let Err(err) = queues
                                .enqueue_ctrl(&cancel, SessionFrame::control(ack))
                                .await
                            {
                                break Err(err);
                            }
                        }
                        SessionMessage::HeartbeatAck { t2_us, t3_us } => {
                            let now = Instant::now();
                            let t4_us = now_us();
                            last_ack_at = Some(now);
                            if let Some((sent, t1_us)) = heartbeat_sent.pop_front() {
                                if let Some(rtt) = trusted_rtt(sent, now) {
                                    // 存一份毫秒读数：`QosFeedback` 要用它填 `rtt_ms`。
                                    qos.last_rtt_ms =
                                        Some(u32::try_from(rtt.as_millis()).unwrap_or(u32::MAX));
                                    config.stats.report(SessionStats::Rtt(rtt));
                                    // 时钟偏差：最小 RTT 样本直接覆盖（排队最少的那个最可信），
                                    // 其余样本走 1/8 EMA。偏差未知时先落最小 RTT 样本。
                                    let sample = clock_offset_us(t1_us, t2_us, t3_us, t4_us);
                                    let offset = match clock_sync {
                                        None => {
                                            clock_sync = Some((rtt, sample));
                                            sample
                                        }
                                        Some((min_rtt, _old)) if rtt <= min_rtt => {
                                            clock_sync = Some((rtt, sample));
                                            sample
                                        }
                                        Some((min_rtt, old)) => {
                                            let smoothed = i64::try_from(
                                                (i128::from(old) * 7 + i128::from(sample)) / 8,
                                            )
                                            .unwrap_or(old);
                                            clock_sync = Some((min_rtt, smoothed));
                                            smoothed
                                        }
                                    };
                                    decode_shared
                                        .clock_offset_us
                                        .store(offset, Ordering::Relaxed);
                                }
                            }
                        }
                        // 被控端每秒上报的整机遥测：只进 UI（不参与任何控制决策）。
                        SessionMessage::HostStats(host) => {
                            config.stats.report(SessionStats::Host(Box::new(host)));
                        }
                        // 远端光标形状：交给 UI 决定是否跟随（只有完全控制模式会应用；
                        // `Hidden` / `Unknown` 显示默认箭头）。不影响会话本身。
                        SessionMessage::CursorShape { shape } => sink.on_cursor(shape),
                        SessionMessage::Bye { reason: r } => {
                            reason = r;
                            break Ok(SessionEnd { reason: reason.clone(), deliberate: true });
                        }
                        file @ (SessionMessage::FileList { .. }
                        | SessionMessage::FileListRequest { .. }
                        | SessionMessage::FileDownloadRequest { .. }
                        | SessionMessage::FileUploadRequest { .. }
                        | SessionMessage::FileAccept { .. }
                        | SessionMessage::FileChunk { .. }
                        | SessionMessage::FileDone { .. }
                        | SessionMessage::FileError { .. }) => {
                            match transfer.on_message(file).await {
                                Ok(replies) => {
                                    let mut write_err = None;
                                    for reply in replies {
                                        // `FileDone`/`FileError`/数据块按分类走 file 队列（可暂存），
                                        // 其余小消息走控制队列；两条队列各自保序。
                                        if let Err(err) = queues
                                            .dispatch_frame(&cancel, SessionFrame::file(reply))
                                            .await
                                        {
                                            write_err = Some(err);
                                            break;
                                        }
                                    }
                                    if let Some(err) = write_err {
                                        break Err(err);
                                    }
                                }
                                Err(err) => {
                                    // 本地落盘失败：这次传输已不可信，报错并中断它，会话本身继续。
                                    warn!(error = %err, "文件接收失败，中断该次传输");
                                    if let Err(send_err) =
                                        send_file_errors(&mut queues, &cancel, transfer.abort_all(&err.to_string())).await
                                    {
                                        break Err(send_err);
                                    }
                                }
                            }
                        }
                        // 被控端音频状态：先交给 UI/播放端，再决定是否请求采集。
                        SessionMessage::AudioStatus {
                            enabled,
                            available,
                            reason: audio_reason,
                            codec,
                            sample_rate,
                            channels,
                            bitrate_kbps,
                        } => {
                            let state = AudioState {
                                enabled,
                                available,
                                reason: audio_reason,
                                codec,
                                sample_rate,
                                channels,
                                bitrate_kbps,
                            };
                            if let Some(audio) = config.audio.as_ref() {
                                audio.on_status(&state);
                            }
                            config.stats.report(SessionStats::Audio(state.clone()));
                            let should_request = should_auto_request_audio(
                                available,
                                enabled,
                                audio_desired,
                                audio_request_sent,
                                config.mode,
                            );
                            if should_request {
                                audio_request_sent = true;
                                if let Err(err) = queues
                                    .enqueue_ctrl(
                                        &cancel,
                                        SessionFrame::control(SessionMessage::SetAudioEnabled {
                                            enabled: true,
                                        }),
                                    )
                                    .await
                                {
                                    break Err(err);
                                }
                            }
                        }
                        SessionMessage::AudioPacket {
                            seq,
                            capture_ts_us,
                            data,
                        } => {
                            if let Some(audio) = config.audio.as_ref() {
                                audio.on_packet(ReceivedAudio {
                                    seq,
                                    capture_ts_us,
                                    data,
                                });
                            }
                        }
                        other => debug!(?other, "控制器收到未处理的消息"),
                        }
                    }
                    Some(Err(err)) => break Err(RemoteError::Codec(err.to_string())),
                    None => {
                        "对端已关闭连接".clone_into(&mut reason);
                        break Ok(SessionEnd { reason: reason.clone(), deliberate: false });
                    }
                }
            }
        }
    };

    // 取消也可能发生在某个 `send_cancellable` 里（对端停读、写缓冲填满时）：统一按「用户中断」
    // 正常收尾，与上面的 `cancel` 分支语义一致。
    let result = match result {
        Err(RemoteError::Cancelled) => {
            "用户中断".clone_into(&mut reason);
            Ok(SessionEnd {
                reason: reason.clone(),
                deliberate: true,
            })
        }
        other => other,
    };

    // 4) 收尾：尽力通知对端（限时，见 `BYE_TIMEOUT`），并把在途传输标记为失败（UI 不能停在 99%）。
    //    这里**不必**回发 `abort_all` 的 `FileError`——`Bye` 马上就到，对端收尾时同样会清掉自己
    //    的在途传输。
    //
    //    `Bye` 走 close 通道（写任务里最高优先级、不理会取消）；随后丢弃普通队列的发送端，
    //    写任务在写出 `Bye` 后自然退出。给它一个上界：写任务可能正卡在停读的对端上，超时即
    //    abort（丢弃写半边 = 关闭 socket）。
    finish_controller_session(
        queues,
        writer_task,
        decode_queue.as_ref(),
        decode_task,
        &mut transfer,
        &sink,
        &reason,
    )
    .await;
    result
}

/// 控制器 `CodecOffer.h265_444` 的判定：受 H.265 请求偏好开关与解码器工厂能力共同约束。
///
/// 请求偏好关闭（或环境变量强制关闭 H.265）时一律不声明，避免被控端选到用户已禁用的 HEVC；
/// 注意它只是**能力声明**，是否真的走 4:4:4 还要看 `CodecOffer.want_444`（[`ControllerConfig::prefer_444`]）
/// 以及被控端的 `allow_444`。
fn offer_h265_444(prefer_h265: bool, factory: Option<&Arc<dyn VideoDecoderFactory>>) -> bool {
    prefer_h265 && factory.is_some_and(|factory| factory.supports_h265_444())
}

/// 构造控制器握手后发出的 [`SessionMessage::CodecOffer`]：本端解码能力 + 本会话的请求偏好。
///
/// - `h264` / `vp9`：解码能力；`vp9` 恒为 `true`（内置实现）。
/// - `h265`：请求优先 H.265（[`ControllerConfig::prefer_h265`]）且注入了 H.265 解码器。
/// - `h265_444`：同上且工厂声明支持 4:4:4（见 [`offer_h265_444`]）。
/// - `want_444`：文字优先 4:4:4 请求（[`ControllerConfig::prefer_444`]）；被控端只有自身
///   `allow_444` 打开时才理会，否则按普通优先级协商。
fn codec_offer(config: &ControllerConfig) -> SessionMessage {
    SessionMessage::CodecOffer {
        h264: config.h264_decoder_factory.is_some(),
        vp9: true,
        h265: config.prefer_h265 && config.h265_decoder_factory.is_some(),
        // HEVC 4:4:4 解码能力：受同一个 H.265 偏好开关约束；解码器工厂自己做真实探测。
        h265_444: offer_h265_444(config.prefer_h265, config.h265_decoder_factory.as_ref()),
        // 文字优先 4:4:4 是**控制端的请求偏好**；被控端未开 `allow_444` 时自行忽略。
        want_444: config.prefer_444,
    }
}

/// 控制器收到一条 `AudioStatus` 后是否应**自动**请求开始转发。纯函数，便于单测。
///
/// 只做**一次性**自动请求（`request_sent` 一旦置位就不再重发）。这一点是硬约束，不是优化：
/// 用户点静音会把「意图」置成 false，被控端随后回报 `enabled:false`；若自动请求只看意图而
/// 不看「已经请求过」，这条回报就会被当成「还没开始」而立刻重发 `SetAudioEnabled{true}`，
/// 静音在一个来回后自行撤销（真机现象：图标闪一下就回到扬声器）。
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "四个独立的二值条件正是一张真值表，换成枚举只会让调用点更绕"
)]
fn should_auto_request_audio(
    available: bool,
    enabled: bool,
    desired: bool,
    request_sent: bool,
    mode: RemoteMode,
) -> bool {
    available && desired && !enabled && !request_sent && mode != RemoteMode::FileTransfer
}

#[cfg(test)]
mod tests;
