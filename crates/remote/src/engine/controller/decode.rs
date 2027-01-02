//! 控制器解码流水线：待解码队列、呈现节流、慢解码看门狗、解码任务与常驻解码线程。

use super::keyframe::seq_is_gap;
use crate::clock::{elapsed_ms, now_us, UNKNOWN_OFFSET};
use crate::codec::{vp9_decoder_factory, VideoDecoderApi, VideoDecoderFactory};
use crate::error::{RemoteError, RemoteResult};
use crate::latency::{self, LatencyWindow, Stage};
use crate::screen::{DecodedFrame, DecodedPatch, DecoderInfo, FrameSink, ScreenPatch};
use crate::session::{CodecId, RegionRect, REGION_FLAG_ZSTD, VIDEO_FLAG_KEYFRAME};
use crate::stats::{KeyframeReason, SessionStats, SessionStatsReporter};
use crate::video::MAX_FRAME_DIM;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// 待解码载荷队列深度。
///
/// 解码在独立任务里串行进行（4K 硬件解码实测 9 ms/帧 ≈ 110 fps）。队列的职责是
/// **吸收传输突发**（Wi-Fi 抖动 / TCP 重传停顿后的一串迟到帧）。旧值 8 帧（133 ms）在
/// 2026-12-16 稳态 4K60 真机日志里仍被一次 ~190 ms 的传输停顿塞满：`recv_q` 从 29 ms
/// 一路爬到 82 ms，队列满 → 按参考链截断 → 丢 9 帧旧帧 + 4 帧 `awaiting`，再等一张
/// 379 KB 的 IDR（约 250 ms 后才重新出画）。
///
/// 现值 40 帧（60 fps 下 660 ms）：这类停顿/限速链路的突发里**所有帧都照常解码**
/// （参考链不断、不请 IDR），解码以 80–110 fps 的余量追 60 fps 的到达，约 1–3 个停顿
/// 长度就能追平。呈现侧采用「**解码全部、呈现最新**」（见 [`STALE_BACKLOG_MIN`] /
/// [`STALE_PRESENT_EVERY`]）：无积压时每解出一帧都交给 sink 呈现（与旧行为一致）；
/// 积压时仍逐帧解码以维持参考链，但陈旧的整帧跳过 `on_frame`，每
/// [`STALE_PRESENT_EVERY`] 帧强制呈现一次并让补丁/IDR 始终呈现——既不像旧版「隐藏到
/// 追平」那样屏幕整段冻结（2026-12-16 限速链路实测 0.6–1 s 画面不动再跳变），也不像
/// 「全部呈现」那样按显示节拍慢放几十帧旧画面。
/// 40 帧 × 每帧典型 20–150 KB 只占 <6 MB，内存可忽略。真正的「解码持续跟不上」仍由满
/// 队列的按参考链截断兜底（那是唯一安全的丢帧切点）。
///
/// 队列满时的策略见 [`DecodeQueue`]：**按参考链截断**（保留最新关键帧之后那段），让新的包
/// 一定有机会进队（旧实现用 `mpsc::try_send`，满了丢的是刚到的包，队列里继续解更旧的帧）。
pub(super) const DECODE_QUEUE: usize = 40;

/// 呈现节流（方案 W4-2）：解码完成时待解码队列仍有 ≥ 该值（任务数）⇒ 本帧是「陈旧」候选。
///
/// 队列里还排着至少两个待解任务，说明解码已经落后于到达、本帧不是最新画面。正常无积压稳态
/// （队列 0–1 项）不触发节流，行为与「每帧都呈现」完全一致（正常场景不增加任何延迟）。
pub(super) const STALE_BACKLOG_MIN: usize = 2;

/// 呈现节流（方案 W4-2）：本帧 `capture_ts_us` 比最新入队视频包旧超过该值（微秒）⇒ 陈旧。
///
/// 两个时间戳来自**同一个被控端单调时钟**（同一会话内直接可比；绝不拿它和本端 [`now_us`]
/// 相减——两端时钟起点不同，见 [`crate::clock`]）。取 120 ms（约 2 个 60 fps 帧间隔、4 个
/// 30 fps 帧间隔）：既覆盖正常帧间隔抖动，又能在队列只剩 1 帧的追平尾巴上直接跳到最新。
/// `capture_ts_us == 0`（未知，测试/旧对端哨兵）时不参与判定，只看队列积压。
pub(super) const STALE_AGE_US: u64 = 120_000;

/// 呈现节流（方案 W4-2）：连续跳过的陈旧整帧达到该数时，必须强制呈现当前解出的帧一次。
///
/// 保证积压追平期间「屏幕仍持续更新」：任意连续积压里相邻两次呈现的间隔 ≤ 该值（4 帧，
/// 60 fps 下约 67 ms），既不冻结也不逐帧慢放。IDR、补丁基底帧、队列排空后的最新帧不受此
/// 节流限制（始终立即呈现，见 [`PresentThrottle::decide`]）。
pub(super) const STALE_PRESENT_EVERY: u32 = 4;

/// 慢解码判定（方案 W4-3 兜底）：`2 × 帧间隔` 的下限（微秒）。
///
/// 高刷新率（120/144 Hz）下 `2 × 帧间隔` 只有 14–17 ms，正常解码抖动就可能越过；给 20 ms
/// 下限保证「正常 60 fps 解码 10–14 ms / 帧」绝不会被误判成慢解码。
pub(super) const SLOW_DECODE_MIN_THRESHOLD_US: u64 = 20_000;

/// 不知道帧间隔（`capture_ts_us` 缺失/只有一帧）时的兜底帧间隔：30 fps。
pub(super) const SLOW_DECODE_FALLBACK_INTERVAL_US: u64 = 33_333;

/// 连续多少帧纯解码耗时超过 `max(2 × 帧间隔, 20 ms)` ⇒ 触发一次解码器重建 + 请求关键帧。
pub(super) const SLOW_DECODE_STREAK_LIMIT: u32 = 6;

/// 单帧纯解码耗时超过它（500 ms）⇒ 立即视为慢解码（不必等连续计数；关键帧除外）。
pub(super) const SLOW_DECODE_SPIKE_US: u64 = 500_000;

/// 新解码器就绪后的预热（非关键）帧数：不计入慢解码连续计数（configure/首帧预热）。
pub(super) const SLOW_DECODE_WARMUP_FRAMES: u32 = 2;

/// 两次「慢解码触发重建」之间的最短间隔（微秒）：限频，避免坏适配器引发重建 ↔ IDR 风暴。
pub(super) const SLOW_DECODE_REBUILD_COOLDOWN_US: u64 = 10_000_000;

/// 帧间隔估计（相邻 `capture_ts_us` 差）的有效范围（微秒）：2 ms（500 fps）.. 500 ms（2 fps）。
/// 超出范围视为空闲/停帧造成的间隔，不更新估计。
pub(super) const SLOW_DECODE_INTERVAL_MIN_US: u64 = 2_000;
/// 见 [`SLOW_DECODE_INTERVAL_MIN_US`]。
pub(super) const SLOW_DECODE_INTERVAL_MAX_US: u64 = 500_000;

/// 慢解码判据（微秒）：超过它才把解码的四段细分打进延迟日志。
///
/// 真机上 p50 只有 6.5 ms，正常帧没必要刷四行数字；而 300–500 ms 的停顿一次都不能漏。
/// 取 100 ms 与延迟诊断的默认慢帧阈值（`RUST_TUNNEL_LATENCY_SLOW_MS`）同量级，
/// 又与「体感卡顿」的门槛相当。
pub(super) const SLOW_DECODE_US: u64 = 100_000;

/// 慢解码阈值的运行期覆盖（0 = 用 [`SLOW_DECODE_US`]）。
///
/// 压测/诊断时希望**每一帧**都有 `submit/output/readback/color` 四段细分（例如安卓平板
/// 12 ms 的 1080p 解码到底花在等 MediaCodec 出帧还是 NV12 打包），而默认 100 ms 阈值
/// 只在真卡顿时才打。宿主（Android JNI）在 debug 日志级别下调用
/// [`set_slow_decode_threshold_us`] 把它降到 1 µs，全部帧都记；生产路径不设置，行为不变。
static SLOW_DECODE_OVERRIDE_US: AtomicU64 = AtomicU64::new(0);

/// 运行期覆盖慢解码阈值（微秒；0 = 恢复默认 100 ms）。
pub fn set_slow_decode_threshold_us(us: u64) {
    SLOW_DECODE_OVERRIDE_US.store(us, Ordering::Relaxed);
}

/// 当前生效的慢解码阈值（微秒）。
pub(super) fn slow_decode_threshold_us() -> u64 {
    let override_us = SLOW_DECODE_OVERRIDE_US.load(Ordering::Relaxed);
    if override_us == 0 {
        SLOW_DECODE_US
    } else {
        override_us
    }
}

