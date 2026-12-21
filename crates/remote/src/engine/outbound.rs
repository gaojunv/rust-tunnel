//! 出站写侧：五档优先级队列、写任务与画面分块 pacing。
//!
//! 写半边由独立写任务 [`writer_loop`] 独占，主循环只投递帧。队列按优先级分成五档，写任务用
//! `select! { biased; ... }` 固定按 **close → ctrl → audio → screen → file** 取帧：
//!
//! - **close**：收尾 `Bye`，无界通道，最高优先，不理会取消令牌；
//! - **ctrl**（深度 [`CTRL_QUEUE`]）：心跳/输入/QoS/剪贴板/文件协议小消息，可取消地等、绝不丢；
//! - **audio**（深度 [`AUDIO_QUEUE`]）：`AudioPacket`，只 `try_send`，满则丢最新包；
//! - **screen**（深度 [`SCREEN_QUEUE`]）：`VideoPacket`/`RegionUpdate`/`ScreenConfig`，可取消地等、绝不丢；
//! - **file**（深度 [`FILE_QUEUE`]）：`FileChunk` 及其收尾。主循环**只在有容量时**用 `try_send`
//!   投递，满了就留在 `file_staging` 下一拍重试——文件分块的生产**永不阻塞主循环**。
//!
//! [`link_closed`] 是「出站写任务已结束（链路断开）」的会话级错误，发送端据此把它映射成
//! `RemoteError::Io`；取消语义由 [`send_cancellable`] 统一处理。

use crate::error::{RemoteError, RemoteResult};
use crate::latency::{self, LatencyWindow, Stage};
use crate::migrate::{MigrateEvent, MigrateHandle};
use crate::session::{SessionCodec, SessionFrame, SessionMessage, VIDEO_FLAG_KEYFRAME};
use crate::transport::BoxDuplex;
use futures_util::SinkExt as _;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::codec::FramedWrite;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

/// 收尾 `Bye` 的发送上限。对端可能已停读（写缓冲满），不加限时会让 teardown 永久卡住；`Bye`
/// 只是尽力通知，超时丢弃即可。
pub(crate) const BYE_TIMEOUT: Duration = Duration::from_secs(2);

/// 控制队列深度。
///
/// 控制帧只有几十字节，32 深足以吸收突发，同时把写侧被卡住时的等待时间压在很小量级。
pub(crate) const CTRL_QUEUE: usize = 32;

/// 画面队列深度。
///
/// 这是**编码之后、绝不可丢弃**的队列（见模块文档的丢弃策略），所以它的深度**直接等于链路
/// 上的常驻排队延迟**：`深度 / fps`。4 深在 30 fps 下就是 133 ms 的稳态排队——链路吞吐一旦
/// 接近编码输出码率（QoS 闭环的目标正是如此），队列会长期装满，用户按一次键要等它排空。
///
/// 2 深把这段压到 66 ms，同时仍能吸收一次采集/心跳的抖动。**不必担心丢帧**：背压出口在
/// **编码之前**（编码队列满就跳过这一帧，等价降帧率，语义合法），所以队列浅只是让「编码前
/// 丢帧」更早发生，而不是让已编码的 P 帧丢失（那会断参考链）。
pub(crate) const SCREEN_QUEUE: usize = 2;

/// 文件队列深度。
///
/// 只放 `FileChunk`（[`crate::transfer::CHUNK_SIZE`] = 16 KiB）及其收尾，2 块 ≈ 32 KiB 在途。
/// 主循环只在有空位时取下一块，队列容量就是这个方向唯一的背压。
pub(crate) const FILE_QUEUE: usize = 2;

/// 音频队列深度。
///
/// 音频帧 20 ms、约 270 B；8 深 = 160 ms 的抖动吸收窗口。**满则丢最新包**（播放侧用
/// Opus PLC 抹平），绝不阻塞主循环、也不与画面抢队头——音频排在 ctrl 之后、screen 之前，
/// 因为它的时延比画面更敏感，而 96 kbps 的体量不可能饿死画面。
pub(crate) const AUDIO_QUEUE: usize = 8;

/// 音频写侧判定「陈旧积压」的队列深度（含当前取出的这一包）。
///
/// 4 包 × 20 ms = 80 ms：正常调度抖动攒下 2–3 包时不丢（照常按序写），达到它说明写任务
/// 被大画面帧/背压占住了一段，此时只保留最新包（见 [`writer_loop`] 的 audio 分支）。
const AUDIO_STALE_BACKLOG: usize = 4;

/// 出站写队列的优先级分类（**控制器与被控端共用**）。
///
/// 分类是纯函数 [`outbound_class`] 的唯一职责：新增 [`SessionMessage`] 变体时，那个 `match`
/// 会因未覆盖而编译失败——避免新消息悄悄落进错误的队列。丢/不丢、能不能 `.await`、会不会
/// 打断参考链，全由类别决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutboundClass {
    /// 收尾 `Bye`：最高优先级，走独立无界通道，不理会取消令牌。
    Close,
    /// 小而敏感的控制帧：可取消地等空位，**绝不丢**。
    Control,
    /// 画面数据（`VideoPacket` / `RegionUpdate` / `ScreenConfig`）：可取消地等空位，**绝不丢**。
    Screen,
    /// 音频数据（`AudioPacket`）：只 `try_send`，满则**丢最新包**（播放侧 PLC 抹平）。
    Audio,
    /// 文件数据块与收尾（`FileChunk` / `FileDone` / `FileError`）：只用 `try_send`，满则暂存。
    File,
}