/// 一条待解码的画面载荷（尚未解码）。
#[derive(Debug)]
pub(super) enum DecodeJob {
    /// 被控端选定 codec（`CodecSelect`）。解码任务据此换解码器；新 codec 的码流仍从关键帧起步。
    SelectCodec(CodecId),
    /// 一个视频包（长度前缀拼接的帧，codec 由 `CodecSelect` 决定）。
    Packet {
        /// 来源显示器编号。
        display: u32,
        /// 帧序号（被控端递增）。
        ///
        /// 只在**解码任务实际看到**的包之间比较：主循环有意丢掉的包根本不会进到这里，所以
        /// 丢弃不会再表现成「断层」（见 [`seq_is_gap`]）。旧实现里每次丢弃之后到达的 IDR
        /// 都会被判成断层，于是销毁解码器、再请求一张 IDR——一次事件换回 3 张 IDR。
        seq: u64,
        /// 编解码器（应与 `SelectCodec` 一致；缺失时作为兜底）。
        codec: CodecId,
        /// 标志位（[`VIDEO_FLAG_KEYFRAME`] 等）。
        flags: u8,
        /// 声明的**编码**宽度。
        width: u32,
        /// 声明的**编码**高度。
        height: u32,
        /// 帧数据。
        data: Vec<u8>,
        /// 该帧采集完成的时刻（被控端单调时钟，微秒；`0` = 未知）。端到端延迟用。
        capture_ts_us: u64,
        /// 本端收到该包的时刻（本端单调时钟，微秒）。诊断用：解码队列等待 = 解码开始 - 它。
        recv_us: u64,
    },
    /// 一批脏矩形补丁（协议 v5 `RegionUpdate`，H.264/H.265 补丁模式）。
    ///
    /// 与 `Packet` 走**同一条**队列，因此 [`FrameSink::on_frame`] / [`FrameSink::on_patch`]
    /// 的调用顺序就是线上顺序——补丁永远应用在它前面那个全帧之上。这是补丁模式能够
    /// 「只带脏矩形」的全部前提（见 [`decode_loop`]）。
    Region {
        /// 目标显示器编号。
        display: u32,
        /// 目标帧缓冲宽度（编码尺寸，偶数）。
        width: u32,
        /// 目标帧缓冲高度（编码尺寸，偶数）。
        height: u32,
        /// 已通过主循环粗校验的矩形；解压与逐矩形细校验在解码任务里做。
        rects: Vec<RegionRect>,
        /// 该批补丁采集完成的时刻（被控端单调时钟，微秒；`0` = 未知）。端到端延迟用。
        capture_ts_us: u64,
        /// 本端收到该批补丁的时刻（本端单调时钟，微秒）。诊断用。
        recv_us: u64,
    },
    /// 重置解码链路（无帧看门狗第 2 级自愈，见 [`FREEZE_RESET_AFTER_REQUESTS`]）：丢弃当前
    /// 解码器实例与参考链/序号状态，等下一张关键帧时重建。与「解码失败」走同一条恢复路径，
    /// 只是它由主循环主动发起（解码器对象归解码任务所有，只能经队列把命令递过去）。
    Reset,
    /// 目标帧率变化（用户切换 30/60/120 档位）：通知解码器更新 `operating-rate`/PTS 节奏。
    /// 与 `SelectCodec`/`Reset` 同类，队列截断时永不丢弃。
    SetFrameRate(u32),
}

/// [`DecodeJob`] 的类别（截断策略只关心类别，不需要整条载荷）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum JobKind {
    /// 控制项（`SelectCodec` / `Reset`）：**永不丢弃**（丢了它解码器就不会切 codec / 重置）。
    Codec,
    /// 关键帧：参考链上**唯一安全的切点**。
    Keyframe,
    /// 普通视频帧：直接或间接引用前面的帧，单独丢它会花屏。
    Frame,
    /// 补丁批：可增量应用，丢一批会在合成帧上永久缺块，因此**不主动丢弃**。
    Patch,
}

impl DecodeJob {
    pub(super) fn kind(&self) -> JobKind {
        match self {
            Self::SelectCodec(_) | Self::Reset | Self::SetFrameRate(_) => JobKind::Codec,
            Self::Packet { flags, .. } if flags & VIDEO_FLAG_KEYFRAME != 0 => JobKind::Keyframe,
            Self::Packet { .. } => JobKind::Frame,
            Self::Region { .. } => JobKind::Patch,
        }
    }

    /// 载荷对应的视频序号（补丁/控制项没有序号）。
    ///
    /// 只给单测用：运行时日志改成输出计数/布尔（`flushed=n kept_from_keyframe=…`），
    /// 不再逐条打印被截断的序号。
    #[cfg(test)]
    pub(super) fn seq(&self) -> Option<u64> {
        match self {
            Self::Packet { seq, .. } => Some(*seq),
            Self::SelectCodec(_) | Self::Region { .. } | Self::Reset | Self::SetFrameRate(_) => {
                None
            }
        }
    }
}

/// 队列满时**按参考链截断**：返回与输入等长的「是否保留」掩码（**纯函数**，便于单测）。
///
/// H.264/VP9 的参考链是**线性**的：`P5` 依赖 `P4` 依赖 `P3`……所以「挑一帧丢掉」必然让排在
/// 它后面的帧全部解出花屏。唯一安全的切点是**关键帧**——它自己就是新链的起点。故：
///
/// - 找到队列里**最新**的一张关键帧 `k`：保留 `k..`（它们的参考链从 `k` 重新起算，完好），
///   丢弃 `k` 之前的全部载荷（它们排在关键帧之前，本来就会被跳过）。
/// - 队列里没有关键帧：一个都不保留（整条链作废）。
/// - `SelectCodec` 是控制项，任何情况下都保留。
///
/// 于是「淘汰」不再是「丢一帧换一帧」，而是「截掉一段作废的链、留下可以正常解码的那一段」：
/// 一次 445 ms 停顿把队列塞满时，**不会先闪 1–4 帧花屏再等 IDR**。
#[must_use]
pub(super) fn flush_keep(kinds: &[JobKind]) -> Vec<bool> {
    let anchor = kinds.iter().rposition(|kind| *kind == JobKind::Keyframe);
    kinds
        .iter()
        .enumerate()
        .map(|(index, kind)| {
            *kind == JobKind::Codec || anchor.is_some_and(|anchor| index >= anchor)
        })
        .collect()
}

/// 队列满时的截断结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FlushReport {
    /// 被丢弃的**视频帧**数（普通帧 + 关键帧，不含本包）。
    pub(super) dropped_frames: usize,
    /// 被丢弃的补丁批数（补丁不参与 `SessionStats::Decode::dropped` 的口径）。
    pub(super) dropped_patches: usize,
    /// 本包是否入队。
    ///
    /// `false` = 参考链上留了缺口（本包引用的帧全被丢了），**本包也一起丢**——留下它只会
    /// 解出一张花屏。调用方必须关闸门并请求一张 IDR。
    pub(super) admitted: bool,
    /// 截断后队列里是否有关键帧作为新基准（本包本身是关键帧时也算）。`admitted` 为真时必为真。
    pub(super) anchored: bool,
}

/// [`DecodeQueue::push`] 的结果。
#[derive(Debug)]
pub(super) enum PushOutcome {
    /// 已入队。
    Queued,
    /// 队列已满，按参考链截断后又收下了本包（见 [`FlushReport`]）。
    Flushed(FlushReport),
    /// 队列已满且本批不可截断（补丁），本批被丢弃。调用方应请求关键帧。
    Dropped,
    /// 解码任务已结束。
    Closed,
}

/// 待解码队列：**按参考链截断**的最小队列。
///
/// 为什么不用 `tokio::mpsc`：它只能丢**最新**的那一条（`try_send` 满即失败），而解码落后时
/// 最新的画面恰恰是最该保留的。2026-11-18 真机日志（1080p30 / H.264 / QSV / DXGI）里，一次
/// 445 ms 的 DXVA 回读停顿就把 4 深队列塞满，旧语义下丢的是刚到的包、队列里继续解 4 张更旧
/// 的帧（最深 ≈1.8 s 陈旧画面），随后的 `drop_epoch` 又把它们整体作废——一次事件丢 5 帧，
/// 而且最关键的那张 IDR（恢复参考链的唯一手段）也常常是被丢的那一张。
///
/// 满队列的处理见 [`flush_keep`]：截断到**最新关键帧之后**（没有关键帧就整队清空），
/// 这样留下的帧参考链完好、不会花屏，也不需要为此请 IDR。于是：
/// ① 关键帧永远不会因为队列满而错过；② 用户追到的是最新画面；③ 「按年龄丢旧帧」不再需要
/// 采集时间戳与时钟偏差估计（旧的 `should_drop_stale` 要四个条件同时成立，91 秒里一次都没
/// 命中）。
pub(super) struct DecodeQueue {
    jobs: std::sync::Mutex<VecDeque<DecodeJob>>,
    /// 入队唤醒。用 `notify_one`（会存 permit）而不是 `notify_waiters`：后者不存 permit，
    /// 「检查队列为空 → 对端入队并通知 → 本端才注册等待」这一步会丢唤醒。
    notify: tokio::sync::Notify,
    /// 会话结束（主循环收尾）：之后的 `push` 一律 `Closed`，等待中的 `pop` 返回 `None`。
    closed: AtomicBool,
    /// 最近一次**入队**视频包的采集时间戳（被控端单调时钟，微秒；`0` = 尚未记录/未知）。
    ///
    /// 只给呈现节流的「按年龄陈旧」判定用（见 [`PresentContext::for_frame`]）：在同一被控端
    /// 时钟轴上比较本帧与最新入队帧，不跨端做时钟换算。补丁/控制项不更新它。
    latest_capture_ts_us: AtomicU64,
}

impl DecodeQueue {
    pub(super) fn new() -> Self {
        Self {
            jobs: std::sync::Mutex::new(VecDeque::with_capacity(DECODE_QUEUE)),
            notify: tokio::sync::Notify::new(),
            closed: AtomicBool::new(false),
            latest_capture_ts_us: AtomicU64::new(0),
        }
    }

    /// 记录最新入队视频包的采集时间戳（`0` = 未知，不覆盖已有值）。
    fn note_capture_ts(&self, job: &DecodeJob) {
        if let DecodeJob::Packet { capture_ts_us, .. } = job {
            if *capture_ts_us != 0 {
                self.latest_capture_ts_us
                    .store(*capture_ts_us, Ordering::Relaxed);
            }
        }
    }

    /// 解码完成时的队列视图（一次加锁取全；供呈现节流判定）。
    fn pending_view(&self, backlog_threshold: usize) -> PendingView {
        let jobs = self.lock();
        PendingView {
            backlogged: jobs.len() >= backlog_threshold,
            patch_pending: jobs.iter().any(|job| job.kind() == JobKind::Patch),
            latest_capture_ts_us: self.latest_capture_ts_us.load(Ordering::Relaxed),
        }
    }

    /// 锁住队列。持锁期间只做 `VecDeque` 操作（无 `await`），毒化按「继续用」处理。
    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<DecodeJob>> {
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 投递一条载荷（**不阻塞**，满时按参考链截断）。
    pub(super) fn push(&self, job: DecodeJob) -> PushOutcome {
        if self.closed.load(Ordering::Acquire) {
            return PushOutcome::Closed;
        }
        let mut jobs = self.lock();
        if jobs.len() < DECODE_QUEUE {
            self.note_capture_ts(&job);
            jobs.push_back(job);
            drop(jobs);
            self.notify.notify_one();
            return PushOutcome::Queued;
        }
        match job.kind() {
            // 补丁不可截断：丢一批会在合成帧上永久缺块，唯一安全动作是换一整帧重建。
            JobKind::Patch => return PushOutcome::Dropped,
            // 控制项正常不会在队列满时到达（每路 codec 至多一条，且紧接握手）；真到了就
            // 直接放行，队列短暂超一格——控制项数量本身有界。
            JobKind::Codec => {
                jobs.push_back(job);
                drop(jobs);
                self.notify.notify_one();
                return PushOutcome::Queued;
            }
            JobKind::Frame | JobKind::Keyframe => {}
        }
        // 满队列：先按参考链截断，再决定本包能不能进。
        //
        // 进来的**关键帧**把整条旧链作废（它自己是新起点），所以什么都不留——否则「守着一个
        // 旧基准 + 一堆旧帧」会让队列永远满着。普通帧只保留最新关键帧及其之后的部分。
        let incoming_keyframe = job.kind() == JobKind::Keyframe;
        let keep = if incoming_keyframe {
            vec![false; jobs.len()]
        } else {
            flush_keep(&jobs.iter().map(DecodeJob::kind).collect::<Vec<_>>())
        };
        let mut dropped_frames = 0_usize;
        let mut dropped_patches = 0_usize;
        let mut index = 0_usize;
        jobs.retain(|old| {
            let keep_it = keep[index];
            if !keep_it {
                match old.kind() {
                    JobKind::Frame | JobKind::Keyframe => dropped_frames += 1,
                    JobKind::Patch => dropped_patches += 1,
                    JobKind::Codec => {}
                }
            }
            index += 1;
            keep_it
        });
        // 本包自己就是关键帧时它就是新基准，否则看截断后有没有留下关键帧。
        let anchored = incoming_keyframe
            || jobs
                .iter()
                .any(|old| matches!(old.kind(), JobKind::Keyframe));
        // 有关键帧基准时，留下的帧与紧随其后的这一帧都能按序解码；截断后仍然满
        // （锚点就在队首、后面的帧已占满）或根本没有锚点时，本包不能进——它与留下的链之间
        // 已经断开了。
        let admitted = incoming_keyframe || (anchored && jobs.len() < DECODE_QUEUE);
        if admitted {
            self.note_capture_ts(&job);
            jobs.push_back(job);
            drop(jobs);
            self.notify.notify_one();
        }
        PushOutcome::Flushed(FlushReport {
            dropped_frames,
            dropped_patches,
            admitted,
            anchored,
        })
    }

    /// 取一条待解码载荷；队列空则等通知，队列关闭（且排空）后返回 `None`。
    ///
    /// 取消安全：`Notify::notified()` 被丢弃不会丢通知（permit 由 `notify_one` 保存），
    /// 因此可以安全地放进 `select!`。
    async fn pop(&self) -> Option<DecodeJob> {
        loop {
            if let Some(job) = self.lock().pop_front() {
                return Some(job);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            self.notify.notified().await;
        }
    }

    /// 当前积压条数。
    fn len(&self) -> usize {
        self.lock().len()
    }

    /// 当前积压条数（`u32`，直接填 `QosFeedback` / 日志）。
    pub(super) fn backlog(&self) -> u32 {
        u32::try_from(self.len()).unwrap_or(u32::MAX)
    }

    /// 队列里是否已经有一张关键帧（含正在被淘汰/刚入队的那张）。
    ///
    /// 解码任务用它抑制「多余的 IDR 请求」：参考链断了但关键帧已经在队列里排着，再请求一张
    /// 只会多花 200–400 KB 带宽。
    pub(super) fn has_keyframe(&self) -> bool {
        self.lock()
            .iter()
            .any(|job| job.kind() == JobKind::Keyframe)
    }

    /// 丢弃积压的待解码载荷（保留 `SelectCodec` / `Reset` 这类控制项），返回丢弃条数。
    ///
    /// 第 2 级冻结自愈用：解码器即将被重建，积压的旧帧/补丁引用的是已作废的参考链，留着只会
    /// 被丢弃或解出花屏。不单独发唤醒——调用方随后 `push(DecodeJob::Reset)` 会唤醒解码任务。
    pub(super) fn clear_pending(&self) -> usize {
        let mut jobs = self.lock();
        let before = jobs.len();
        jobs.retain(|job| job.kind() == JobKind::Codec);
        before - jobs.len()
    }

    /// 关闭队列：等待中的 `pop` 立即醒来并返回 `None`。
    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        // `notify_one` 会存 permit（`notify_waiters` 不会），故「检查 closed 之后才注册等待」
        // 的那一瞬也不会漏唤醒。
        self.notify.notify_one();
    }
}

/// 解码完成时的队列视图（见 [`DecodeQueue::pending_view`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PendingView {
    /// 队列里仍有 ≥ [`STALE_BACKLOG_MIN`] 个待解任务。
    pub(super) backlogged: bool,
    /// 队列里还有补丁批（当前整帧是它们的合成基底，必须呈现）。
    pub(super) patch_pending: bool,
    /// 最新入队视频包的采集时间戳（`0` = 尚未记录/未知）。
    pub(super) latest_capture_ts_us: u64,
}

/// 呈现节流（方案 W4-2）对一帧整帧的判定输入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PresentContext {
    /// 本帧是否为关键帧（IDR）；IDR 始终呈现。
    pub(super) keyframe: bool,
    /// 本帧是否「陈旧」：解码完成时队列已积压（≥ [`STALE_BACKLOG_MIN`] 个待解任务），或
    /// 采集时间戳比最新入队视频包旧超过 [`STALE_AGE_US`]。
    pub(super) stale: bool,
    /// 队列里还有补丁批；补丁建立在当前整帧之上，基底帧必须呈现。
    pub(super) patch_pending: bool,
}

impl PresentContext {
    /// 由帧属性与队列视图构造。年龄陈旧只在两个时间戳都非零（同一被控端时钟）时判定。
    pub(super) fn for_frame(keyframe: bool, capture_ts_us: u64, view: PendingView) -> Self {
        let aged = capture_ts_us != 0
            && view.latest_capture_ts_us != 0
            && view.latest_capture_ts_us.saturating_sub(capture_ts_us) > STALE_AGE_US;
        Self {
            keyframe,
            stale: view.backlogged || aged,
            patch_pending: view.patch_pending,
        }
    }
}

/// 呈现节流对本帧的决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PresentOutcome {
    /// 非陈旧的最新帧（含 IDR / 补丁基底帧）：立即呈现并清零连续跳过计数。
    Fresh,
    /// 陈旧帧，但按 [`STALE_PRESENT_EVERY`] 到期强制呈现。
    ForcedStale,
    /// 陈旧帧被跳过呈现（只完成解码以维持参考链）。
    Skipped,
}

/// 「解码全部、呈现最新」的呈现节流状态机（方案 W4-2；纯逻辑，便于单测）。
///
/// - 非陈旧帧、IDR（关键帧）、补丁基底帧 → [`PresentOutcome::Fresh`]，清零连续跳过计数；
/// - 陈旧帧每 [`STALE_PRESENT_EVERY`] 帧强制呈现一次（[`PresentOutcome::ForcedStale`]），
///   其余跳过（[`PresentOutcome::Skipped`]）——连续积压期间相邻两次呈现的间隔 ≤ 4 帧，
///   既不整段冻结也不逐帧慢放；队列排空后的下一帧（非陈旧）立即呈现。
///
/// 注意：本状态机只决定**是否调用 `FrameSink::on_frame`**；解码本身永远逐帧执行（H.264 /
/// H.265 线性参考链不能跳），补丁 `on_patch` 也永不经此节流。
#[derive(Debug, Default)]
pub(super) struct PresentThrottle {
    /// 自上次呈现以来连续跳过的陈旧帧数。
    skipped_since_present: u32,
}

impl PresentThrottle {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// 解码器重置 / codec 切换后调用：清零连续跳过计数（新链路首帧是 IDR，本就会呈现）。
    pub(super) fn reset(&mut self) {
        self.skipped_since_present = 0;
    }

    pub(super) fn decide(&mut self, ctx: PresentContext) -> PresentOutcome {
        if !ctx.stale || ctx.keyframe || ctx.patch_pending {
            self.skipped_since_present = 0;
            return PresentOutcome::Fresh;
        }
        if self.skipped_since_present.saturating_add(1) >= STALE_PRESENT_EVERY {
            self.skipped_since_present = 0;
            return PresentOutcome::ForcedStale;
        }
        self.skipped_since_present += 1;
        PresentOutcome::Skipped
    }
}

/// 慢解码健康观察（方案 W4-3 控制器侧兜底；纯状态机）。
///
/// 只在**纯解码耗时**（剔除渲染背压 `credit_wait_us`，与喂 QoS 的 `decode_ms` 同口径）上
/// 判定：连续 [`SLOW_DECODE_STREAK_LIMIT`] 帧超过 `max(2 × 帧间隔, 20 ms)`，或单帧超过
/// [`SLOW_DECODE_SPIKE_US`]，即建议重建解码器一次（调用方丢弃实例并经既有
/// [`report_break`] 通道请一张 IDR）。防误触发：
/// - 正常 60 fps 解码 10–14 ms 远低于 `2 × 16.7 ms = 33.3 ms`（且下限 20 ms），不会触发；
/// - **关键帧不计**（IDR 本身可能偏慢，且能解出 IDR 说明解码器仍在出帧）；
/// - 新解码器就绪后的前 [`SLOW_DECODE_WARMUP_FRAMES`] 个非关键帧不计（预热）；
/// - 帧间隔取自相邻视频包 `capture_ts_us` 的差（同一被控端时钟），缺失时按 30 fps 兜底；
/// - 触发后 [`SLOW_DECODE_REBUILD_COOLDOWN_US`] 内不再触发（限频）。
///
/// 与 QoS 的关系：QoS 的「解码饱和降档」仍按 `decode_ms` 每秒调低编码分辨率；本状态机是它
/// 之外的兜底——只在明显异常时动手（坏适配器一直慢却无人察觉），且一次只走既有恢复路径。
#[derive(Debug, Default)]
pub(super) struct SlowDecodeWatch {
    /// 连续慢解码帧数。
    streak: u32,
    /// 剩余预热帧数（新解码器就绪后）。
    warmup: u32,
    /// 帧间隔估计（微秒，来自相邻 `capture_ts_us` 差）。
    interval_us: Option<u64>,
    /// 上一帧的采集时间戳（被控端单调时钟）。
    last_capture_ts_us: Option<u64>,
    /// 上一次触发重建的本端时刻（[`now_us`]），用于限频。
    last_rebuild_us: Option<u64>,
}