/// 把一条会话消息归入出站队列类别（纯函数，机械锁见单测）。
///
/// 两个容易归错的点：
/// - `ScreenConfig` 必须与 `VideoPacket` 同队列（它要排在第一个画面包之前）；
/// - `FileDone`/`FileError` 必须排在所有 `FileChunk` 之后，故与数据块同走 file 队列；
///   其余文件协议小消息（列目录/请求/受理）没有数据面顺序约束，走控制队列。
#[must_use]
pub(crate) fn outbound_class(msg: &SessionMessage) -> OutboundClass {
    match msg {
        SessionMessage::Bye { .. } => OutboundClass::Close,
        SessionMessage::VideoPacket { .. }
        | SessionMessage::RegionUpdate { .. }
        | SessionMessage::ScreenConfig { .. } => OutboundClass::Screen,
        SessionMessage::AudioPacket { .. } => OutboundClass::Audio,
        SessionMessage::FileChunk { .. }
        | SessionMessage::FileDone { .. }
        | SessionMessage::FileError { .. } => OutboundClass::File,
        SessionMessage::Hello { .. }
        | SessionMessage::HelloAck { .. }
        | SessionMessage::Input(_)
        | SessionMessage::SelectDisplay { .. }
        | SessionMessage::SetQuality { .. }
        | SessionMessage::Clipboard { .. }
        | SessionMessage::ClipboardRequest
        | SessionMessage::DisplayList(_)
        | SessionMessage::Heartbeat { .. }
        | SessionMessage::HeartbeatAck { .. }
        | SessionMessage::FileListRequest { .. }
        | SessionMessage::FileList { .. }
        | SessionMessage::FileDownloadRequest { .. }
        | SessionMessage::FileUploadRequest { .. }
        | SessionMessage::FileAccept { .. }
        | SessionMessage::RequestKeyframe { .. }
        | SessionMessage::QosFeedback { .. }
        | SessionMessage::CodecOffer { .. }
        | SessionMessage::CodecSelect { .. }
        | SessionMessage::SetFrameRate { .. }
        | SessionMessage::LockScreen
        // 音频状态与启停：小而关键，**绝不能丢**（丢了控制端会停在旧状态）。
        | SessionMessage::AudioStatus { .. }
        | SessionMessage::SetAudioEnabled { .. }
        // 被控端每秒一条的整机遥测：小结构、时延不敏感，但**绝不能丢**，否则控制器的角标
        // 会停在旧读数上——与其它控制帧同档。
        | SessionMessage::HostStats(_)
        // 远端光标形状：极小、**时延敏感**（拖过链接/输入框时用户立刻能看出图标没跟上），
        // 且丢一条就会让控制端一直显示旧光标直到下次变化——绝不能丢，与其它控制帧同档。
        | SessionMessage::CursorShape { .. }
        // 会话内路径迁移（v12）：数量极少、**顺序至关重要**（屏障帧必须是旧流上的最后一条
        // 字节），与其它控制帧同档，绝不能被 screen/audio/file 队列插队。
        | SessionMessage::PathMigratePrepare { .. }
        | SessionMessage::PathMigrateReady { .. }
        | SessionMessage::PathFreeze { .. }
        | SessionMessage::PathFrozen { .. }
        | SessionMessage::PathCommit { .. }
        | SessionMessage::PathAbort { .. } => OutboundClass::Control,
    }
}

/// 画面出码的**链路预算令牌桶**（编码前出口）。
///
/// 为什么需要它：编码器的目标码率 / VBV 管不住**单帧大小**——4K 下 QP 地板（20）优先，
/// 一次整屏重绘（切窗口、最小化回桌面）会连出 5–10 帧 80–120 KB 的 P 帧，60 fps 就是
/// **44–48 Mbps 的瞬时突发**。链路只能排 ~20–25 Mbps，于是中继 / Wi-Fi 缓冲堆 150–500 ms，
/// 平板解码队列（8 帧 = 133 ms）整队溢出 → 断链等 IDR（2026-12-16 真机 A/B：每次切窗口
/// 都丢 9–100 帧）。
///
/// 机制：按 [`crate::qos::RateController::link_budget_kbps`]（上次活跃交付峰值 × 1.25，钳在 4–40 Mbps）
/// 补充字节额度；编码产出 `bytes` 后扣账（可为负）。额度为负时编码任务**跳过可选帧**
/// （不编码、不发送；下一拍采集的新帧自然替换），参考链不受影响——与「出站队列满 → 编码前
/// 跳过」同一原则，只是把触发条件从队列深度换成了字节速率。关键帧 / 强制编码帧**不受限**
/// （恢复优先）。
///
/// `rate_kbps == 0` 表示关闭（控制器侧永远如此；单测默认为 0）。
pub(crate) struct EncodeBudget {
    rate_kbps: AtomicU32,
    state: Mutex<BudgetState>,
}

/// 令牌桶状态：`tokens` 以字节计（可为负 = 欠账），`last` 为上次结算时刻。
struct BudgetState {
    tokens: f64,
    last: std::time::Instant,
    primed: bool,
}

/// 令牌桶容量 = 预算速率 × 该秒数（500 ms 的突发额度；50 Mbps 预算时 ≈ 3.1 MB）。
///
/// 必须明显大于单张 VBV 上限帧（`win-video` 的 VBV 收到 100 ms 码率），且要留出
/// 「自适应 QP 从起步值爬到目标值」所需的几帧额度：4K 整屏滚动冷启动时 QP 每 60 ms 窗口
/// 升 3–6 档，约 3 个窗口（9 帧）才压进均值，期间帧可能持续超额；250 ms 额度会在这几帧里
/// 就欠账跳帧，反过来减少自适应 QP 能看到的帧数、把收敛拖成数秒。0.5 s 额度让收敛先完成，
/// 之后持续超预算（平移/长视频/切换风暴）仍会被跳帧兜底。
const BUDGET_BURST_SECS: f64 = 0.5;

impl EncodeBudget {
    pub(crate) fn new() -> Self {
        Self {
            rate_kbps: AtomicU32::new(0),
            state: Mutex::new(BudgetState {
                tokens: 0.0,
                last: std::time::Instant::now(),
                primed: false,
            }),
        }
    }

    /// 设置预算速率（kbps；0 = 关闭）。
    pub(crate) fn set_rate_kbps(&self, kbps: u32) {
        self.rate_kbps.store(kbps, Ordering::Relaxed);
    }

    /// 按经过的时间补充额度，返回 `(每秒钟字节数, 容量字节数)`；`None` = 关闭。
    fn refill(
        &self,
        now: std::time::Instant,
    ) -> Option<(f64, f64, std::sync::MutexGuard<'_, BudgetState>)> {
        let kbps = self.rate_kbps.load(Ordering::Relaxed);
        if kbps == 0 {
            return None;
        }
        // kbps → 字节/秒；预算数值有界（≤10^5 kbps），f64 精度足够。
        let rate = f64::from(kbps) * 1000.0 / 8.0;
        let capacity = rate * BUDGET_BURST_SECS;
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !st.primed {
            st.tokens = capacity;
            st.primed = true;
        }
        let dt = now.saturating_duration_since(st.last).as_secs_f64();
        st.last = now;
        st.tokens = (st.tokens + dt * rate).min(capacity);
        Some((rate, capacity, st))
    }

    /// 预算允许这一帧编码吗？`false` = 额度为负（欠账），调用方应跳过本帧（不编码）。
    pub(crate) fn admit(&self, now: std::time::Instant) -> bool {
        match self.refill(now) {
            None => true,
            Some((_, _, st)) => st.tokens >= 0.0,
        }
    }

    /// 编码产出 `bytes` 后扣账。
    pub(crate) fn charge(&self, bytes: usize, now: std::time::Instant) {
        if let Some((_, _, mut st)) = self.refill(now) {
            #[expect(
                clippy::cast_precision_loss,
                reason = "单帧字节数 ≤ 数 MB，远小于 2^53，f64 精确"
            )]
            {
                st.tokens -= bytes as f64;
            }
        }
    }
}

/// 出站写侧的四个发送端（会话主循环持有）。
///
/// `file_staging` 是文件类消息的**暂存区**：file 队列满时消息留在这里、下一拍重试，主循环
/// 因此永远不必为文件数据 `.await`。它保持 FIFO，所以 `FileDone`/`FileError` 不会越过尚未
/// 投递的 `FileChunk`。
///
/// `screen_pacing_kbps` 与接收端共享同一个原子：主循环在 QoS 生效值变化时写，写任务发送大帧
/// 时读（见 [`pacing_plan`]）。用共享原子而不是加一条控制消息，是因为它只是「一个数字」，且
/// 写任务不能为了拿到最新值而去等队列。
pub(crate) struct OutboundQueues {
    ctrl: mpsc::Sender<SessionFrame>,
    audio: mpsc::Sender<SessionFrame>,
    screen: mpsc::Sender<SessionFrame>,
    file: mpsc::Sender<SessionFrame>,
    close: mpsc::UnboundedSender<SessionFrame>,
    file_staging: VecDeque<SessionMessage>,
    screen_pacing_kbps: Arc<AtomicU32>,
    /// 编码任务与主循环共享：主循环写预算速率，编码任务做准入与扣账。
    encode_budget: Arc<EncodeBudget>,
}