impl SlowDecodeWatch {
    /// 新解码器实例就绪（创建成功 / codec 切换 / Reset）：清连续计数并进入预热。
    ///
    /// 不清 `interval_us`（相邻视频包时间戳在重建前后仍连续）与 `last_rebuild_us`（限频跨实例）。
    pub(super) fn on_new_decoder(&mut self) {
        self.streak = 0;
        self.warmup = SLOW_DECODE_WARMUP_FRAMES;
    }

    /// 记录一帧解码结果；返回 `true` = 触发一次「重建解码器 + 请求关键帧」。
    ///
    /// `pure_us` 为剔除渲染背压后的纯解码耗时；`capture_ts_us` 来自被控端单调时钟
    /// （`0` = 未知）；`now_us` 是本端 [`now_us`]（只用于重建限频）。
    pub(super) fn observe(
        &mut self,
        pure_us: u64,
        capture_ts_us: u64,
        keyframe: bool,
        now_us: u64,
    ) -> bool {
        if capture_ts_us != 0 {
            if let Some(prev) = self.last_capture_ts_us {
                if capture_ts_us > prev {
                    let delta = capture_ts_us - prev;
                    if (SLOW_DECODE_INTERVAL_MIN_US..=SLOW_DECODE_INTERVAL_MAX_US).contains(&delta)
                    {
                        self.interval_us = Some(delta);
                    }
                }
            }
            self.last_capture_ts_us = Some(capture_ts_us);
        }
        // 关键帧不计入慢解码（IDR 可能天生偏慢），同时打断「连续」计数。
        if keyframe {
            self.streak = 0;
            return false;
        }
        if self.warmup > 0 {
            self.warmup -= 1;
            self.streak = 0;
            return false;
        }
        let interval = self.interval_us.unwrap_or(SLOW_DECODE_FALLBACK_INTERVAL_US);
        let threshold = interval.saturating_mul(2).max(SLOW_DECODE_MIN_THRESHOLD_US);
        if pure_us > threshold {
            self.streak = self.streak.saturating_add(1);
        } else {
            self.streak = 0;
        }
        let spike = pure_us > SLOW_DECODE_SPIKE_US;
        if !(spike || self.streak >= SLOW_DECODE_STREAK_LIMIT) {
            return false;
        }
        if self
            .last_rebuild_us
            .is_some_and(|last| now_us.saturating_sub(last) < SLOW_DECODE_REBUILD_COOLDOWN_US)
        {
            return false;
        }
        self.streak = 0;
        self.warmup = SLOW_DECODE_WARMUP_FRAMES;
        self.last_rebuild_us = Some(now_us);
        true
    }

    /// 当前帧间隔估计（诊断日志用）。
    pub(super) fn interval_us(&self) -> Option<u64> {
        self.interval_us
    }
}

/// 主循环与解码任务共享的原子读数/状态。
///
/// 都是 `Relaxed` 足够的观测值：写的是每帧热路径，读的是每秒一次或入队前的一次判断，
/// 不承担跨线程的同步顺序语义。打包成一个结构是为了避免 [`decode_loop`] 的参数爆炸。
pub(super) struct DecodeShared {
    /// 最近一帧的解码耗时（毫秒）。
    pub(super) decode_ms: Arc<AtomicU32>,
    /// 解码任务**已解码并呈现（交给 `FrameSink::on_frame`）** 的整帧数（主循环每秒 `swap(0)`
    /// 取走，填进 [`SessionStats::Decode`] 的 `frames` 字段；与 `applied_patches` 相加即实测
    /// 上屏更新率）。积压时被「解码全部、呈现最新」节流跳过的陈旧帧不计入（见
    /// [`DecodeShared::stale_skipped`]）。
    pub(super) decoded_frames: Arc<AtomicU32>,
    /// 「解码全部、呈现最新」（W4-2）：因陈旧被跳过呈现的整帧数（只解码维持参考链）。
    pub(super) stale_skipped: Arc<AtomicU32>,
    /// 「解码全部、呈现最新」（W4-2）：陈旧帧中仍被呈现的整帧数（每
    /// [`STALE_PRESENT_EVERY`] 帧的强制呈现、IDR、补丁基底帧等）。
    pub(super) stale_presented: Arc<AtomicU32>,
    /// 解码任务**已应用**到合成帧的补丁批数（主循环每秒 `swap(0)` 取走，填进
    /// [`SessionStats::Decode`] 的 `patches` 字段）。
    ///
    /// 计数放在解码侧而不是主循环：**收到**的补丁可能因等待关键帧/几何不符被丢弃，
    /// 只有真正交给 `on_patch` 的才算生效。
    pub(super) applied_patches: Arc<AtomicU32>,
    /// 当前估计的**对端时钟相对本端偏差**（微秒；[`UNKNOWN_OFFSET`] = 尚未估计）。
    ///
    /// 主循环在心跳 ack 上更新它（最小 RTT 样本优先 + EMA），解码任务读它算端到端延迟。
    pub(super) clock_offset_us: Arc<AtomicI64>,
    /// 解码任务最近一次算出的端到端延迟（毫秒；采集完成 → 解码完成）。
    pub(super) e2e_ms: Arc<AtomicU32>,
    /// 诊断：主循环与解码任务共享的分阶段延迟窗口（见 [`crate::latency`]）。
    pub(super) latency: Arc<std::sync::Mutex<LatencyWindow>>,
    /// 视频暂停标志（会话窗口关闭/隐藏时由 UI 置位，恢复时清除）。
    ///
    /// 主循环在暂停期间把画面包/补丁/丢弃（见 [`super::loop_ops::IngestPipeline`]），解码
    /// 任务也会跳过失联前已入队的积压——两条路都不解码、不进 sink，窗口不可见时零解码开销。
    /// 恢复时主循环请求一张关键帧，参考链从那张 IDR 重建。
    pub(super) paused: Arc<AtomicBool>,
}

impl DecodeShared {
    pub(super) fn new() -> Self {
        Self {
            decode_ms: Arc::new(AtomicU32::new(0)),
            decoded_frames: Arc::new(AtomicU32::new(0)),
            stale_skipped: Arc::new(AtomicU32::new(0)),
            stale_presented: Arc::new(AtomicU32::new(0)),
            applied_patches: Arc::new(AtomicU32::new(0)),
            clock_offset_us: Arc::new(AtomicI64::new(UNKNOWN_OFFSET)),
            e2e_ms: Arc::new(AtomicU32::new(0)),
            latency: Arc::new(std::sync::Mutex::new(LatencyWindow::new())),
            paused: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// 画面解码任务：从 [`DecodeQueue`] 取原始载荷，串行解码后交给 [`FrameSink`]。
///
/// 独立成任务是为了把 CPU 密集的解码移出会话 `select!` 循环（见 `run_controller` 的说明）。
/// 取消一旦触发即退出；队列关闭（会话结束）时把已入队的载荷解完再退出，保证顺序不乱。
///
/// # 丢弃与恢复（**改动前先读这段**）
///
/// 控制器**可以**丢帧（解码跟不上时不可避免），但视频是时域编码：丢掉一个 P 帧会断掉参考链，
/// 后续引用它的帧在解码端永远解不出来。故本任务维护「参考链是否完好」这一状态：
///
/// - **参考链断了**（序号断层 / 解码失败 / 配置失败 / 补丁没有基底）：进入 `awaiting_keyframe`
///   并**丢弃后续非关键帧**，直到一张关键帧被取出。
/// - **关键帧一被取出就恢复**：IDR 是新的参考链起点，排在它之后的 P 帧可以按序解码，不必等
///   IDR 解完。旧实现在这里晚了一步（等解码成功才恢复），真机上 IDR 解码本身可能 445 ms，
///   期间到达的 P 帧全被丢 → 再断链 → 再请你一张 IDR。
/// - **不因丢包销毁解码器**：H.264 / VP9 解码器都能直接吃下一张 IDR 重新同步，重建实例只会
///   让恢复更慢（还要重新 configure）。只有**解码器自己坏了**（`decode` 返回错误、
///   `configure` 失败、`rt-decode` 线程里 `decode` panic）才重建。
/// - **序号**只在「本任务实际看到的包」之间比较：主循环有意丢掉的包根本到不了这里，
///   因此丢弃不会再表现成断层（见 [`seq_is_gap`]）。
/// - **不在这里发请求**：本任务只把「链断了 / IDR 解出来了」经 [`DecodeNotice`] 告诉主循环，
///   由主循环的 [`KeyframeGate`] 统一去重、限频、重试。旧实现把限频状态放在这里，而本任务
///   正卡在几百毫秒的同步 `decode` 里（`rt-decode` 线程），重试 tick 也被一起挡住。
///
/// 被控端会周期性发关键帧作兜底，但**不能只靠它**——请求关键帧是断链后唯一的快速恢复路径。
///
/// # 解码耗时（阶段 3）
///
/// 每次 `decode` 的耗时写进 [`DecodeShared::decode_ms`]，由主循环每秒读一次填进 `QosFeedback`。
/// 它是被控端「降编码分辨率」的**唯一**依据（4K 解码实测 37–58 ms 是瓶颈，编码仅 7.9/7.7 ms
/// 不是）。
///
/// **语义随数据面而变化**：VP9 的 `decode()` 含 I444→RGBA 转换；Windows H.264 硬件路径现在
/// 只解码 + 打包 NV12，NV12→RGBA 的 CPU 转换被移到 GUI 线程（阶段 1b 会换成 GPU 着色器），
/// 因此 B1 过渡期 H.264 的 `decode_ms` **不含**颜色转换，读数会比旧版本低。QoS 阈值暂不改，
/// 待着色器落地、转换成本重新可见后再校准。
/// 按 codec 取解码器工厂：VP9 用内置实现，H.264/H.265 用注入实现（未注入则为 `None`）。
fn decoder_factory_for(
    codec: CodecId,
    h264_decoder_factory: Option<&Arc<dyn VideoDecoderFactory>>,
    h265_decoder_factory: Option<&Arc<dyn VideoDecoderFactory>>,
) -> Option<Arc<dyn VideoDecoderFactory>> {
    match codec {
        CodecId::Vp9 => Some(vp9_decoder_factory()),
        CodecId::H264 => h264_decoder_factory.cloned(),
        CodecId::H265 => h265_decoder_factory.cloned(),
    }
}

/// 解码任务 → 主循环的通知（进程内，**不上线**）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DecodeNotice {
    /// 参考链断了：主循环据此丢 P 帧（[`ChainGate`]），并按 [`KeyframeGate`] 请求 IDR。
    Broken {
        /// 出事的那台显示器（被控端只认自己正在采集的那台）。
        display: u32,
        /// 原因（只进管理面，不进线上协议）。
        reason: KeyframeReason,
    },
    /// 关键帧已成功解出：本次等待事件结束。
    Satisfied,
}

/// 告诉主循环「这台显示器的参考链断了」。
///
/// 通道无界且主循环常驻接收端，故不会阻塞也不会失败（`send` 只在对端被 drop 后返回 `Err`，
/// 而那时会话已经在收尾）。去重/限频在 [`KeyframeGate`] 里做，这里可以放心地每帧都发。
fn note_broken(tx: &mpsc::UnboundedSender<DecodeNotice>, display: u32, reason: KeyframeReason) {
    let _ = tx.send(DecodeNotice::Broken { display, reason });
}

/// 解码侧的断链上报：**队列里已经有关键帧时不报**。
///
/// 关键帧一到就恢复，这时再让主循环关闸门/再请一张 IDR 都是多余的——而且闸门的打开条件是
/// 「关键帧**入队**」，那张关键帧已经入过队了，关上去就会一直关着，直到再骗一张 IDR。
fn report_break(
    queue: &DecodeQueue,
    tx: &mpsc::UnboundedSender<DecodeNotice>,
    display: u32,
    reason: KeyframeReason,
) {
    if !queue.has_keyframe() {
        note_broken(tx, display, reason);
    }
}

/// 投递给常驻 `rt-decode` 线程的一次 `decode` 工作。
pub(super) struct DecodeWork {
    /// 解码器实例（线程独占执行；正常返回时随回执原样交还）。
    decoder: Box<dyn VideoDecoderApi>,
    /// 待解码的压缩帧载荷。
    data: Vec<u8>,
    /// 回执端：把结果/panic/解码器交回 [`decode_loop`]。
    reply: oneshot::Sender<DecodeReply>,
}

/// 常驻 `rt-decode` 线程的回执。
pub(super) enum DecodeReply {
    /// `decode` 正常返回（`Ok`/`Err` 原样带回，附本次墙钟耗时）。
    Done {
        /// 原解码器实例（供后续 `configure` / `decode`）。
        decoder: Box<dyn VideoDecoderApi>,
        /// `decode` 的返回值。
        result: RemoteResult<Option<crate::video::DecodedVideoFrame>>,
        /// `decode` 调用耗时（与旧 `spawn_blocking` 里 `started.elapsed()` 同口径）。
        elapsed: Duration,
    },
    /// 本次调用无法完成：`decode` panic（解码器已随栈展开丢弃）或线程不可用/已退出。
    Failed(RemoteError),
}

/// 每会话常驻解码线程（`rt-decode`）的句柄。
///
/// 旧实现每帧一次 `tokio::task::spawn_blocking`：既要进阻塞线程池排队派发，解码器对象还会
/// 随闭包在池线程间迁移（COM 是线程局部的，MFT 每帧都要重新 `CoInitializeEx`）。这里改为
/// 会话级常驻 OS 线程（首次 `submit` 时按需创建，纯音频/无视频会话不为此多开线程）：
/// `decode_loop` 把解码器与压缩载荷经无界通道送入、用 `oneshot` 等回执——**只替换 `decode`
/// 执行的线程归属**，`decode_loop` 的状态机（codec 切换 / `configure` / `Reset` / 帧率 /
/// 补丁批 / 慢解码看门狗 / 呈现节流 / 统计 / 通知）原样留在异步任务上。
///
/// 线程用 `catch_unwind` 兜住 `decode` panic：panic 时解码器已随栈展开丢弃，线程回传
/// [`DecodeReply::Failed`] 后继续存活接下一单；`decode_loop` 按既有「解码失败」路径重建。
/// 会话结束/取消时调用 [`DecodeWorker::shutdown`]（`Drop` 兜底）：丢弃发送端关闭通道，空闲
/// 线程随即退出并 join；若线程卡在阻塞的 `decode` 调用里，短时间等待后分离（与旧
/// `spawn_blocking` 丢弃 join 句柄同语义），不拖死收尾。
pub(super) struct DecodeWorker {
    /// 工作投递端；`None` = 线程尚未启动或已失效（下次投递时重建）。
    pub(super) tx: Option<mpsc::UnboundedSender<DecodeWork>>,
    /// 常驻线程句柄（`shutdown` 时回收或分离）。
    handle: Option<std::thread::JoinHandle<()>>,
}

impl DecodeWorker {
    /// 空句柄：首次 `submit` 时按需起线程。
    pub(super) fn new() -> Self {
        Self {
            tx: None,
            handle: None,
        }
    }

    /// 确保常驻线程在跑；通道已关闭（线程意外退出）时回收并重建。返回是否可用。
    fn ensure_thread(&mut self) -> bool {
        if self.tx.as_ref().is_some_and(|tx| !tx.is_closed()) {
            return true;
        }
        self.tx = None;
        if let Some(handle) = self.handle.take() {
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        let (tx, rx) = mpsc::unbounded_channel::<DecodeWork>();
        match std::thread::Builder::new()
            .name("rt-decode".into())
            .spawn(move || decode_worker_loop(rx))
        {
            Ok(handle) => {
                self.tx = Some(tx);
                self.handle = Some(handle);
                true
            }
            Err(err) => {
                warn!(error = %err, "解码线程创建失败");
                false
            }
        }
    }

    /// 把一次 `decode` 投给 `rt-decode` 线程并返回回执接收端。
    ///
    /// 失败时解码器随 [`DecodeWork`] 一起被丢弃（调用方走「解码失败重建」路径）。
    ///
    /// # Errors
    /// 线程创建失败或投递时通道已断开（线程已退出）时返回 [`RemoteError::Platform`]。
    pub(super) fn submit(
        &mut self,
        decoder: Box<dyn VideoDecoderApi>,
        data: Vec<u8>,
    ) -> RemoteResult<oneshot::Receiver<DecodeReply>> {
        if !self.ensure_thread() {
            return Err(RemoteError::Platform("解码线程创建失败".to_owned()));
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        let work = DecodeWork {
            decoder,
            data,
            reply: reply_tx,
        };
        let send_failed = match self.tx.as_ref() {
            Some(tx) => tx.send(work).is_err(),
            None => return Err(RemoteError::Platform("解码线程不可用".to_owned())),
        };
        if send_failed {
            // 线程在投递前退出（不应发生）：标记失效，下一帧重建。
            self.tx = None;
            return Err(RemoteError::Platform("解码线程已退出".to_owned()));
        }
        Ok(reply_rx)
    }

    /// 会话收尾：关闭投递通道并尽量回收常驻线程；返回是否已 join 回收。
    ///
    /// 空闲线程收到通道关闭后立即退出；若线程正卡在阻塞的 `decode` 里（平台解码器挂死），
    /// 短暂等待（先让出调度、再短睡眠，上限约 24 ms）后放弃句柄 = 分离——它返回后见通道
    /// 关闭自行退出，不会为收尾拖死会话，也不会每会话堆积多条线程。
    pub(super) fn shutdown(&mut self) -> bool {
        self.tx = None;
        let Some(handle) = self.handle.take() else {
            return true;
        };
        for attempt in 0..32u32 {
            if handle.is_finished() {
                let _ = handle.join();
                return true;
            }
            if attempt < 8 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        false
    }
}

impl Drop for DecodeWorker {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// `rt-decode` 线程主体：串行执行投递来的 `decode`，每次经 `oneshot` 回执。
///
/// `decode` 可能 panic（平台解码器 bug）：用 `catch_unwind` 吞掉并回传
/// [`DecodeReply::Failed`]，线程保持存活继续接下一单（解码器已在栈展开中丢弃）。
fn decode_worker_loop(mut rx: mpsc::UnboundedReceiver<DecodeWork>) {
    while let Some(DecodeWork {
        mut decoder,
        data,
        reply,
    }) = rx.blocking_recv()
    {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let started = Instant::now();
            let result = decoder.decode(&data);
            let elapsed = started.elapsed();
            (decoder, result, elapsed)
        }));
        let message = if let Ok((decoder, result, elapsed)) = outcome {
            DecodeReply::Done {
                decoder,
                result,
                elapsed,
            }
        } else {
            warn!("rt-decode 线程捕获到解码 panic（解码器已丢弃，线程继续接单）");
            DecodeReply::Failed(RemoteError::Codec("解码线程 panic".to_owned()))
        };
        // 回执端已丢弃（`decode_loop` 被取消/退出）时消息随 `send` 失败就地 drop——
        // 解码器仍在它所属的 `rt-decode` 线程上释放。
        if reply.send(message).is_err() {
            debug!("解码回执端已关闭（解码任务已退出）");
        }
    }
}

#[expect(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "序号断层/关键帧等待/解码器重建/切 codec 是一条不可分割的状态机，拆开反而要来回传状态；\
              工厂按 codec 分两个是协商的直接结果，打包成结构体只会多一层解构"
)]
pub(super) async fn decode_loop(
    queue: Arc<DecodeQueue>,
    notice_tx: mpsc::UnboundedSender<DecodeNotice>,
    sink: std::sync::Arc<dyn FrameSink>,
    cancel: CancellationToken,
    decode_shared: Arc<DecodeShared>,
    h264_decoder_factory: Option<Arc<dyn VideoDecoderFactory>>,
    h265_decoder_factory: Option<Arc<dyn VideoDecoderFactory>>,
    stats: SessionStatsReporter,
) {
    let mut codec: Option<CodecId> = None;
    let mut decoder: Option<Box<dyn VideoDecoderApi>> = None;
    // 已上报给 UI 的解码器信息（A3；**只在变化时**发，避免每秒刷一条一模一样的读数）。
    let mut last_decoder_info: Option<DecoderInfo> = None;
    // 当前解码器已经 `configure` 过的编码尺寸；`None` = 新实例，首个包必须先 configure。
    // 尺寸来自 `VideoPacket`（即编码尺寸），**不是** `ScreenConfig`——后者不经过解码队列。
    let mut configured_dims: Option<(u32, u32)> = None;
    // 参考链已断，只等 IDR。**关键帧一被取出就清**（不必等它解完）。
    let mut awaiting_keyframe = false;
    // 进入等待的原因：补丁在没有基底时被跳过要沿用同一原因重发（见下方 `DecodeNotice`）。
    let mut awaiting_reason = KeyframeReason::DecodeError;
    // 下一个期望的帧序号（只在**本任务实际看到**的包之间比较；见 [`seq_is_gap`]）。
    let mut expected_seq: Option<u64> = None;
    // 上一次**解码完成**的时刻（`now_us()`）。真机的 300–505 ms 单帧停顿 18/18 次都出现在
    // 「距上一帧超过 600 ms 的空闲」之后，故把空闲间隔一并打进逐帧日志，现场才能对上号。
    let mut last_decode_done_us: u64 = 0;
    // 「解码全部、呈现最新」的呈现节流状态（W4-2；只影响是否 `on_frame`，不影响解码/补丁）。
    let mut present_throttle = PresentThrottle::new();
    // 慢解码健康兜底（W4-3）：通常只观察，异常持续时触发一次「重建解码器 + 请求关键帧」。
    let mut slow_decode = SlowDecodeWatch::default();
    // 目标帧率（解码器 operating-rate/PTS 节奏提示；由 `DecodeJob::SetFrameRate` 更新）。
    let mut target_fps: u32 = 60;
    // 会话级常驻解码线程（`rt-decode`，见 [`DecodeWorker`]）：`decode` 调用都投给它执行，
    // 不再每帧 `spawn_blocking`、解码器也不再在阻塞池线程间迁移。
    let mut worker = DecodeWorker::new();
    // 本任务只发「断链 / IDR 解出」通知；请求的去重、限频与重试全部在主循环的
    // [`KeyframeGate`] 里（本任务会卡在同步解码里，放这里的 tick 会被一起挡住）。
    loop {
        let job = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            job = queue.pop() => match job {
                Some(job) => job,
                None => break,
            },
        };
        // 视频暂停期间：暂停前已入队的画面包/补丁直接丢弃（不调解码器、不进 sink），
        // 避免窗口关闭后仍为不可见的画面解码。恢复时主循环会请求关键帧。
        if decode_shared.paused.load(Ordering::Relaxed)
            && matches!(&job, DecodeJob::Packet { .. } | DecodeJob::Region { .. })
        {
            continue;
        }
        // `display` 会与 tracing 宏展开里引入的 `field::display` 撞名，故绑定名用 monitor。
        let (monitor, seq, packet_codec, flags, width, height, data, capture_ts_us, recv_us) =
            match job {
                DecodeJob::SelectCodec(selected) => {
                    // 换 codec：旧解码器的参考帧不可用，重置并等新 codec 的关键帧。
                    if codec != Some(selected) {
                        debug!(?selected, "切换解码器 codec");
                        codec = Some(selected);
                        decoder = None;
                        // **只建解码器、不 configure**：尺寸由首个 `VideoPacket` 给出。
                        configured_dims = None;
                        awaiting_keyframe = true;
                        expected_seq = None;
                        present_throttle.reset();
                        slow_decode.on_new_decoder();
                        if let Some(factory) = decoder_factory_for(
                            selected,
                            h264_decoder_factory.as_ref(),
                            h265_decoder_factory.as_ref(),
                        ) {
                            match factory.create() {
                                Ok(dec) => {
                                    report_decoder_info(
                                        &stats,
                                        &mut last_decoder_info,
                                        dec.as_ref(),
                                    );
                                    decoder = Some(dec);
                                }
                                // 创建失败不必终止：首个关键帧到达时会再试一次（下方 `is_none` 分支）。
                                Err(err) => warn!(error = %err, "解码器创建失败"),
                            }
                        } else {
                            warn!(?selected, "没有对应 codec 的解码器工厂");
                        }
                    }
                    continue;
                }
                // 第 2 级冻结自愈（主循环发起）：解码器实例与参考链状态一律作废，等下一张关键帧
                // 时按下方 `decoder.is_none()` 分支重建并 configure。与「解码失败 / 配置失败」
                // 完全同一条恢复路径，只是触发源是主循环的 `DecodeJob::Reset`。
                DecodeJob::SetFrameRate(fps) => {
                    target_fps = fps.clamp(1, 240);
                    if let Some(dec) = decoder.as_mut() {
                        dec.set_frame_rate(target_fps);
                    }
                    continue;
                }
                DecodeJob::Reset => {
                    info!(?codec, "画面冻结自愈：按主循环要求重置解码器与参考链");
                    decoder = None;
                    configured_dims = None;
                    awaiting_keyframe = true;
                    awaiting_reason = KeyframeReason::DecodeError;
                    expected_seq = None;
                    present_throttle.reset();
                    slow_decode.on_new_decoder();
                    continue;
                }
                // 补丁批：校验/解压后交给 `FrameSink::on_patch`。
                //
                // **顺序保证**：补丁与全帧都从本函数出队，所以 `on_patch` 必然排在前一个
                // `on_frame`（或前一批补丁）之后——UI 侧的持久合成帧因此可以盲目按矩形覆写。
                // 补丁**不占用** `expected_seq`（被控端在补丁模式下不产全帧，视频序号不前进），
                // 退出补丁模式后的第一个全帧仍与解码端的期望值连续。
                DecodeJob::Region {
                    display: monitor,
                    width,
                    height,
                    rects,
                    capture_ts_us,
                    recv_us,
                } => {
                    // 诊断：包到达 → 本批被取走的队列等待（补丁没有解码耗时）。
                    let recv_q_us = now_us().saturating_sub(recv_us);
                    if latency::enabled() {
                        latency::record(&decode_shared.latency, Stage::RecvQueue, recv_q_us);
                    }
                    // 空批 = 保活（主循环已过滤；这里兜底，避免未来的调用方把空批当一帧上屏）。
                    if rects.is_empty() {
                        continue;
                    }
                    // 丢弃分两类，**只有一类可以静默**：正在等 IDR 时关键帧请求已经在途，再请
                    // 一次只会浪费限频窗口；其余任何丢弃都必须换回一个关键帧（补丁丢一个，
                    // 画面就永久缺一块）。
                    //
                    // 因此 codec / 几何检查排在 `awaiting_keyframe` **之前**：几何不符意味着
                    // 我们的合成帧基底与对端以为的不是同一块缓冲，这正是必须换回全帧的理由，
                    // 即使此刻已经在等 IDR。
                    if !matches!(codec, Some(CodecId::H264 | CodecId::H265)) {
                        debug!(monitor, ?codec, "非 H.264 会话收到补丁，丢弃并请求关键帧");
                        awaiting_reason = KeyframeReason::DecodeError;
                        report_break(&queue, &notice_tx, monitor, awaiting_reason);
                        continue;
                    }
                    if configured_dims != Some((width, height)) {
                        debug!(
                            monitor,
                            width,
                            height,
                            ?configured_dims,
                            "补丁尺寸与当前合成帧不符，丢弃并请求关键帧"
                        );
                        awaiting_keyframe = true;
                        awaiting_reason = KeyframeReason::DecodeError;
                        report_break(&queue, &notice_tx, monitor, awaiting_reason);
                        continue;
                    }
                    if awaiting_keyframe {
                        // 还没有可应用的全帧基底。**不能静默**：这里必须保证真的有一条
                        // `RequestKeyframe` 在途（或会在重试窗口内发出），否则画面会永久冻结。
                        // 主循环的 [`KeyframeGate`] 本来就在等待期间重试，这条通知只是把「画面
                        // 还在缺基底」这个事实持续告诉它（同一显示器/原因会被去重），这样即使
                        // 某次请求被限频或丢失，也不会没有人补发。
                        report_break(&queue, &notice_tx, monitor, awaiting_reason);
                        continue;
                    }
                    let mut patches = Vec::with_capacity(rects.len());
                    let mut failed = false;
                    for rect in &rects {
                        let Some(patch) = decode_region_rect(width, height, rect) else {
                            failed = true;
                            break;
                        };
                        patches.push(patch);
                    }
                    if failed {
                        // 整批丢弃：解压/校验只做了一半也没有可应用的部分，半批补丁同样会让
                        // 画面缺块。
                        debug!(
                            monitor,
                            width, height, "补丁矩形非法或解压失败，丢弃整批并请求关键帧"
                        );
                        awaiting_keyframe = true;
                        awaiting_reason = KeyframeReason::DecodeError;
                        report_break(&queue, &notice_tx, monitor, awaiting_reason);
                        continue;
                    }
                    let patch_bytes = patches.iter().fold(0_u64, |acc, rect| {
                        acc.saturating_add(u64::try_from(rect.nv12.len()).unwrap_or(u64::MAX))
                    });
                    sink.on_patch(DecodedPatch {
                        display: monitor,
                        width,
                        height,
                        rects: patches,
                        capture_ts_us,
                    });
                    decode_shared
                        .applied_patches
                        .fetch_add(1, Ordering::Relaxed);
                    // 补丁的端到端：采集完成 → 本端应用完成（与全帧同一套公式）。
                    let offset = decode_shared.clock_offset_us.load(Ordering::Relaxed);
                    let e2e_ms = elapsed_ms(now_us(), offset, capture_ts_us);
                    decode_shared.e2e_ms.store(e2e_ms, Ordering::Relaxed);
                    if latency::enabled() {
                        let e2e_micros = u64::from(e2e_ms).saturating_mul(1000);
                        latency::record(&decode_shared.latency, Stage::CaptureToDecode, e2e_micros);
                        if latency::frame_logs() || e2e_micros > latency::slow_threshold_us() {
                            info!(
                                target: "latency",
                                "controller_patch bytes={} recv_q_us={} capture_to_recv_ms={} e2e_ms={}",
                                patch_bytes,
                                recv_q_us,
                                elapsed_ms(recv_us, offset, capture_ts_us),
                                e2e_ms
                            );
                        }
                    }
                    continue;
                }
                DecodeJob::Packet {
                    display,
                    seq,
                    codec: packet_codec,
                    flags,
                    width,
                    height,
                    data,
                    capture_ts_us,
                    recv_us,
                } => (
                    display,
                    seq,
                    packet_codec,
                    flags,
                    width,
                    height,
                    data,
                    capture_ts_us,
                    recv_us,
                ),
            };
        // 诊断：包到达 → 解码任务取走（解码队列等待）。`recv_us == 0` 是测试构造的哨兵，
        // 不能拿「进程启动至今」去减，否则汇总会被一个巨大值污染。
        let recv_q_us = if latency::enabled() && recv_us != 0 {
            let us = now_us().saturating_sub(recv_us);
            latency::record(&decode_shared.latency, Stage::RecvQueue, us);
            us
        } else {
            0
        };
        // 诊断：载荷字节数（`data` 稍后会被移进 `rt-decode` 线程）。
        let packet_bytes = u64::try_from(data.len()).unwrap_or(u64::MAX);
        // 兜底：正常情况下 `SelectCodec` 一定先到；万一对端漏发，用视频包自带的 codec。
        // 换解码器 ⇒ 旧参考帧作废，必须等关键帧。
        if codec.is_none() {
            codec = Some(packet_codec);
            decoder = None;
            configured_dims = None;
            awaiting_keyframe = true;
        }

        // 声明尺寸的纵深防御：真正的解码尺寸由码流决定（下方解码后还会再校验一次），但先挡掉
        // 明显非法的声明，避免把畸形值传下去。
        if width == 0 || height == 0 || width > MAX_FRAME_DIM || height > MAX_FRAME_DIM {
            warn!(monitor, width, height, "视频包声明的编码尺寸非法，丢弃");
            continue;
        }

        let keyframe = flags & VIDEO_FLAG_KEYFRAME != 0;
        // 序号断层 = 真的漏了包（主循环有意丢的包根本到不了这里）→ 参考链已断。
        //
        // **不销毁解码器**：H.264 / VP9 都能直接吃下一张 IDR 重新同步，重建实例只会让恢复
        // 更慢。旧实现在这里 `decoder = None`，于是一次丢帧就换一次重建 + 一次多余的 IDR。
        if seq_is_gap(expected_seq, seq, keyframe) {
            debug!(seq, ?expected_seq, "视频序号断层，等待关键帧后恢复");
            awaiting_keyframe = true;
            awaiting_reason = KeyframeReason::SeqGap;
            // 队列里已经有一张关键帧排着就不再上报：请求只会多花 200–400 KB 带宽
            // （见 [`report_break`]）。
            report_break(&queue, &notice_tx, monitor, awaiting_reason);
        }
        // 期望值对**每一个看到的包**推进（含下面被丢弃的那些）：本任务主动丢弃的包不应该在
        // 下一个包上再表现成一次「断层」。
        expected_seq = Some(seq.wrapping_add(1));

        // 关键帧**一被取出**就恢复：它是新的参考链起点，排在它之后的 P 帧在队列里天然排在
        // 它后面、可以按序解码。旧实现等解码成功才恢复，真机上 IDR 解码本身可能 445 ms，
        // 期间到达的 P 帧全被丢 → 再断链 → 再换一张 IDR。
        if keyframe {
            awaiting_keyframe = false;
        }
        if awaiting_keyframe && !keyframe {
            continue;
        }
        // 尚无解码器时必须从关键帧起步，否则 P 帧无从参考。
        if decoder.is_none() && !keyframe {
            awaiting_keyframe = true;
            awaiting_reason = KeyframeReason::NoDecoder;
            report_break(&queue, &notice_tx, monitor, awaiting_reason);
            continue;
        }
        if decoder.is_none() {
            let factory = codec.and_then(|codec| {
                decoder_factory_for(
                    codec,
                    h264_decoder_factory.as_ref(),
                    h265_decoder_factory.as_ref(),
                )
            });
            let Some(factory) = factory else {
                warn!(?codec, "没有对应 codec 的解码器工厂，丢弃本帧并等待关键帧");
                awaiting_keyframe = true;
                awaiting_reason = KeyframeReason::NoDecoder;
                report_break(&queue, &notice_tx, monitor, awaiting_reason);
                continue;
            };
            match factory.create() {
                Ok(dec) => {
                    report_decoder_info(&stats, &mut last_decoder_info, dec.as_ref());
                    decoder = Some(dec);
                    // 新实例尚未 configure：下面立即按本包的编码尺寸配置。
                    configured_dims = None;
                    slow_decode.on_new_decoder();
                }
                Err(err) => {
                    warn!(error = %err, "解码器创建失败");
                    continue;
                }
            }
        }
        // 生命周期钩子：新解码器首次收到包、或编码尺寸变化时先 configure 再 decode。
        // 尺寸来源是**本包**的 `width`/`height`（编码尺寸）；`ScreenConfig` 不经过解码队列。
        if configured_dims != Some((width, height)) {
            let result = match decoder.as_mut() {
                Some(dec) => {
                    dec.set_frame_rate(target_fps);
                    dec.configure(width, height)
                }
                None => Err(RemoteError::Platform("解码器不存在".to_owned())),
            };
            match result {
                Ok(()) => {
                    configured_dims = Some((width, height));
                    // 硬件解码器可能到 configure 之后才知道真正的后端（DXVA 还是软件回退）。
                    if let Some(dec) = decoder.as_ref() {
                        report_decoder_info(&stats, &mut last_decoder_info, dec.as_ref());
                    }
                }
                Err(err) => {
                    // 与解码失败同款处理：配置失败的实例不可信，丢弃并等下一个关键帧。
                    warn!(error = %err, width, height, "解码器配置尺寸失败，重置解码器并请求关键帧");
                    decoder = None;
                    configured_dims = None;
                    awaiting_keyframe = true;
                    awaiting_reason = KeyframeReason::ConfigureFailed;
                    report_break(&queue, &notice_tx, monitor, awaiting_reason);
                    continue;
                }
            }
        }
        // 解码是同步的重活（1080p 单帧十几毫秒，4K 更久）：直接跑在 async worker 上会与
        // 网络读循环/心跳抢线程。只把**这一次** `decode` 调用投进会话级常驻 `rt-decode`
        // 线程（见 [`DecodeWorker`]）；上面的状态机（序号断层/等 IDR/重建解码器）以及下面
        // 的呈现/统计/恢复逻辑仍原样跑在 runtime 上。
        //
        // 安全性：`VideoDecoderApi: Send`，且解码器是**独占**的（`Box<dyn ...>` 只有这里
        // 持有），所以移进工作项、由回执拿回来再放回 `decoder` 是安全的。MFT 的 COM 初始化
        // 是线程局部的（每次 `decode` 自己 `CoInitializeEx`），现在始终落在同一条常驻 OS
        // 线程上（不再随阻塞池线程迁移）；VP9 没有线程亲和。
        //
        // `decoder == None` 的分支保持原样（本包之前已决定丢弃/等关键帧）。
        let Some(dec) = decoder.take() else {
            continue;
        };
        // 本次解码开始前的空闲间隔：上一帧解码完成 → 现在。`0` = 本次会话首个可解码帧。
        let idle = idle_ms(now_us(), last_decode_done_us);
        let reply = match worker.submit(dec, data) {
            Ok(reply_rx) => reply_rx.await.unwrap_or_else(|_| {
                DecodeReply::Failed(RemoteError::Platform(
                    "解码线程已退出（回执通道断开）".to_owned(),
                ))
            }),
            Err(err) => DecodeReply::Failed(err),
        };
        let decode_done_us = now_us();
        match reply {
            DecodeReply::Done {
                decoder: dec,
                result,
                elapsed,
            } => match result {
                Ok(Some(frame)) => {
                    // 子阶段读数要在把解码器放回 `decoder` 之前读（`decoder` 另行持有它）。
                    let phase = dec.last_decode_timings();
                    // 喂给 QoS 的 `decode_ms` **剔除渲染背压等待**（安卓 Surface 输出专用；
                    // 其余平台 `credit_wait_us == 0`）：等渲染线程取走上一帧是上屏节奏问题，
                    // 不是解码算力，混进来会让 QoS 把"渲染慢"误判成"解码器饱和"而乘性降帧。
                    // 日志里的 `dec_us` / `submit_us..color_us` 仍报完整墙钟耗时，便于对账。
                    let credit_us = phase.credit_wait_us;
                    let pure = elapsed.saturating_sub(Duration::from_micros(credit_us));
                    let decode_ms = u32::try_from(pure.as_millis()).unwrap_or(u32::MAX);
                    decode_shared.decode_ms.store(decode_ms, Ordering::Relaxed);
                    // W4-3 慢解码兜底：纯解码耗时（同 `decode_ms` 口径）连续超过 `2 × 帧间隔`
                    // 或单帧 >500 ms 时，稍后丢弃当前实例并走既有「重建 + 请求关键帧」路径。
                    let pure_us = u64::try_from(pure.as_micros()).unwrap_or(u64::MAX);
                    let rebuild_decoder =
                        slow_decode.observe(pure_us, capture_ts_us, keyframe, decode_done_us);
                    awaiting_keyframe = false;
                    // IDR 已**解出**：本次等待事件结束，主循环清空重试状态（下一次断链会立刻重发）。
                    // 注意主循环的入队闸门比这里早一步打开（IDR 入队即打开），两者语义不同：
                    // 这里管「还要不要发请求」，那边管「还要不要丢 P 帧」。
                    if keyframe {
                        let _ = notice_tx.send(DecodeNotice::Satisfied);
                    }
                    // 端到端（D2）：采集完成 → 本端解码完成。偏差未知/时间戳缺失时给 0
                    // （见 [`crate::clock::elapsed_ms`]）。
                    let offset = decode_shared.clock_offset_us.load(Ordering::Relaxed);
                    let e2e_ms = elapsed_ms(now_us(), offset, capture_ts_us);
                    decode_shared.e2e_ms.store(e2e_ms, Ordering::Relaxed);
                    if latency::enabled() {
                        let decode_micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
                        let e2e_micros = u64::from(e2e_ms).saturating_mul(1000);
                        latency::record(&decode_shared.latency, Stage::Decode, decode_micros);
                        latency::record(&decode_shared.latency, Stage::CaptureToDecode, e2e_micros);
                        if latency::frame_logs() || e2e_micros > latency::slow_threshold_us() {
                            info!(
                                target: "latency",
                                "controller seq={} idr={} bytes={} recv_q_us={} idle_ms={} dec_us={} capture_to_recv_ms={} e2e_ms={} backlog={}",
                                seq,
                                flags & VIDEO_FLAG_KEYFRAME != 0,
                                packet_bytes,
                                recv_q_us,
                                idle,
                                decode_micros,
                                elapsed_ms(recv_us, offset, capture_ts_us),
                                e2e_ms,
                                queue.backlog()
                            );
                        }
                        // 慢帧才打四段细分：空闲后的第一帧到底卡在 MFT 出帧、GPU 回读，
                        // 还是 CPU 转换，全在这一行里。默认实现（VP9）四项全 0。
                        if decode_micros > slow_decode_threshold_us() {
                            info!(
                                target: "latency",
                                "controller_decode_slow seq={} idle_ms={} dec_us={} submit_us={} output_us={} readback_us={} color_us={}",
                                seq,
                                idle,
                                decode_micros,
                                phase.submit_us,
                                phase.output_us,
                                phase.readback_us,
                                phase.color_us
                            );
                        }
                    }
                    let out_frame = DecodedFrame {
                        display: monitor,
                        width: frame.width,
                        height: frame.height,
                        seq,
                        rgba: frame.rgba,
                        nv12: frame.nv12,
                        capture_ts_us,
                        surface_id: frame.surface_id,
                    };
                    // 呈现节流（W4-2）：**解码全部、呈现最新**（见 [`DECODE_QUEUE`] /
                    // [`STALE_BACKLOG_MIN`] / [`STALE_PRESENT_EVERY`]）。解码已照常完成（参考链
                    // 不断），这一步只决定是否调用 `FrameSink::on_frame`：无积压/IDR/补丁基底/
                    // 队列排空后的最新帧立即呈现；积压时陈旧帧每 4 帧强制呈现一次、其余跳过。
                    // 积压阈值按当前帧间隔折算成「≈80 ms 的待解队列」：60 fps 下约 5 帧，
                    // 120 fps 下约 10 帧。旧口径固定 2 帧（60 fps 的 33 ms）在 120 档位会把
                    // 正常的 30–60 ms 抖动尾巴误判成陈旧，导致解码正常却每 3–4 帧才上屏一次
                    // （实测 4K120 上屏只有 22–52 fps，而收包/解码有 80–94 fps）；真正的长
                    // 停顿（>120 ms）仍由 `STALE_AGE_US` 与积压阈值兜住。
                    // 高刷新率（>60）单独折算：阈值 = ≈80 ms 的待解队列（120 fps 下约 10 帧）。
                    // 旧口径固定 2 帧（60 fps 的 33 ms）在 120 档位会把正常的 30–60 ms 抖动
                    // 尾巴误判成陈旧，解码正常却每 3–4 帧才上屏一次（实测 4K120 上屏只有
                    // 22–52 fps，而收包/解码有 80–94 fps）；60 fps 及以下保持旧口径不变。
                    // 必须用**目标帧率**折算，不能用相邻采集时间戳差：后者是逐帧瞬时值，被控端
                    // QoS 换档/暂停时会出现 30–50 ms 的大间隔，折算阈值掉到 2–3 帧，正常流水线
                    // 也会被误判陈旧（实测上屏 fps 秒级掉到 23–29）。
                    let threshold = if target_fps > 60 {
                        let interval_us = 1_000_000 / u64::from(target_fps);
                        usize::try_from(
                            (80_000_u64.saturating_add(interval_us.saturating_sub(1))
                                / interval_us.max(1))
                            .clamp(2, 16),
                        )
                        .unwrap_or(8)
                    } else {
                        STALE_BACKLOG_MIN
                    };
                    let view = queue.pending_view(threshold);
                    let ctx = PresentContext::for_frame(keyframe, capture_ts_us, view);
                    match present_throttle.decide(ctx) {
                        PresentOutcome::Skipped => {
                            decode_shared.stale_skipped.fetch_add(1, Ordering::Relaxed);
                            // 零拷贝占位帧（安卓 Surface）：解码输出要交还渲染侧消费并归还渲染
                            // 信用，但**不上屏**（`FrameSink::on_frame_stale` 的约定语义）；普通
                            // CPU 帧被跳过时直接丢弃即可（结果不上屏）。
                            if out_frame.is_surface_frame() {
                                sink.on_frame_stale(out_frame);
                            }
                        }
                        outcome => {
                            if matches!(outcome, PresentOutcome::ForcedStale) || ctx.stale {
                                decode_shared
                                    .stale_presented
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                            decode_shared.decoded_frames.fetch_add(1, Ordering::Relaxed);
                            sink.on_frame(out_frame);
                        }
                    }
                    if rebuild_decoder {
                        // 慢解码兜底（W4-3）：实例不可信/不适配，丢弃它并走与「解码失败」相同的
                        // 恢复路径——等下一张关键帧重建，经 `report_break` 由主循环统一请求 IDR。
                        drop(dec);
                        warn!(
                            seq,
                            pure_us,
                            interval_us = slow_decode.interval_us(),
                            "连续慢解码，重建解码器并请求关键帧"
                        );
                        decoder = None;
                        configured_dims = None;
                        awaiting_keyframe = true;
                        awaiting_reason = KeyframeReason::DecodeError;
                        present_throttle.reset();
                        report_break(&queue, &notice_tx, monitor, awaiting_reason);
                    } else {
                        decoder = Some(dec);
                    }
                }
                // 本批无输出（理论路径；`lag_in_frames = 1` 下每次都有）。
                Ok(None) => {
                    decoder = Some(dec);
                    awaiting_keyframe = false;
                }
                Err(err) => {
                    // **解码器自己坏了**（不是「参考链断了」）：这个实例不可信，重建并等下一个
                    // 关键帧。这是唯一需要重建解码器的路径——丢包/断层只需喂一张 IDR。
                    drop(dec);
                    warn!(error = %err, "画面解码失败，重置解码器并请求关键帧");
                    decoder = None;
                    configured_dims = None;
                    awaiting_keyframe = true;
                    awaiting_reason = KeyframeReason::DecodeError;
                    report_break(&queue, &notice_tx, monitor, awaiting_reason);
                }
            },
            DecodeReply::Failed(err) => {
                // 解码线程 panic（解码器已随栈展开丢弃）或线程不可用/已退出：只能重建实例并
                // 等下一个关键帧。与解码失败同款恢复路径，错误类型写进日志。
                warn!(error = %err, "画面解码失败，重置解码器并请求关键帧");
                decoder = None;
                configured_dims = None;
                awaiting_keyframe = true;
                awaiting_reason = KeyframeReason::DecodeError;
                report_break(&queue, &notice_tx, monitor, awaiting_reason);
            }
        }
        // 下一次「空闲间隔」的起点。失败/panic 也算一次解码尝试完成——它们同样结束了
        // 「解码器闲着」的状态，不计的话下一次正常解码会被报成超长空闲。
        last_decode_done_us = decode_done_us;
    }
    // 会话结束（队列排空/取消/任务被 abort）：收起常驻解码线程（`Drop` 兜底）。
    let _ = worker.shutdown();
    // 会话结束汇总本次呈现节流（W4-2）：只在真的发生过节流时打一条 debug，避免正常会话刷屏。
    let stale_skipped = decode_shared.stale_skipped.load(Ordering::Relaxed);
    let stale_presented = decode_shared.stale_presented.load(Ordering::Relaxed);
    if stale_skipped > 0 || stale_presented > 0 {
        debug!(
            stale_skipped,
            stale_presented, "解码任务结束：呈现节流（解码全部、呈现最新）统计"
        );
    }
}

/// 把解码器的后端信息上报给 UI，**只在变化时**发。
///
/// 解码任务持有解码器，UI 在另一个任务里——信息走既有的进程内 [`SessionStatsReporter`]，
/// 不新增线上变体（`SessionMessage` 里没有它，也不该有）。
fn report_decoder_info(
    stats: &SessionStatsReporter,
    last: &mut Option<DecoderInfo>,
    decoder: &dyn VideoDecoderApi,
) {
    let info = decoder.info();
    if last.as_ref() == Some(&info) {
        return;
    }
    info!(
        backend = %info.backend,
        name = %info.name,
        adapter = %info.adapter,
        hardware = info.hardware,
        "控制器解码器已就绪"
    );
    stats.report(SessionStats::DecoderInfo {
        backend: info.backend.clone(),
        adapter: info.adapter.clone(),
        hardware: info.hardware,
    });
    *last = Some(info);
}

/// 校验并解压一个补丁矩形；任何非法输入返回 `None`（调用方据此丢弃整批）。
///
/// 校验项与 [`ScreenPatch`] / [`crate::screen::DecodedNv12::apply_patch`] 的契约一字不差：
/// 坐标与尺寸全部为偶数、非零、落在声明帧内，解压后长度精确等于 `w*h*3/2`。控制器先把关，
/// UI 侧才不会拿到半个能应用的矩形。
///
/// zstd 解压带 `expected` 上限：超限即报错，不会按对端声明的尺寸无界分配。
fn decode_region_rect(
    frame_width: u32,
    frame_height: u32,
    rect: &RegionRect,
) -> Option<ScreenPatch> {
    let (x, y, width, height) = (rect.x, rect.y, rect.width, rect.height);
    if width == 0
        || height == 0
        || !width.is_multiple_of(2)
        || !height.is_multiple_of(2)
        || !x.is_multiple_of(2)
        || !y.is_multiple_of(2)
    {
        return None;
    }
    if x.checked_add(width)? > frame_width || y.checked_add(height)? > frame_height {
        return None;
    }
    let expected = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?
        .checked_mul(3)?
        .checked_div(2)?;
    let nv12 = if rect.flags & REGION_FLAG_ZSTD != 0 {
        zstd::bulk::decompress(&rect.data, expected).ok()?
    } else {
        if rect.data.len() != expected {
            return None;
        }
        rect.data.clone()
    };
    if nv12.len() != expected {
        return None;
    }
    Some(ScreenPatch {
        x,
        y,
        width,
        height,
        nv12,
    })
}

/// 两次解码完成之间的空闲间隔（毫秒），**纯函数**便于单测。
///
/// `last_done_us == 0` 是「本会话还没解码过」的哨兵，返回 0（不能拿进程启动至今去减，
/// 否则首个可解码帧会被报成一个巨大的空闲）。时钟倒退同样饱和成 0：这里只描述
/// 「闲置了多久」，负值是毫无意义的噪声，不该在日志里变成天文数字。
pub(super) fn idle_ms(now_us: u64, last_done_us: u64) -> u64 {
    if last_done_us == 0 {
        return 0;
    }
    now_us.saturating_sub(last_done_us) / 1000
}