/// [`OutboundQueues`] 的另一半：四个接收端，整体移交给 [`writer_loop`]。
pub(crate) struct OutboundReceivers {
    pub(crate) ctrl: mpsc::Receiver<SessionFrame>,
    audio: mpsc::Receiver<SessionFrame>,
    screen: mpsc::Receiver<SessionFrame>,
    pub(crate) file: mpsc::Receiver<SessionFrame>,
    close: mpsc::UnboundedReceiver<SessionFrame>,
    /// 画面发送 pacing 的目标码率（kbps，0 = 关闭；见 [`OutboundQueues::set_screen_pacing_kbps`]）。
    screen_pacing_kbps: Arc<AtomicU32>,
}

impl OutboundQueues {
    /// 建立四个通道。返回的接收端必须移交给 [`writer_loop`]。
    #[must_use]
    pub(crate) fn new() -> (Self, OutboundReceivers) {
        let (ctrl_tx, ctrl_rx) = mpsc::channel(CTRL_QUEUE);
        let (audio_tx, audio_rx) = mpsc::channel(AUDIO_QUEUE);
        let (screen_tx, screen_rx) = mpsc::channel(SCREEN_QUEUE);
        let (file_tx, file_rx) = mpsc::channel(FILE_QUEUE);
        let (close_tx, close_rx) = mpsc::unbounded_channel();
        // 0 = 不 pace：控制器侧从不设置它（大帧 pacing 是被控端的发送侧策略）。
        let screen_pacing_kbps = Arc::new(AtomicU32::new(0));
        (
            Self {
                ctrl: ctrl_tx,
                audio: audio_tx,
                screen: screen_tx,
                file: file_tx,
                close: close_tx,
                file_staging: VecDeque::new(),
                screen_pacing_kbps: Arc::clone(&screen_pacing_kbps),
                encode_budget: Arc::new(EncodeBudget::new()),
            },
            OutboundReceivers {
                ctrl: ctrl_rx,
                audio: audio_rx,
                screen: screen_rx,
                file: file_rx,
                close: close_rx,
                screen_pacing_kbps,
            },
        )
    }

    /// 设置画面大帧的分段 pacing 目标码率（kbps；0 = 关闭）。
    ///
    /// 只在被控端、且只在 `encode = rate.current()` 更新之后调用——它必须与编码器的在线码率
    /// 保持同一个值，否则 pacing 会按一个已经不存在的码率摊开。
    pub(crate) fn set_screen_pacing_kbps(&self, kbps: u32) {
        self.screen_pacing_kbps.store(kbps, Ordering::Relaxed);
    }

    /// 当前 pacing 目标码率（kbps；0 = 关闭）。只在单测里读回验证，线上没有读者。
    #[cfg(test)]
    pub(crate) fn screen_pacing_kbps(&self) -> u32 {
        self.screen_pacing_kbps.load(Ordering::Relaxed)
    }

    /// 设置画面出码的链路预算速率（kbps；0 = 关闭；见 [`EncodeBudget`]）。
    pub(crate) fn set_link_budget_kbps(&self, kbps: u32) {
        self.encode_budget.set_rate_kbps(kbps);
    }

    /// 编码任务持有的令牌桶（与主循环共享同一个 `Arc`）。
    pub(crate) fn encode_budget(&self) -> Arc<EncodeBudget> {
        Arc::clone(&self.encode_budget)
    }

    /// 画面发送端的克隆（编码任务需要独立持有）。
    pub(crate) fn screen_sender(&self) -> mpsc::Sender<SessionFrame> {
        self.screen.clone()
    }

    /// 控制队列的克隆（音频监督任务用它上报 `AudioStatus`）。
    pub(crate) fn ctrl_sender(&self) -> mpsc::Sender<SessionFrame> {
        self.ctrl.clone()
    }

    /// 音频队列的克隆（音频采集任务用它投递 `AudioPacket`）。
    pub(crate) fn audio_sender(&self) -> mpsc::Sender<SessionFrame> {
        self.audio.clone()
    }

    /// 当前画面队列里的在途帧数（QoS 的 `local_backlog` 读数）。
    #[must_use]
    pub(crate) fn screen_backlog(&self) -> usize {
        SCREEN_QUEUE.saturating_sub(self.screen.capacity())
    }

    /// 文件队列是否还有空位（主循环据此决定要不要再读一块）。
    #[must_use]
    pub(crate) fn file_has_room(&self) -> bool {
        self.file.capacity() > 0
    }

    /// 是否有文件类消息在暂存区等重试。
    #[must_use]
    pub(crate) fn has_staged_file(&self) -> bool {
        !self.file_staging.is_empty()
    }

    /// 收尾帧走最高优先级的无界通道（不阻塞、不理会取消）。
    pub(crate) fn close(&self, frame: SessionFrame) {
        // 写任务已退出时丢弃即可：会话已在收尾，没有别的接收者。
        let _ = self.close.send(frame);
    }

    /// 按 [`outbound_class`] 的分类投递一条出站帧。
    ///
    /// # Errors
    /// 取消令牌触发（ctrl/screen 等待空位时）或写任务已结束（通道关闭）时返回错误。
    pub(crate) async fn dispatch_frame(
        &mut self,
        cancel: &CancellationToken,
        frame: SessionFrame,
    ) -> RemoteResult<()> {
        match outbound_class(&frame.message) {
            OutboundClass::Close => {
                self.close(frame);
                Ok(())
            }
            OutboundClass::Control => self.enqueue_ctrl(cancel, frame).await,
            OutboundClass::Audio => self.try_enqueue_audio(frame),
            OutboundClass::Screen => self.enqueue_screen(cancel, frame).await,
            OutboundClass::File => self.try_enqueue_file(frame.message),
        }
    }

    /// 投进控制队列（可取消地等空位，**绝不丢**）。
    ///
    /// 帧的 `lane` 由调用方决定：`QosFeedback`/`RequestKeyframe` 在线上仍是 `Screen` lane，
    /// 但内容小、时延敏感，所以走控制队列。
    ///
    /// # Errors
    /// 取消令牌触发或写任务已结束时返回错误。
    pub(crate) async fn enqueue_ctrl(
        &self,
        cancel: &CancellationToken,
        frame: SessionFrame,
    ) -> RemoteResult<()> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(RemoteError::Cancelled),
            res = self.ctrl.send(frame) => res.map_err(|_| link_closed()),
        }
    }

    /// 投进画面队列（可取消地等空位，**绝不丢**；时域参考链不能断）。
    ///
    /// 只用于**编码任务**（它阻塞在一个独立任务里，阻塞它不会卡住输入/心跳）。会话 `select!`
    /// 主循环**绝不能**调用它——那里等一次队列，输入注入与采集节拍就一起停一次。
    ///
    /// # Errors
    /// 取消令牌触发或写任务已结束时返回错误。
    pub(crate) async fn enqueue_screen(
        &self,
        cancel: &CancellationToken,
        frame: SessionFrame,
    ) -> RemoteResult<()> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(RemoteError::Cancelled),
            res = self.screen.send(frame) => res.map_err(|_| link_closed()),
        }
    }

    /// **非阻塞**地把一条画面帧投进去（补丁路径专用）。
    ///
    /// 返回 `Ok(None)` = 已入队；`Ok(Some(frame))` = 队列已满，帧原样还回来——调用方必须
    /// 自己决定退让策略（补丁路径是放进暂存区等下一拍，见 [`crate::controlled::PatchStaging`]）。这里**不等待、
    /// 不丢帧**。把帧还回来而不是只回一个布尔值，是为了让暂存区能原样放回（FIFO，且不必
    /// 为几 KB–32 KiB 的补丁重建一份）。
    ///
    /// # Errors
    /// 写任务已结束（通道关闭）时返回 [`link_closed`]。
    pub(crate) fn try_enqueue_screen_or_return(
        &self,
        frame: SessionFrame,
    ) -> RemoteResult<Option<SessionFrame>> {
        match self.screen.try_send(frame) {
            Ok(()) => Ok(None),
            Err(mpsc::error::TrySendError::Full(frame)) => Ok(Some(frame)),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(link_closed()),
        }
    }

    /// **非阻塞**地把一条音频帧投进音频队列；满则**丢新包**（播放侧 Opus PLC 抹平）。
    ///
    /// 音频不参与「绝不丢」的承诺：它的时延比完整性更重要，而丢一帧的听感代价远小于
    /// 阻塞会话循环或把画面挤出去。序号仍递增，播放侧据此知道有断层。
    ///
    /// # Errors
    /// 写任务已结束（通道关闭）时返回错误。
    pub(crate) fn try_enqueue_audio(&self, frame: SessionFrame) -> RemoteResult<()> {
        match self.audio.try_send(frame) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(link_closed()),
        }
    }

    /// **非阻塞**地把一条文件类消息投进文件队列（满了就暂存，绝不 `.await`）。
    ///
    /// # Errors
    /// 写任务已结束（通道关闭）时返回错误。
    pub(crate) fn try_enqueue_file(&mut self, msg: SessionMessage) -> RemoteResult<()> {
        self.file_staging.push_back(msg);
        self.drain_file()
    }

    /// 把暂存区里的文件消息按序补投（队满即停，保持 FIFO）。
    ///
    /// # Errors
    /// 写任务已结束（通道关闭）时返回错误，暂存区一并清空。
    pub(crate) fn drain_file(&mut self) -> RemoteResult<()> {
        while let Some(msg) = self.file_staging.pop_front() {
            match self.file.try_send(SessionFrame::file(msg)) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(frame)) => {
                    self.file_staging.push_front(frame.message);
                    break;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.file_staging.clear();
                    return Err(link_closed());
                }
            }
        }
        Ok(())
    }
}

/// IDR 在途/刚写出的共享观测点（进程内，**不上线**）。
///
/// 编码任务在**承诺编码一个 IDR** 时入账，写任务在该帧**真正写完**时销账；会话循环据此
/// 吸收重复的关键帧请求（见 [`crate::controlled::keyframe_request_is_redundant`]）。
///
/// 与 `base_frame_sent` 分开是刻意的：后者只服务补丁基准帧的**顺序**不变量（「基准帧已进入
/// 出站队列」），语义不能被这里的「IDR 是否已上线」污染；两者的事件点也不同（基准帧是 P 帧
/// 也会置位）。
#[derive(Debug, Default)]
pub(crate) struct IdrTracker {
    /// 已承诺、但还没写完到链路上的 IDR 数（正常只会是 0 或 1，用计数是为了容错/重叠）。
    pending: AtomicU32,
    /// 最近一次 IDR **写完**的时刻（[`crate::clock::now_us`] 的单调微秒；0 = 还没写过）。
    written_us: AtomicU64,
}

impl IdrTracker {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 编码任务：承诺一个 IDR。**在真正编码之前**登记，覆盖「已决定编码 IDR」到「出包」
    /// 那十几毫秒——否则这段时间到达的请求会再插一个 IDR。
    pub(crate) fn commit(&self) {
        self.pending.fetch_add(1, Ordering::Relaxed);
    }

    /// 销账一个 IDR（编码失败/被跳过，或写任务写完）。
    pub(crate) fn release(&self) {
        let _ = self
            .pending
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                value.checked_sub(1)
            });
    }

    /// 写任务：一个 IDR 已经写完（销账并推进「刚写出」时间戳）。
    pub(crate) fn on_idr_written(&self, now_us: u64) {
        self.release();
        self.written_us.store(now_us, Ordering::Relaxed);
    }

    /// 当前在途（已承诺、未写完）的 IDR 数。
    pub(crate) fn in_flight(&self) -> u32 {
        self.pending.load(Ordering::Relaxed)
    }

    /// 最近一次 IDR 写完的时刻（微秒；0 = 还没写过）。
    pub(crate) fn last_written_us(&self) -> u64 {
        self.written_us.load(Ordering::Relaxed)
    }
}

/// 大帧 pacing 的最小帧载荷（192 KiB）。
///
/// 只有 IDR / 整屏重绘这类真正的大帧（200–700 KB）才值得付分段写的代价：4K 高熵 40 Mbps
/// 档的普通 P 帧就有 60–190 KB，若从 96 KiB 起每一帧都 sleep 最多 20 ms，写任务吞吐会
/// 掉到 60 fps 以下——快速切窗口的整屏重绘突发里屏队列（深度 2）被塞满，编码前跳帧
/// 20–40 帧（2026-12-16 4K60 视频快速切换实测，最大 P 帧 189 KB）。抬高门槛后 P 帧连续
/// 写，限速仍交给传输层；IDR 的分块削峰保留。
pub(crate) const PACING_MIN_FRAME_BYTES: usize = 192 * 1024;

/// 大帧分段写的块大小（32 KiB）。
///
/// 只作为「一次 `write_all` 写多少」的粒度，让取消与传输层背压有机会在块之间介入；块间
/// sleep 的总量另受 [`PACING_MAX_TOTAL_WAIT`] 约束（真实限速交给传输层）。
pub(crate) const PACING_CHUNK_BYTES: usize = 32 * 1024;

/// 单个块间等待的绝对上限（100 ms）。
///
/// 历史闸门，现在**永远不会先于预算生效**：实际 sleep 由 [`PacingBudget`] 封在
/// [`PACING_MAX_TOTAL_WAIT`]（20 ms）以内，而 20 ms < 100 ms。保留它是为了 `pacing_plan` 的
/// 纯函数语义（单测 `pacing_plan_bounds_chunk_and_gap` 用极端低码率锁定「一帧不会被拖成秒级」）。
pub(crate) const PACING_MAX_GAP: Duration = Duration::from_millis(100);

/// 全部块间等待相对「该帧在目标码率下的自然串行时间」的上限倍数。
///
/// 历史闸门，与 [`PACING_MAX_TOTAL_WAIT`] 叠加。`pacing_plan` 先用它封总量、再用 20 ms 预算
/// 封实际 sleep 次数；真机读数下它从不生效（见 `pacing_caps_never_bind_at_the_real_session_rates`）。
pub(crate) const PACING_MAX_WAIT_FACTOR: u32 = 2;

/// 一帧分块写的**块间等待总预算**（20 ms）。
///
/// **为什么要这条**：分块的本意只是「别把一整帧 400 KB 一次性灌进传输层」，**真正的限速器
/// 是传输层自己**——UDP 打洞路径的用户态可靠层接收窗口是 `MAX_RECV_WINDOW`(1024 段) ×
/// 1200 B ≈ **1.2 MB**（写满即阻塞等 ACK），直连/中继走 TCP，内核也有流控。所以在应用层再按
/// **静态目标码率**摊一遍是**重复限速**，只会加延迟。
///
/// 真机代价（`lt3/att1.log`，91 s）：`pacing_plan` 的 `gap = chunk_natural`
/// （32 KiB / 10 Mbps ≈ **26 ms**），一帧 392 KB 的 IDR 是 13 块 × 26 ms ≈ **310 ms**，而实测
/// `write_us` 峰值正是 **310 ms**（p50 165 ms，平均 213 KB）——传输本身只要几十毫秒，剩下
/// 全是 sleep。IDR 期间 `ctrl`（输入回显/心跳/QoS 反馈）一次都轮不到，控制器 `input_q` 峰值
/// 因此到 **287 ms**。
///
/// 取 **20 ms**：一块的自然时间（26 ms @ 10 Mbps）就已经超过它，所以真机上一帧 IDR 最多只
/// sleep 一次 ≈20 ms（甚至 0 次），其余各块连续写、由传输层背压自然限速。24 ms 的一半 ≈ 一个
/// RTT 的量级（实测 RTT 8–40 ms），再加就回到「为整帧付 300 ms」的老问题。
pub(crate) const PACING_MAX_TOTAL_WAIT: Duration = Duration::from_millis(0);

/// 一帧分块写的块间等待预算（纯逻辑，便于单测锁定「总等待 ≤ [`PACING_MAX_TOTAL_WAIT`]」）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct PacingBudget {
    remaining: Duration,
}

impl PacingBudget {
    pub(crate) fn new() -> Self {
        Self {
            remaining: PACING_MAX_TOTAL_WAIT,
        }
    }

    /// 申请这一块的等待时长：返回 `min(gap, 剩余预算)` 并从预算里扣掉。
    ///
    /// 预算用完后返回零——调用方据此**不再 sleep**、连续写完剩余各块。
    pub(crate) fn take(&mut self, gap: Duration) -> Duration {
        let pause = gap.min(self.remaining);
        self.remaining = self.remaining.saturating_sub(pause);
        pause
    }
}

/// 计算一帧的 pacing 方案：`(每块字节数, 块间等待)`；`None` = 走原来的整帧发送。
/// 抽成纯函数便于单测锁定三条上界：
/// - 单个间隙 ≤ [`PACING_MAX_GAP`]（码率读数离谱时不会把一帧拖成秒级）；
/// - 全部间隙之和 ≤ [`PACING_MAX_WAIT_FACTOR`] × 该帧自然串行时间；
/// - **实际 sleep 的总量另有 [`PACING_MAX_TOTAL_WAIT`]（20 ms）预算**（由
///   [`PacingBudget`] 在写侧扣减）——本函数返回的 `gap` 只是「每块名义上该等多久」，
///   真机读数下第一块就会把预算用完，剩余各块连续写，限速交给传输层。`gap` 保留小块语义是
///   为了不把整帧一次性灌进可靠层窗口，而不是为了按码率限速。
///
/// `kbps == 0` 表示关闭（控制器侧永远如此）；小于 [`PACING_MIN_FRAME_BYTES`] 的帧返回 `None`
/// ——它们本身就是交互延迟，加 sleep 只会更慢。
#[expect(
    clippy::cast_precision_loss,
    reason = "帧长与码率都远小于 2^53，转 f64 只用于算时长，不损精度"
)]
pub(crate) fn pacing_plan(len: usize, kbps: u32) -> Option<(usize, Duration)> {
    if kbps == 0 || len < PACING_MIN_FRAME_BYTES {
        return None;
    }
    let chunk = len.min(PACING_CHUNK_BYTES);
    // 每块、整帧在目标码率下的自然串行时间（秒 = 字节 × 8 / (kbps × 1000)）。
    let chunk_natural = Duration::from_secs_f64((chunk as f64 * 8.0) / (f64::from(kbps) * 1000.0));
    let frame_natural = Duration::from_secs_f64((len as f64 * 8.0) / (f64::from(kbps) * 1000.0));
    // 块间等待的次数 = ceil(len / chunk) - 1（最后一块写完后不必等）。
    let gap_count = len.div_ceil(chunk).saturating_sub(1);
    if gap_count == 0 {
        return Some((chunk, Duration::ZERO));
    }
    let gap_count = u32::try_from(gap_count).unwrap_or(u32::MAX);
    let total_cap = frame_natural
        .checked_mul(PACING_MAX_WAIT_FACTOR)
        .unwrap_or(Duration::MAX);
    let sleep = chunk_natural.min(PACING_MAX_GAP).min(total_cap / gap_count);
    Some((chunk, sleep))
}

/// 出站写任务：独占写半边，按**五档优先级**从队列取帧写线。
///
/// 优先级固定为 close → ctrl → audio → screen → file（`select!` 的 `biased`）。close 是收尾
/// `Bye` 专用通道，**不理会取消令牌**、限时尽力写出；其余四档在取消后不再发送。
///
/// 取消语义：普通帧的发送同时等取消令牌（[`send_cancellable`]），取消一旦触发就丢弃后续普通帧、
/// 只等收尾帧——这样「取消能立刻打断被背压卡住的发送」与「收尾 `Bye` 仍能尽力发出」两件事同时成立。
///
/// # 大帧 pacing
///
/// screen 档里**编码后 ≥ [`PACING_MIN_FRAME_BYTES`] 的帧**（典型是 IDR）不整帧 `send`，而是
/// 编码成一段线上字节后**按 [`PACING_CHUNK_BYTES`] 分块写**，块间等待总量受
/// [`PACING_MAX_TOTAL_WAIT`]（20 ms）约束（[`pacing_plan`] / [`PacingBudget`]）。分块只是
/// 「别一次性灌进传输层」，20 ms 预算保证一帧最多多花 20 ms——限速交给传输层，不在应用层
/// 按静态码率重复做。小帧、ctrl、file、close 全部走原路径，行为不变。
#[expect(
    clippy::too_many_lines,
    reason = "五档优先级的取帧/写出/迁移屏障/延迟诊断是一段不可分割的循环，拆开反而要来回传状态"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "写任务需要出站接收端、取消令牌、诊断窗口、IDR 追踪、迁移句柄/事件通道与分片排空句柄全部上下文"
)]
pub(crate) async fn writer_loop(
    mut writer: FramedWrite<tokio::io::WriteHalf<BoxDuplex>, SessionCodec>,
    mut rx: OutboundReceivers,
    cancel: CancellationToken,
    // 诊断：与主循环/编码任务共享的延迟窗口；控制器侧传 `None`（它不写画面帧）。
    latency_window: Option<Arc<std::sync::Mutex<LatencyWindow>>>,
    // IDR 在途/刚写出观测点；控制器侧传 `None`（它不产生 IDR）。被控端在**写完**一帧
    // 关键帧时销账并置「刚写出」时间戳，会话循环据此吸收重复的关键帧请求。
    idr_tracker: Option<Arc<IdrTracker>>,
    // 迁移句柄：写任务据此识别**本方向的屏障帧**（被控端 `PathFrozen` / 控制器 `PathCommit`），
    // 并在它整帧 flush 之后切换写方向。`None` = 本会话不迁移，行为与从前一致。
    mig_handle: Option<MigrateHandle>,
    // 迁移事件通道：写方向切好后通知会话循环（`WriteActivated`）。
    mig_evt_tx: Option<mpsc::UnboundedSender<MigrateEvent>>,
    // 分片帧流排空句柄：屏障帧写到「入队」后先等旧流真正排空，再切写方向（见
    // [`finish_write_barrier`]）。`None` = 没有分片流层（单测裸流）。
    chunk_drain: Option<crate::chunk_stream::ChunkStreamHandle>,
) {
    // 取消后不再写普通帧，只等收尾帧。
    let mut cancelled = false;
    loop {
        tokio::select! {
            // biased：顺序即优先级。close 永远先于任何普通帧。
            biased;
            Some(frame) = rx.close.recv() => {
                // 收尾帧不理会取消令牌（取消正是最常见的结束原因），限时尽力写出。
                let _ = timeout(BYE_TIMEOUT, writer.send(frame)).await;
                break;
            }
            Some(frame) = rx.ctrl.recv(), if !cancelled => {
                // 屏障帧只可能出现在控制车道（`PathFrozen` / `PathCommit` 都归 `Control`）。
                let barrier = mig_handle.as_ref().and_then(|h| h.write_barrier(&frame.message));
                if !write_ordinary(&mut writer, &cancel, frame, &mut cancelled).await {
                    break;
                }
                if !finish_write_barrier(
                    barrier,
                    chunk_drain.as_ref(),
                    mig_handle.as_ref(),
                    mig_evt_tx.as_ref(),
                    &cancel,
                    &mut cancelled,
                )
                .await
                {
                    break;
                }
            }
            Some(mut frame) = rx.audio.recv(), if !cancelled => {
                // 单条 TCP/字节流出站时帧与帧之间不能插队（整帧字节连续），写任务被一个大画面帧
                // 占住时音频队列会积压旧包。积压到 [`AUDIO_STALE_BACKLOG`] 包（≥80 ms）时只写
                // 最新一包、把更旧的丢掉：补写迟到的旧音频只会同时拉长「声音相对画面」的延迟，
                // 播放侧对序号断层有 Opus PLC 抹平。阈值取 4 而不是 1：正常调度抖动偶尔让队列
                // 攒 2–3 包（40–60 ms）时不丢包，仍按序播出；只有写任务真被大帧占住造成的明显
                // 积压才裁剪。
                if rx.audio.len() >= AUDIO_STALE_BACKLOG - 1 {
                    let mut stale_audio = 0_u32;
                    while let Ok(newer) = rx.audio.try_recv() {
                        frame = newer;
                        stale_audio = stale_audio.saturating_add(1);
                    }
                    if stale_audio > 0 {
                        debug!(stale_audio, "音频队列积压：丢弃陈旧包，仅保留最新一包");
                    }
                }
                let barrier = mig_handle.as_ref().and_then(|h| h.write_barrier(&frame.message));
                if !write_ordinary(&mut writer, &cancel, frame, &mut cancelled).await {
                    break;
                }
                if !finish_write_barrier(
                    barrier,
                    chunk_drain.as_ref(),
                    mig_handle.as_ref(),
                    mig_evt_tx.as_ref(),
                    &cancel,
                    &mut cancelled,
                )
                .await
                {
                    break;
                }
            }
            Some(frame) = rx.screen.recv(), if !cancelled => {
                let pacing_kbps = rx.screen_pacing_kbps.load(Ordering::Relaxed);
                // 诊断：`write` 阶段（含大帧 pacing 的分块 sleep）+ 采集完成 → 写任务取走。
                // 关闭时 `meta` 为 `None`，不多做任何工作。
                let trace = latency_window.is_some() && latency::enabled();
                let dequeued_us = if trace { crate::clock::now_us() } else { 0 };
                let meta = if trace { screen_frame_meta(&frame) } else { None };
                // 关键帧标记必须**无条件**取：延迟诊断关闭时 `meta` 是 `None`，但 IDR 销账
                // 与诊断无关（见 [`IdrTracker`]）。
                let wrote_idr = matches!(
                    &frame.message,
                    SessionMessage::VideoPacket { flags, .. } if flags & VIDEO_FLAG_KEYFRAME != 0
                );
                // 屏障帧不会走画面车道，但同款处理保证「任何一次完整 flush 之后」都有切换点
                // （`write_paced` 的激活必须在最后一 chunk flush 之后，本函数返回即满足）。
                let barrier = mig_handle.as_ref().and_then(|h| h.write_barrier(&frame.message));
                if !write_screen(&mut writer, &cancel, frame, &mut cancelled, pacing_kbps).await {
                    break;
                }
                if !finish_write_barrier(
                    barrier,
                    chunk_drain.as_ref(),
                    mig_handle.as_ref(),
                    mig_evt_tx.as_ref(),
                    &cancel,
                    &mut cancelled,
                )
                .await
                {
                    break;
                }
                // 只有**完整写完**才算「刚写出」：pacing 中途被取消的那一帧没有完整上线，
                // 会话也正在收尾，不需要再吸收任何请求。
                if wrote_idr && !cancelled {
                    if let Some(tracker) = &idr_tracker {
                        tracker.on_idr_written(crate::clock::now_us());
                    }
                }
                if let (Some(window), Some((seq, capture_ts_us, bytes, keyframe))) =
                    (latency_window.as_ref(), meta)
                {
                    let done_us = crate::clock::now_us();
                    latency::record(window, Stage::Write, done_us.saturating_sub(dequeued_us));
                    if capture_ts_us != 0 {
                        let send_q_us = dequeued_us.saturating_sub(capture_ts_us);
                        latency::record(window, Stage::SendQueue, send_q_us);
                        // 只有全帧有 `seq`：补丁批不逐帧打日志（一拍可能多条消息），
                        // 但它的 `write`/`send_q` 仍计入每秒汇总。
                        if seq != 0 {
                            let capture_to_write_done_us =
                                done_us.saturating_sub(capture_ts_us);
                            if latency::frame_logs()
                                || capture_to_write_done_us > latency::slow_threshold_us()
                            {
                                info!(
                                    target: "latency",
                                    "controlled_wire seq={} bytes={} idr={} send_q_us={} write_us={} capture_to_write_done_us={}",
                                    seq,
                                    bytes,
                                    keyframe,
                                    send_q_us,
                                    done_us.saturating_sub(dequeued_us),
                                    capture_to_write_done_us
                                );
                            }
                        }
                    }
                }
            }
            Some(frame) = rx.file.recv(), if !cancelled => {
                let barrier = mig_handle.as_ref().and_then(|h| h.write_barrier(&frame.message));
                if !write_ordinary(&mut writer, &cancel, frame, &mut cancelled).await {
                    break;
                }
                if !finish_write_barrier(
                    barrier,
                    chunk_drain.as_ref(),
                    mig_handle.as_ref(),
                    mig_evt_tx.as_ref(),
                    &cancel,
                    &mut cancelled,
                )
                .await
                {
                    break;
                }
            }
            // 所有通道都已关闭（或普通通道在取消后被禁用）：任务收场。
            else => break,
        }
    }
}

/// 在**整帧 flush 成功之后**决定是否把写方向切到新流（迁移的写激活点）。
///
/// # 为什么只能在这里切
///
/// `write_paced` 一帧要多次 `poll_write`；从会话循环（或任何其它任务）切写会把一帧撕到两条
/// 流上，对端按长度前缀恢复帧边界时会直接错位。本函数只在 `send` / `write_paced` **返回成功**
/// 后调用，此时屏障帧的最后一个字节已经 flush。屏障帧（被控端 `PathFrozen`、控制器 `PathCommit`）
/// 是旧流上**本方向**的最后一条字节，因此两端的 AEAD 计数器在新旧流之间严格连续。
///
/// 取消/写失败（`cancelled == true`）时不切：那一帧可能只写了一部分，会话正在收尾。
/// 处理一次「整帧写出」后的迁移屏障：屏障帧先等分片帧流把旧流真正排空，再切写方向。
///
/// 返回 `false` 表示写侧已失败（屏障帧未保证落旧流），`writer_loop` 应结束。
///
/// 为什么需要排空：接入 [`crate::chunk_stream::ChunkStream`] 后 `writer.send` 的 flush 只保证
/// 「已入调度器」，不保证对端已收到。若此时立刻 `activate_write`，屏障帧的剩余 chunk 会
/// 被写到新流上：对端必须先将屏障帧重组交付才会 `activate_read`，却还缺旧流上的 chunk——
/// 死锁。故先 [`crate::chunk_stream::ChunkStreamHandle::wait_drained`]（调度器空 + 旧流 flush），再切写。
/// 该等待只在迁移屏障这一帧发生（其余帧不受影响），且仍响应取消令牌。
async fn finish_write_barrier(
    barrier: Option<u32>,
    chunk_drain: Option<&crate::chunk_stream::ChunkStreamHandle>,
    handle: Option<&MigrateHandle>,
    evt_tx: Option<&mpsc::UnboundedSender<MigrateEvent>>,
    cancel: &CancellationToken,
    cancelled: &mut bool,
) -> bool {
    let Some(attempt) = barrier else {
        return true;
    };
    if *cancelled {
        return true;
    }
    if let Some(drain) = chunk_drain {
        let drained = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                *cancelled = true;
                false
            }
            ok = drain.wait_drained() => ok,
        };
        if *cancelled {
            // 取消：不切写方向（与既有取消语义一致，交给收尾帧尽力发送）。
            return true;
        }
        if !drained {
            // 旧流写失败：屏障帧未能完整落旧流，切写会破坏对端读切换；结束写任务交给会话故障路径。
            return false;
        }
    }
    activate_write_after_barrier(Some(attempt), handle, evt_tx, *cancelled);
    true
}

fn activate_write_after_barrier(
    barrier: Option<u32>,
    handle: Option<&MigrateHandle>,
    evt_tx: Option<&mpsc::UnboundedSender<MigrateEvent>>,
    cancelled: bool,
) {
    let (Some(attempt), Some(handle), Some(evt_tx)) = (barrier, handle, evt_tx) else {
        return;
    };
    if cancelled {
        return;
    }
    if handle.activate_write(attempt) {
        let _ = evt_tx.send(MigrateEvent::WriteActivated { attempt });
    }
}

/// 写一条普通帧；返回 `false` 表示写侧出错、写任务应结束。
///
/// 取消触发时把 `cancelled` 置位并返回 `true`（继续循环只为等 close 通道里的 `Bye`）。
async fn write_ordinary(
    writer: &mut FramedWrite<tokio::io::WriteHalf<BoxDuplex>, SessionCodec>,
    cancel: &CancellationToken,
    frame: SessionFrame,
    cancelled: &mut bool,
) -> bool {
    match send_cancellable(writer, cancel, frame).await {
        Ok(()) => true,
        Err(RemoteError::Cancelled) => {
            *cancelled = true;
            true
        }
        Err(err) => {
            debug!(error = %err, "出站写失败，写任务结束");
            false
        }
    }
}

/// 诊断：从一条画面帧里取出 `(seq, capture_ts_us, 字节数, 是否关键帧)`。
///
/// 补丁批没有视频序号（记 `0`），但同样带采集时刻与总字节数——它也要计入每秒汇总。
/// 非画面帧返回 `None`。
fn screen_frame_meta(frame: &SessionFrame) -> Option<(u64, u64, u64, bool)> {
    match &frame.message {
        SessionMessage::VideoPacket {
            seq,
            capture_ts_us,
            data,
            flags,
            ..
        } => Some((
            *seq,
            *capture_ts_us,
            u64::try_from(data.len()).unwrap_or(u64::MAX),
            flags & VIDEO_FLAG_KEYFRAME != 0,
        )),
        SessionMessage::RegionUpdate {
            capture_ts_us,
            rects,
            ..
        } => Some((
            0,
            *capture_ts_us,
            rects.iter().fold(0_u64, |acc, rect| {
                acc.saturating_add(u64::try_from(rect.data.len()).unwrap_or(u64::MAX))
            }),
            false,
        )),
        _ => None,
    }
}

/// 写一条**画面**帧：大帧按 [`pacing_plan`] 分块 pacing，其余与 [`write_ordinary`] 相同。
///
/// 只有 `VideoPacket` 可能达到 [`PACING_MIN_FRAME_BYTES`]（`RegionUpdate` 单条上限 32 KiB、
/// `ScreenConfig` 是几十字节），所以判据用载荷长度即可，不必先编码一遍再判断。
///
/// 返回值语义与 [`write_ordinary`] 一致：`false` = 写侧出错、写任务结束。
async fn write_screen(
    writer: &mut FramedWrite<tokio::io::WriteHalf<BoxDuplex>, SessionCodec>,
    cancel: &CancellationToken,
    frame: SessionFrame,
    cancelled: &mut bool,
    pacing_kbps: u32,
) -> bool {
    let payload_len = match &frame.message {
        SessionMessage::VideoPacket { data, .. } => data.len(),
        _ => 0,
    };
    if PACING_MAX_TOTAL_WAIT.is_zero() {
        // 应用层不再 sleep：限速由传输层（TCP 流控 / 可靠层段级 pacing）负责，分块写只会
        // 把一个完整会话帧拆成多次 `poll_write`，徒增唤醒与状态机开销。
        return write_ordinary(writer, cancel, frame, cancelled).await;
    }
    let Some((chunk, gap)) = pacing_plan(payload_len, pacing_kbps) else {
        return write_ordinary(writer, cancel, frame, cancelled).await;
    };
    // 按值编码（不 clone 帧）：大帧每帧数 MB 级拷贝在这里是纯浪费。
    let bytes = match writer.encoder_mut().encode_frame_owned(frame) {
        Ok(bytes) => bytes,
        Err(err) => {
            // 与 `FramedWrite::send` 的编码失败同义：这条帧永远写不出去，写任务收场。
            debug!(error = %err, "画面帧编码失败，写任务结束");
            return false;
        }
    };
    write_paced(writer, cancel, &bytes, chunk, gap, cancelled).await
}

/// 把一条**已经决定要走分块 pacing**的画面帧按 `chunk` 分块写，块间 `sleep` 受
/// [`PACING_MAX_TOTAL_WAIT`] 约束（可取消）。
///
/// # 为什么要有总等待上限
///
/// 分块的本意只是「别把一整帧 400 KB 一次性灌进传输层」；**真正的限速器是传输层自己**：
/// UDP 打洞路径的用户态可靠层接收窗口是 `MAX_RECV_WINDOW`(1024 段) × 1200 B ≈ **1.2 MB**，
/// 写满即阻塞等 ACK；直连/中继走 TCP，内核同样有流控。所以在应用层再按**静态目标码率**
/// 摊一遍，是**重复限速**。
///
/// 真机代价（`lt3/att1.log`，91 s）：`pacing_plan` 给出 `gap = chunk_natural`
/// （32 KiB / 10 Mbps ≈ 26 ms），一帧 392 KB 的 IDR 是 13 块 × 26 ms ≈ **310 ms**，而同一帧
/// `write_us` 峰值实测正是 **310 ms**（p50 165 ms，平均 213 KB）——也就是说**传输本身只要几十
/// 毫秒，剩下全是 sleep**。IDR 期间 `ctrl` 一次都轮不到（控制器 `input_q` 峰值 287 ms）。
///
/// 上限取 **20 ms**：一次 IDR 最多多花 20 ms（≈ 一个 RTT 的一半），同时仍保留「先写一块再等」
/// 的削峰形状——只是不再为整帧付 300 ms。注意**不能**把另一条完整帧插进分块之间：会话帧是
/// `[4 字节大端长度前缀][bincode]`，接收端按长度前缀恢复帧边界，帧内插字节会让整条流错位
/// （`SessionCodec::encode_frame_owned` 返回的是一条完整帧，不是可分割的裸字节）。
///
/// # 前提：`FramedWrite` 的内部缓冲是空的
///
/// 本函数绕开 `FramedWrite::send` 直接写底层 `WriteHalf`。`send` 成功返回即代表内部
/// 编码缓冲已经 flush 干净（`SinkExt::send` = `start_send` + `poll_flush`），而本函数只由
/// [`writer_loop`] 在一帧接一帧写出时调用，所以进入时缓冲必为空——否则这里写下的字节会插到
/// 上一帧的**内部缓冲之前**，线上顺序被破坏。**不要**在别处调用它。
///
/// 每块写完都 flush 一次底层 writer：TLS 会把小块攒在记录缓冲里，不 flush 就失去了 pacing
/// 的意义（字节仍然迟一步才上线）。
///
/// 取消/IO 失败语义与 [`send_cancellable`] 相同：取消时可能留下**半截帧**，但此时会话正在
/// 收尾（此后最多再尽力发一条 `Bye`），对端会按长度前缀/自校验把这条残帧判为坏帧并断开。
async fn write_paced(
    writer: &mut FramedWrite<tokio::io::WriteHalf<BoxDuplex>, SessionCodec>,
    cancel: &CancellationToken,
    bytes: &[u8],
    chunk: usize,
    gap: Duration,
    cancelled: &mut bool,
) -> bool {
    let chunk = chunk.max(1);
    // 整帧的块间等待预算：预算用完后剩余各块连续写（由传输层自己限速）。
    let mut budget = PacingBudget::new();
    for (index, part) in bytes.chunks(chunk).enumerate() {
        // 第一块立刻写，块间才等：等待代表「上一块占用的链路时间」。
        if index > 0 {
            let pause = budget.take(gap);
            if !pause.is_zero() {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        *cancelled = true;
                        return true;
                    }
                    () = sleep(pause) => {}
                }
            }
        }
        let written = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(RemoteError::Cancelled),
            res = async {
                writer.get_mut().write_all(part).await?;
                writer.get_mut().flush().await
            } => res.map_err(RemoteError::Io),
        };
        match written {
            Ok(()) => {}
            Err(RemoteError::Cancelled) => {
                *cancelled = true;
                return true;
            }
            Err(err) => {
                debug!(error = %err, "分块写失败，写任务结束");
                return false;
            }
        }
    }
    true
}

/// 出站写任务已结束（链路断开）时的会话级错误。
pub(crate) fn link_closed() -> RemoteError {
    RemoteError::Io(std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "出站写任务已结束",
    ))
}

/// 可取消的发送（由出站写任务 [`writer_loop`] 使用）。
///
/// 对端停读（中继停走、TCP 零窗口）会把写缓冲填满，`writer.send` 随即永久挂起。写任务必须能
/// 被取消信号打断，否则用户点「中断」后写任务会一直挂到 TCP 超时，会话收尾被永久拖住。故每次
/// 发送都同时等取消令牌，取消优先（`biased`）。
///
/// 发送被中途取消是安全的：会话正要结束，半截帧不会被对端当成完整帧（长度前缀 + bincode
/// 自校验），且此后不会再发新帧（写任务转入「只等收尾帧」）。
///
/// # Errors
/// 取消令牌触发时返回 [`RemoteError::Cancelled`]；发送失败时透传底层 IO 错误。
pub(crate) async fn send_cancellable(
    writer: &mut FramedWrite<tokio::io::WriteHalf<BoxDuplex>, SessionCodec>,
    cancel: &CancellationToken,
    frame: SessionFrame,
) -> RemoteResult<()> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(RemoteError::Cancelled),
        res = writer.send(frame) => res.map_err(RemoteError::Io),
    }
}

/// 把 [`crate::transfer::TransferHub::abort_all`] 返回的 `FileError` 依次投进出站队列。
///
/// **必须回发**：发送方读文件失败后不会再有任何 chunk 流动，对端既等不到 `FileDone` 也等不到
/// 错误，会一直挂在半途（UI 停在 99%）。`FileError` 属 file 类：队列满时进暂存区、下一拍重试，
/// 绝不阻塞主循环。
pub(crate) async fn send_file_errors(
    queues: &mut OutboundQueues,
    cancel: &CancellationToken,
    msgs: Vec<SessionMessage>,
) -> RemoteResult<()> {
    for msg in msgs {
        queues
            .dispatch_frame(cancel, SessionFrame::file(msg))
            .await?;
    }
    Ok(())
}
