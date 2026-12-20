//! 控制器侧会话循环：握手 → 收画面 → 回传输入 → 心跳。
//!
//! 传输建立阶段已把 `Hello` 帧与中继的 `RequestRelay` 帧合并写出（见 [`crate::transport`]），
//! 因此这里**只等 `HelloAck`**。收到后派生会话密钥、装上 [`crate::crypto::Cipher`]，
//! 之后的帧全部加密。

use crate::audio::{AudioSink, AudioState, ReceivedAudio};
use crate::auth::verify_ack_mac;
use crate::bw::{BandwidthEstimate, BandwidthEstimator, TrendState};
use crate::clock::{clock_offset_us, elapsed_ms, now_us, UNKNOWN_OFFSET};
use crate::codec::{vp9_decoder_factory, VideoDecoderApi, VideoDecoderFactory};
use crate::controlled::{send_cancellable, writer_loop, OutboundQueues};
use crate::crypto::{derive_session_keys, Cipher};
use crate::error::{RemoteError, RemoteResult};
use crate::input_buffer::InputBuffer;
use crate::latency::{self, LatencyWindow, Side, Stage};
use crate::migrate::{
    execute_actions, ActionContext, MigratableDuplex, MigrateAction, MigrateEvent, MigrateHandle,
    MigrateMachine, MigrateRuntime,
};
use crate::reliable::{ReliableMetrics, ReliableSnapshot};
use crate::screen::{
    DecodedFrame, DecodedPatch, DecoderInfo, FrameSink, InputEvent, QualityPreset, ScreenPatch,
};
use crate::session::{
    trusted_rtt, CodecId, ControllerHandshake, RegionRect, SessionCodec, SessionEnd, SessionFrame,
    SessionMessage, HEARTBEAT_INTERVAL, LIVENESS_TIMEOUT, MAX_REGION_RECTS, QOS_TREND_NORMAL,
    QOS_TREND_OVERUSE, QOS_TREND_UNDERUSE, REGION_FLAG_ZSTD, VIDEO_FLAG_KEYFRAME,
};
use crate::stats::{KeyframeReason, SessionStats, SessionStatsReporter, TransportStats};
use crate::transfer::{TransferCommand, TransferHub, CHUNK_PAUSE};
use crate::transport::{BoxDuplex, Role, TransportPath};
use crate::video::MAX_FRAME_DIM;
use futures_util::StreamExt as _;
use rust_tunnel_common::protocol::RemoteMode;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{interval_at, timeout, Instant, MissedTickBehavior};
use tokio_util::codec::{FramedRead, FramedWrite};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// 等待 `HelloAck` 的超时。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// 收尾 `Bye` 的发送上限。对端可能已停读（写缓冲满），不加限时会让 teardown 永久卡住、`on_closed`
/// 永不投递；`Bye` 只是尽力通知，超时丢弃即可。
const BYE_TIMEOUT: Duration = Duration::from_secs(2);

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
const DECODE_QUEUE: usize = 40;

/// 呈现节流（方案 W4-2）：解码完成时待解码队列仍有 ≥ 该值（任务数）⇒ 本帧是「陈旧」候选。
///
/// 队列里还排着至少两个待解任务，说明解码已经落后于到达、本帧不是最新画面。正常无积压稳态
/// （队列 0–1 项）不触发节流，行为与「每帧都呈现」完全一致（正常场景不增加任何延迟）。
const STALE_BACKLOG_MIN: usize = 2;

/// 呈现节流（方案 W4-2）：本帧 `capture_ts_us` 比最新入队视频包旧超过该值（微秒）⇒ 陈旧。
///
/// 两个时间戳来自**同一个被控端单调时钟**（同一会话内直接可比；绝不拿它和本端 [`now_us`]
/// 相减——两端时钟起点不同，见 [`crate::clock`]）。取 120 ms（约 2 个 60 fps 帧间隔、4 个
/// 30 fps 帧间隔）：既覆盖正常帧间隔抖动，又能在队列只剩 1 帧的追平尾巴上直接跳到最新。
/// `capture_ts_us == 0`（未知，测试/旧对端哨兵）时不参与判定，只看队列积压。
const STALE_AGE_US: u64 = 120_000;

/// 呈现节流（方案 W4-2）：连续跳过的陈旧整帧达到该数时，必须强制呈现当前解出的帧一次。
///
/// 保证积压追平期间「屏幕仍持续更新」：任意连续积压里相邻两次呈现的间隔 ≤ 该值（4 帧，
/// 60 fps 下约 67 ms），既不冻结也不逐帧慢放。IDR、补丁基底帧、队列排空后的最新帧不受此
/// 节流限制（始终立即呈现，见 [`PresentThrottle::decide`]）。
const STALE_PRESENT_EVERY: u32 = 4;

/// 慢解码判定（方案 W4-3 兜底）：`2 × 帧间隔` 的下限（微秒）。
///
/// 高刷新率（120/144 Hz）下 `2 × 帧间隔` 只有 14–17 ms，正常解码抖动就可能越过；给 20 ms
/// 下限保证「正常 60 fps 解码 10–14 ms / 帧」绝不会被误判成慢解码。
const SLOW_DECODE_MIN_THRESHOLD_US: u64 = 20_000;

/// 不知道帧间隔（`capture_ts_us` 缺失/只有一帧）时的兜底帧间隔：30 fps。
const SLOW_DECODE_FALLBACK_INTERVAL_US: u64 = 33_333;

/// 连续多少帧纯解码耗时超过 `max(2 × 帧间隔, 20 ms)` ⇒ 触发一次解码器重建 + 请求关键帧。
const SLOW_DECODE_STREAK_LIMIT: u32 = 6;

/// 单帧纯解码耗时超过它（500 ms）⇒ 立即视为慢解码（不必等连续计数；关键帧除外）。
const SLOW_DECODE_SPIKE_US: u64 = 500_000;

/// 新解码器就绪后的预热（非关键）帧数：不计入慢解码连续计数（configure/首帧预热）。
const SLOW_DECODE_WARMUP_FRAMES: u32 = 2;

/// 两次「慢解码触发重建」之间的最短间隔（微秒）：限频，避免坏适配器引发重建 ↔ IDR 风暴。
const SLOW_DECODE_REBUILD_COOLDOWN_US: u64 = 10_000_000;

/// 帧间隔估计（相邻 `capture_ts_us` 差）的有效范围（微秒）：2 ms（500 fps）.. 500 ms（2 fps）。
/// 超出范围视为空闲/停帧造成的间隔，不更新估计。
const SLOW_DECODE_INTERVAL_MIN_US: u64 = 2_000;
/// 见 [`SLOW_DECODE_INTERVAL_MIN_US`]。
const SLOW_DECODE_INTERVAL_MAX_US: u64 = 500_000;

/// 关键帧请求的最小间隔（同时也是「等 IDR 期间的**重试周期**」）。
///
/// 序号断层/队列溢出/解码失败都可能每帧触发一次「请补 IDR」。不限频就会形成 IDR 风暴：
/// 每个 IDR 都是带宽尖峰，反而让解码队列更满、继续丢包。400 ms 内最多一次，既压住风暴，
/// 又保证等待中的请求会在该窗口内被重试（不会永久卡在等 IDR）。
///
/// **为什么是 400 ms**：它是「等 IDR 期间的探测周期」，不是「一张 IDR 的生效时间」。被控端
/// 的去重窗口（`KEYFRAME_DEDUP_WINDOW` = 200 ms，见 `crates/remote/src/controlled.rs`）只
/// 吸收与刚写出的 IDR 抢跑的重复请求；**在途 IDR**（已承诺编码/在画面队列/写线途中）由
/// `IdrTracker::in_flight` 精确覆盖。旧标定（1.2 s 去重窗）会把丢帧事件**之前**写出的 IDR
/// 也算成在途，4K60 切窗口时恢复被拖到 1.4–1.6 s；退避本身已由本闸门兜住 IDR 风暴。
///
/// 代价是「IDR 真的丢了/解码失败」时，恢复要等下一轮退避重试：上界 ≈ 800–2400 ms（视等待
/// 期间已重试几次）。Punch 路径有用户态可靠层（ARQ）保交付、直连/中继是 TCP，IDR 本身丢包
/// 不是常见故障；把周期间隔压得更短只会把「偶尔的重发」变成常态化的 IDR 风暴。
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(400);

/// 关键帧重试的退避上限（400 → 800 → 1600 → 2400）。
///
/// 等待期间每次重试都会让被控端再编一张 IDR；固定 400 ms 时新 IDR 会与在途 IDR 抢同一条
/// 链路（编码吞吐 + 上行带宽），而一张 IDR 本身就要几百毫秒到 1 秒才到——重试比它到达还快，
/// 于是每个重试都是一张真 IDR。本机 release 压测：`bandwidth` 组 5 次请求换 4 张 IDR，
/// `4k60-mixed` 的 IDR 占出码 29%。
///
/// 2.4 s 的依据：覆盖「4K IDR 编码 ~31–90 ms + 写 3.4 MB / 30 Mbps ≈ 0.9 s + RTT 40 ms +
/// 解码 30 ms」的最坏情况并留余量，同时足够小，使参考链真正无法恢复时仍能在 ~2.4 s 内再试。
/// 退避**只影响重试**：首个断链事件（以及参考链恢复后的下一次断链）仍立刻发。
const KEYFRAME_REQUEST_MAX_INTERVAL: Duration = Duration::from_millis(2400);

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

/// 传输层带宽估计样本允许的**相对**时钟漂移上限（微秒，600 s）。
///
/// `capture_ts_us`（被控端进程内单调时钟）与本端 [`now_us`]（本端进程内单调时钟）是**两个
/// 独立时钟**、起点不同，绝对值之差没有意义（两端进程寿命可差几小时到几天），所以这里只看
/// 相邻样本的**间隔差** `(本端间隔 − 对端间隔)`。超过它说明对端时钟被重置、时间戳单位错位
/// 或包本身异常：跳过该样本（不喂估计器），但仍把基准挪到该样本——否则后续每个正常样本都会
/// 带着同一个跳变被一直拒绝（估计器停摆 600 s）。
const BW_SAMPLE_MAX_DRIFT_US: i64 = 600_000_000;

/// 把传输层 [`BandwidthEstimate`] 映射成 `QosFeedback` 的四个扩展字段
/// `(bw_kbps, trend_permille, trend_state, loss_permille)`。
///
/// `trend` 在 [`crate::bw`] 里已钳在 `[-1, 1]`，这里再乘 1000 四舍五入并钳一次，保证落在
/// `i16` 内；状态编码见 [`QOS_TREND_NORMAL`] / [`QOS_TREND_OVERUSE`] / [`QOS_TREND_UNDERUSE`]。
/// 估计器尚无样本时 `estimate()` 恒为全零 → 四个字段全零（线上「无估计」哨兵）。
#[must_use]
fn feedback_bandwidth_fields(est: &BandwidthEstimate) -> (u32, i16, u8, u16) {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "trend 已钳在 [-1, 1]，×1000 四舍五入并再钳一次后落在 i16 内"
    )]
    let trend_permille = (est.trend * 1000.0).round().clamp(-1000.0, 1000.0) as i16;
    let trend_state = match est.state {
        TrendState::Normal => QOS_TREND_NORMAL,
        TrendState::Overuse => QOS_TREND_OVERUSE,
        TrendState::Underuse => QOS_TREND_UNDERUSE,
    };
    (est.kbps, trend_permille, trend_state, est.loss_permille)
}

/// 校验并记录一个带宽估计样本的时间戳对 `(send_ts_us, recv_ts_us)`。
///
/// 返回 `None` = **跳过该样本**（不喂估计器）：
/// - `capture_ts_us == 0`（对端未填时间戳，与端到端延迟同款哨兵）——不更新基准；
/// - 任一时间戳塞不进 `i64`——不更新基准；
/// - 相邻样本间隔差超过 [`BW_SAMPLE_MAX_DRIFT_US`]（相对时钟异常）——**仍把基准挪到本样本**，
///   让异常只影响这一个包。
#[must_use]
fn bandwidth_sample(
    capture_ts_us: u64,
    recv_ts_us: u64,
    last: &mut Option<(i64, i64)>,
) -> Option<(i64, i64)> {
    if capture_ts_us == 0 {
        return None;
    }
    let (Ok(send), Ok(recv)) = (i64::try_from(capture_ts_us), i64::try_from(recv_ts_us)) else {
        return None;
    };
    if let Some((last_send, last_recv)) = *last {
        let send_delta = send.saturating_sub(last_send);
        let recv_delta = recv.saturating_sub(last_recv);
        if recv_delta.saturating_sub(send_delta).abs() > BW_SAMPLE_MAX_DRIFT_US {
            *last = Some((send, recv));
            return None;
        }
    }
    *last = Some((send, recv));
    Some((send, recv))
}

/// 喂一个到达的画面包样本给 [`BandwidthEstimator`]，并在趋势状态**变化**时打一条 `debug`
/// （只在变化时打，避免每包刷屏）。
///
/// `capture_ts_us` 用被控端采集时刻作发送时间戳、`recv_ts_us` 用本端到达时刻；`size_bytes == 0`
/// （空批保活）直接跳过。时间戳异常由 [`bandwidth_sample`] 挡掉。
fn feed_bandwidth_sample(
    estimator: &mut BandwidthEstimator,
    last_sample: &mut Option<(i64, i64)>,
    last_state: &mut TrendState,
    capture_ts_us: u64,
    recv_ts_us: u64,
    size_bytes: u64,
) {
    if size_bytes == 0 {
        return;
    }
    let Some((send_ts_us, recv_ts_us)) = bandwidth_sample(capture_ts_us, recv_ts_us, last_sample)
    else {
        return;
    };
    let size_bytes = u32::try_from(size_bytes).unwrap_or(u32::MAX);
    let est = estimator.on_packet(send_ts_us, recv_ts_us, size_bytes);
    if est.state != *last_state {
        let (bw_kbps, trend_permille, _, loss_permille) = feedback_bandwidth_fields(&est);
        debug!(
            from = ?*last_state,
            to = ?est.state,
            bw_kbps,
            trend_permille,
            loss_permille,
            "传输层带宽估计趋势状态变化"
        );
        *last_state = est.state;
    }
}

/// 「长时间无帧」的判据（超过它即请求关键帧并告警）。
///
/// 静止桌面**合法地**不产帧（被控端按「无变化」去重后完全不喂编码器），所以这不是错误检测，而是
/// **卡死检测**：对端采集/编码挂住、或中继半死时，画面会永久冻结且毫无报错。取 3s——足够区分
/// 「静止」与「卡死」，代价是被控端在静止桌面上每 3s 补一个 IDR（1080p 静止帧只有几十字节到
/// 几 KB，取决于编码器与码率控制模式，可忽略）。请求本身也按同一窗口限频，避免刷屏。
const NO_FRAME_TIMEOUT: Duration = Duration::from_secs(3);

/// 画面冻结分级自愈（方案 W7-2）第 2 级的阈值：本轮冻结里第几次关键帧请求触发「重置解码链路」。
///
/// 语义是「上一次请求也没换回任何帧」。静止桌面**合法地**可能 3 s 不产新帧，但被控端每
/// 66 ms 有保活 P 帧（`controlled.rs` 的 `UNCHANGED_RESEND_INTERVAL`），即便这些保活帧全丢，
/// 一次 `RequestKeyframe` 也会在 [`NO_FRAME_TIMEOUT`] 窗口内换回一张 IDR；因此只有连续 **2**
/// 次请求（第 1 次在 3 s，第 2 次在 6 s）都拿不到任何帧才算异常——此时才升级为「重置本地解码
/// 链路并再请一张关键帧」。`1` 表示永不升级；`2` 表示第 2 次请求同拍进入第 2 级。
const FREEZE_RESET_AFTER_REQUESTS: u32 = 2;

/// 画面冻结分级自愈第 3 级的阈值：自最近一次收到画面帧起超过它仍无帧 → 结束会话交给上层重连。
///
/// 时间线（正常/静止桌面都不会走到这里）：3 s 第 1 次请求关键帧 → 6 s 第 2 次请求同拍
/// 重置解码链路（丢弃解码器 / 参考链 / 积压）并立即再请一次 IDR → 留 ~4 s 给新解码实例与
/// 对端重新编码恢复；10 s 仍无任何画面帧（连保活 P 帧都没有）即判定本端自愈手段已用尽，以
/// `deliberate: false` 收尾，由 `client-gui` 的自动重连
/// （`crates/client-gui/src/remote/reconnect.rs`：`deliberate == false` 才会重连）重建整条会话。
/// 必须大于 `FREEZE_RESET_AFTER_REQUESTS × NO_FRAME_TIMEOUT`（= 6 s），留出一整个恢复观测窗口。
const FREEZE_ABORT_TIMEOUT: Duration = Duration::from_secs(10);

/// 第 3 级收尾时写进 `SessionEnd::reason` 与 `Bye` 的中文原因（单测也按它断言）。
const FREEZE_ABORT_REASON: &str = "长时间无画面帧且自愈失败（对端采集/编码或解码链路无响应）";

/// 慢解码判据（微秒）：超过它才把解码的四段细分打进延迟日志。
///
/// 真机上 p50 只有 6.5 ms，正常帧没必要刷四行数字；而 300–500 ms 的停顿一次都不能漏。
/// 取 100 ms 与延迟诊断的默认慢帧阈值（`RUST_TUNNEL_LATENCY_SLOW_MS`）同量级，
/// 又与「体感卡顿」的门槛相当。
const SLOW_DECODE_US: u64 = 100_000;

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
fn slow_decode_threshold_us() -> u64 {
    let override_us = SLOW_DECODE_OVERRIDE_US.load(Ordering::Relaxed);
    if override_us == 0 {
        SLOW_DECODE_US
    } else {
        override_us
    }
}

/// 一条待解码的画面载荷（尚未解码）。
#[derive(Debug)]
enum DecodeJob {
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
enum JobKind {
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
    fn kind(&self) -> JobKind {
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
    fn seq(&self) -> Option<u64> {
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
fn flush_keep(kinds: &[JobKind]) -> Vec<bool> {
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
struct FlushReport {
    /// 被丢弃的**视频帧**数（普通帧 + 关键帧，不含本包）。
    dropped_frames: usize,
    /// 被丢弃的补丁批数（补丁不参与 `SessionStats::Decode::dropped` 的口径）。
    dropped_patches: usize,
    /// 本包是否入队。
    ///
    /// `false` = 参考链上留了缺口（本包引用的帧全被丢了），**本包也一起丢**——留下它只会
    /// 解出一张花屏。调用方必须关闸门并请求一张 IDR。
    admitted: bool,
    /// 截断后队列里是否有关键帧作为新基准（本包本身是关键帧时也算）。`admitted` 为真时必为真。
    anchored: bool,
}

/// [`DecodeQueue::push`] 的结果。
#[derive(Debug)]
enum PushOutcome {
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
struct DecodeQueue {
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
    fn new() -> Self {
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
    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<DecodeJob>> {
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 投递一条载荷（**不阻塞**，满时按参考链截断）。
    fn push(&self, job: DecodeJob) -> PushOutcome {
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
    fn backlog(&self) -> u32 {
        u32::try_from(self.len()).unwrap_or(u32::MAX)
    }

    /// 队列里是否已经有一张关键帧（含正在被淘汰/刚入队的那张）。
    ///
    /// 解码任务用它抑制「多余的 IDR 请求」：参考链断了但关键帧已经在队列里排着，再请求一张
    /// 只会多花 200–400 KB 带宽。
    fn has_keyframe(&self) -> bool {
        self.lock()
            .iter()
            .any(|job| job.kind() == JobKind::Keyframe)
    }

    /// 丢弃积压的待解码载荷（保留 `SelectCodec` / `Reset` 这类控制项），返回丢弃条数。
    ///
    /// 第 2 级冻结自愈用：解码器即将被重建，积压的旧帧/补丁引用的是已作废的参考链，留着只会
    /// 被丢弃或解出花屏。不单独发唤醒——调用方随后 `push(DecodeJob::Reset)` 会唤醒解码任务。
    fn clear_pending(&self) -> usize {
        let mut jobs = self.lock();
        let before = jobs.len();
        jobs.retain(|job| job.kind() == JobKind::Codec);
        before - jobs.len()
    }

    /// 关闭队列：等待中的 `pop` 立即醒来并返回 `None`。
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        // `notify_one` 会存 permit（`notify_waiters` 不会），故「检查 closed 之后才注册等待」
        // 的那一瞬也不会漏唤醒。
        self.notify.notify_one();
    }
}

/// 解码完成时的队列视图（见 [`DecodeQueue::pending_view`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingView {
    /// 队列里仍有 ≥ [`STALE_BACKLOG_MIN`] 个待解任务。
    backlogged: bool,
    /// 队列里还有补丁批（当前整帧是它们的合成基底，必须呈现）。
    patch_pending: bool,
    /// 最新入队视频包的采集时间戳（`0` = 尚未记录/未知）。
    latest_capture_ts_us: u64,
}

/// 呈现节流（方案 W4-2）对一帧整帧的判定输入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PresentContext {
    /// 本帧是否为关键帧（IDR）；IDR 始终呈现。
    keyframe: bool,
    /// 本帧是否「陈旧」：解码完成时队列已积压（≥ [`STALE_BACKLOG_MIN`] 个待解任务），或
    /// 采集时间戳比最新入队视频包旧超过 [`STALE_AGE_US`]。
    stale: bool,
    /// 队列里还有补丁批；补丁建立在当前整帧之上，基底帧必须呈现。
    patch_pending: bool,
}

impl PresentContext {
    /// 由帧属性与队列视图构造。年龄陈旧只在两个时间戳都非零（同一被控端时钟）时判定。
    fn for_frame(keyframe: bool, capture_ts_us: u64, view: PendingView) -> Self {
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
enum PresentOutcome {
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
struct PresentThrottle {
    /// 自上次呈现以来连续跳过的陈旧帧数。
    skipped_since_present: u32,
}

impl PresentThrottle {
    fn new() -> Self {
        Self::default()
    }

    /// 解码器重置 / codec 切换后调用：清零连续跳过计数（新链路首帧是 IDR，本就会呈现）。
    fn reset(&mut self) {
        self.skipped_since_present = 0;
    }

    fn decide(&mut self, ctx: PresentContext) -> PresentOutcome {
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
struct SlowDecodeWatch {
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
    fn on_new_decoder(&mut self) {
        self.streak = 0;
        self.warmup = SLOW_DECODE_WARMUP_FRAMES;
    }

    /// 记录一帧解码结果；返回 `true` = 触发一次「重建解码器 + 请求关键帧」。
    ///
    /// `pure_us` 为剔除渲染背压后的纯解码耗时；`capture_ts_us` 来自被控端单调时钟
    /// （`0` = 未知）；`now_us` 是本端 [`now_us`]（只用于重建限频）。
    fn observe(&mut self, pure_us: u64, capture_ts_us: u64, keyframe: bool, now_us: u64) -> bool {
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
    fn interval_us(&self) -> Option<u64> {
        self.interval_us
    }
}

/// 主循环与解码任务共享的原子读数/状态。
///
/// 都是 `Relaxed` 足够的观测值：写的是每帧热路径，读的是每秒一次或入队前的一次判断，
/// 不承担跨线程的同步顺序语义。打包成一个结构是为了避免 [`decode_loop`] 的参数爆炸。
struct DecodeShared {
    /// 最近一帧的解码耗时（毫秒）。
    decode_ms: Arc<AtomicU32>,
    /// 解码任务**已解码并呈现（交给 `FrameSink::on_frame`）** 的整帧数（主循环每秒 `swap(0)`
    /// 取走，填进 [`SessionStats::Decode`] 的 `frames` 字段；与 `applied_patches` 相加即实测
    /// 上屏更新率）。积压时被「解码全部、呈现最新」节流跳过的陈旧帧不计入（见
    /// [`DecodeShared::stale_skipped`]）。
    decoded_frames: Arc<AtomicU32>,
    /// 「解码全部、呈现最新」（W4-2）：因陈旧被跳过呈现的整帧数（只解码维持参考链）。
    stale_skipped: Arc<AtomicU32>,
    /// 「解码全部、呈现最新」（W4-2）：陈旧帧中仍被呈现的整帧数（每
    /// [`STALE_PRESENT_EVERY`] 帧的强制呈现、IDR、补丁基底帧等）。
    stale_presented: Arc<AtomicU32>,
    /// 解码任务**已应用**到合成帧的补丁批数（主循环每秒 `swap(0)` 取走，填进
    /// [`SessionStats::Decode`] 的 `patches` 字段）。
    ///
    /// 计数放在解码侧而不是主循环：**收到**的补丁可能因等待关键帧/几何不符被丢弃，
    /// 只有真正交给 `on_patch` 的才算生效。
    applied_patches: Arc<AtomicU32>,
    /// 当前估计的**对端时钟相对本端偏差**（微秒；[`UNKNOWN_OFFSET`] = 尚未估计）。
    ///
    /// 主循环在心跳 ack 上更新它（最小 RTT 样本优先 + EMA），解码任务读它算端到端延迟。
    clock_offset_us: Arc<AtomicI64>,
    /// 解码任务最近一次算出的端到端延迟（毫秒；采集完成 → 解码完成）。
    e2e_ms: Arc<AtomicU32>,
    /// 诊断：主循环与解码任务共享的分阶段延迟窗口（见 [`crate::latency`]）。
    latency: Arc<std::sync::Mutex<LatencyWindow>>,
}

impl DecodeShared {
    fn new() -> Self {
        Self {
            decode_ms: Arc::new(AtomicU32::new(0)),
            decoded_frames: Arc::new(AtomicU32::new(0)),
            stale_skipped: Arc::new(AtomicU32::new(0)),
            stale_presented: Arc::new(AtomicU32::new(0)),
            applied_patches: Arc::new(AtomicU32::new(0)),
            clock_offset_us: Arc::new(AtomicI64::new(UNKNOWN_OFFSET)),
            e2e_ms: Arc::new(AtomicU32::new(0)),
            latency: Arc::new(std::sync::Mutex::new(LatencyWindow::new())),
        }
    }
}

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
    /// 是否**优先接受 H.265/HEVC**（默认 `true`）。`false` 时 offer 里不声明 H.265。
    pub prefer_h265: bool,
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

/// 等一次迁移驱动 tick；没有迁移运行时时**永不就绪**（分支同时被 `if` 守卫关掉，不会被轮询）。
async fn tick_migrate(tick: &mut Option<tokio::time::Interval>) {
    match tick {
        Some(tick) => {
            tick.tick().await;
        }
        None => std::future::pending().await,
    }
}

/// 等一条迁移事件；没有迁移运行时时永不就绪。
async fn recv_migrate_event(
    rx: &mut Option<mpsc::UnboundedReceiver<MigrateEvent>>,
) -> Option<MigrateEvent> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// 执行迁移状态机动作，并把其中的控制帧按动作顺序投进控制队列。
///
/// 返回 `(致命错误, 迁移后上报的路径)`。`execute_actions` 的入队回调是**同步**的，而控制队列
/// 需要可取消地等空位；故先把 `Send` 动作收集起来，执行完同步动作后再统一入队——这与其它控制
/// 帧走的是同一条通道、同一优先级。**读方向激活已经在 `execute_actions` 里同步完成**，收集
/// 阶段不会推迟它（顺序不变量见 [`crate::migrate`] 的模块文档）。
async fn apply_migration_actions(
    actions: Vec<MigrateAction>,
    runtime: &Arc<MigrateRuntime>,
    handle: Option<&MigrateHandle>,
    evt_tx: &mpsc::UnboundedSender<MigrateEvent>,
    queues: &mut OutboundQueues,
    cancel: &CancellationToken,
) -> (Option<RemoteError>, Option<TransportPath>) {
    let reported = actions.iter().find_map(|action| match action {
        MigrateAction::ReportPath(path) => Some(*path),
        _ => None,
    });
    // `install_pending` 只接受**已登记**的 attempt（防陈旧的建立任务污染新尝试）；登记由
    // `execute_actions` 在 spawn 之前统一完成，这里无需重复。
    let mut outbound = Vec::new();
    let ctx = ActionContext {
        session_id: &runtime.session_id,
        handle,
        evt_tx,
        runtime,
    };
    let fatal = execute_actions(actions, &ctx, |msg| outbound.push(msg));
    for msg in outbound {
        if let Err(err) = queues
            .enqueue_ctrl(cancel, SessionFrame::control(msg))
            .await
        {
            return (Some(err), reported);
        }
    }
    (fatal, reported)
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
    // 迁移包装：新旧流的切换由包装内部在各自的 poll 里应用，外层 `tokio::io::split` 保持不变
    // （嵌套 split 安全；读/写半仍各归 `FramedRead` / `writer_loop` 独占）。
    let (duplex, mig_handle) = match migration.as_ref() {
        Some(rt) => {
            let (wrapped, handle) = MigratableDuplex::new(duplex, rt.role);
            (Box::new(wrapped) as BoxDuplex, Some(handle))
        }
        None => (duplex, None),
    };
    // 分片帧流适配层：包在迁移包装的**外层**——迁移只切换其下方的字节流（读/写半），
    // 分片编号、重组器与重排状态在会话内保持连续，对迁移透明。写侧的 flush 只到入队，
    // 迁移屏障帧（PathCommit）切写前由 `writer_loop` 经 `chunk_drain` 等旧流真正排空。
    let chunk_stream = crate::chunk_stream::ChunkStream::new(
        duplex,
        crate::chunk_stream::ChunkStreamConfig::for_controller(),
    )?;
    let chunk_drain = chunk_stream.drain_handle();
    let duplex = Box::new(chunk_stream) as BoxDuplex;
    let (read_half, write_half) = tokio::io::split(duplex);
    let mut reader = FramedRead::new(read_half, SessionCodec::new());
    let mut writer = FramedWrite::new(write_half, SessionCodec::new());

    // 迁移状态机（纯状态机，无 I/O）与「建立任务 / 写任务 → 会话循环」的事件通道。
    // `migration` 为 `None` 时两者都不存在：不建通道意味着事件分支永不就绪，也不会有额外唤醒。
    let mut machine = migration
        .as_ref()
        .map(|rt| MigrateMachine::new(rt.role, rt.timing.clone()));
    let (mig_evt_tx, mut mig_evt_rx) = if migration.is_some() {
        let (tx, rx) = mpsc::unbounded_channel::<MigrateEvent>();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    // 1) 等 HelloAck（Hello 已由建立阶段流水线写出）。
    let ack = match timeout(HANDSHAKE_TIMEOUT, reader.next()).await {
        Ok(Some(Ok(frame))) => frame,
        Ok(Some(Err(err))) => return Err(RemoteError::Codec(err.to_string())),
        Ok(None) => return Err(RemoteError::Handshake("对端在握手前关闭连接".to_owned())),
        Err(_) => return Err(RemoteError::Handshake("等待 HelloAck 超时".to_owned())),
    };
    let SessionMessage::HelloAck {
        accepted,
        reason,
        displays,
        x25519_pub,
        hmac_ack,
    } = ack.message
    else {
        return Err(RemoteError::Handshake(format!(
            "期望 HelloAck，实得 {:?}",
            ack.message
        )));
    };
    if !accepted {
        return Err(RemoteError::Handshake(
            reason.unwrap_or_else(|| "被控端拒绝".to_owned()),
        ));
    }

    // 校验 HelloAck 的 MAC：证明被控端持有 token，且其临时公钥未被中继方替换。
    // 只构造不校验等于没做——这里必须真的比对。
    if !verify_ack_mac(
        &config.token,
        &config.session_id,
        &x25519_pub,
        &handshake.keypair.public_bytes(),
        &hmac_ack,
    ) {
        return Err(RemoteError::Handshake(
            "HelloAck 认证失败（token 不符或被中继方篡改）".to_owned(),
        ));
    }

    // 2) 派生密钥并装上加密（握手帧明文，此后全密文）。
    let shared = handshake.keypair.diffie_hellman(&x25519_pub)?;
    let responder_pub: [u8; 32] = x25519_pub
        .as_slice()
        .try_into()
        .map_err(|_| RemoteError::Auth("HelloAck 的 X25519 公钥长度非法".to_owned()))?;
    let keys = derive_session_keys(
        &config.token,
        &shared,
        &config.session_id,
        &handshake.keypair.public_bytes(),
        &responder_pub,
        true,
    );
    reader.decoder_mut().set_cipher(Cipher::new(keys.recv)?);
    writer.encoder_mut().set_cipher(Cipher::new(keys.send)?);
    debug!(session = %config.session_id, "控制器会话已加密");

    sink.on_displays(displays.clone());

    // 2.5) 编解码协商：先声明本端**能解码**的 codec，被控端据此（并与自己的编码能力求交集）
    // 回一条 `CodecSelect`。必须在任何画面帧之前到达，故紧接握手发出。
    let offer = SessionMessage::CodecOffer {
        h264: config.h264_decoder_factory.is_some(),
        vp9: true,
        h265: config.prefer_h265 && config.h265_decoder_factory.is_some(),
        // HEVC 4:4:4 解码能力：受同一个 H.265 偏好开关约束；解码器工厂自己做真实探测。
        h265_444: offer_h265_444(config.prefer_h265, config.h265_decoder_factory.as_ref()),
    };
    match send_cancellable(&mut writer, &cancel, SessionFrame::control(offer)).await {
        Ok(()) => {}
        Err(RemoteError::Cancelled) => {
            return Ok(SessionEnd {
                reason: "用户中断".to_owned(),
                deliberate: true,
            });
        }
        Err(err) => return Err(err),
    }

    // 2.6) 出站写任务：独占写半边，按 close → ctrl → screen → file 的优先级取帧。
    //
    // 握手阶段的 `CodecOffer` 仍直接写 writer（上面那一步），此后所有帧都只投队列。这样主循环
    // 不会在任何一次网络写上阻塞——对端停读/中继停走时，读画面、心跳、输入仍能继续轮询。
    // `queues` 与写任务共享同一组通道；`file_staging` 保证文件块在队列满时不丢字节。
    let (mut queues, receivers) = OutboundQueues::new();
    let writer_task = tokio::spawn(writer_loop(
        writer,
        receivers,
        cancel.clone(),
        None,
        // 控制器不产生 IDR（它只发输入/心跳/文件消息），IDR 去重是**被控端**的发送侧策略。
        None,
        // 迁移句柄：写任务据此在屏障帧（本端是 `PathCommit`）落旧流之后切换写方向。
        mig_handle.clone(),
        mig_evt_tx.clone(),
        // 分片帧流的排空句柄：屏障帧写完先等旧流真正排空，再切写方向。
        Some(chunk_drain),
    ));

    // 解码任务：解码是 CPU 密集的**同步**调用，放在会话 `select!` 的分支里执行会让输入转发
    // 被它占住。故把解码挪到独立任务，循环只把原始载荷投进有界队列，输入/心跳照常得到轮询。
    //
    // 真正的 `decode` 在会话级常驻 OS 线程 `rt-decode` 上执行（见 [`DecodeWorker`]）：
    // 解码任务本身只做状态机与调度，不再每帧 `spawn_blocking` 占用运行时阻塞池线程。
    let decode_queue = Arc::new(DecodeQueue::new());
    // 解码任务 → 循环的通知通道（无界：只承载低频控制/状态变化，**不上线**）。
    // 循环自己保留 `notice_tx`，故 `recv()` 永不返回 `None`（否则会 100% 空转）。
    let (notice_tx, mut notice_rx) = mpsc::unbounded_channel::<DecodeNotice>();
    // 主循环与解码任务共享的原子读数（见 [`DecodeShared`]）：解码耗时、补丁计数、时钟偏差、
    // 端到端延迟、延迟窗口。**参考链/等待关键帧的状态不在这里**——它由主循环的 [`ChainGate`]
    // 独立持有，解码侧只经 [`DecodeNotice`] 告知（见 `ChainGate` 的文档：共享一个原子会让
    // 「IDR 已入队」与「IDR 已解出」两个清除点互相覆盖）。
    let decode_shared = Arc::new(DecodeShared::new());
    let decode_task = tokio::spawn(decode_loop(
        Arc::clone(&decode_queue),
        notice_tx.clone(),
        std::sync::Arc::clone(&sink),
        cancel.clone(),
        Arc::clone(&decode_shared),
        config.h264_decoder_factory.clone(),
        config.h265_decoder_factory.clone(),
        config.stats.clone(),
    ));
    // 循环自己持有发送端（`recv()` 因此不会返回 `None`）；命名带下划线表明此处不再使用。
    let _notice_tx = notice_tx;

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
    // 最近一次可信 RTT（毫秒）：填进 `QosFeedback`。无样本时为 0（闭环此时按「未知」处理，
    // 不会误判为健康——`0 < fast_threshold` 但队列非空时仍可能判拥塞）。
    let mut last_rtt_ms: Option<u32> = None;
    // 传输层带宽估计（W1-4；v14 起随每条 `QosFeedback` 上报被控端）：对每个收到的画面包
    // （视频包 / 补丁批）喂 `(被控端 capture_ts_us, 本端到达 now_us)`。`bw_last_sample` 是上
    // 一个被检视样本的时间戳对（做相对时钟漂移防护），`bw_last_state` 只在趋势状态变化时
    // 打日志。
    let mut bw_estimator = BandwidthEstimator::new();
    let mut bw_last_sample: Option<(i64, i64)> = None;
    let mut bw_last_state = TrendState::Normal;
    // QoS 窗口内收到的画面字节数（算收码率）。
    let mut recv_bytes: u64 = 0;
    // 累计收到的画面字节数（**不随 1 s 统计窗口清零**）：给每一条 `QosFeedback` 算收码率。
    let mut recv_bytes_total: u64 = 0;
    // 上一条 `QosFeedback` 发出时刻与当时的 `recv_bytes_total`。
    //
    // 被控端的 `sent_kbps` 窗口是「上一条反馈 → 本条反馈」（见 controlled.rs 的
    // `advance_meter`）。控制器这边的 `recv_kbps` 必须用**同一个窗口**才能比较，否则
    // 即时反馈（150 ms 间隔）与 1 s 节拍的窗口口径不同，投递率/排空判据都会算错。
    let mut feedback_sent_at = Instant::now();
    let mut feedback_recv_bytes: u64 = 0;
    let mut last_urgent_feedback: Option<Instant> = None;
    // 本窗口收到的视频包数 / 丢弃数（含等待 IDR 时主动丢掉的 P 帧与队列满）。
    let mut window_packets: u32 = 0;
    let mut window_dropped: u32 = 0;
    // 按原因的丢帧拆分：**只进延迟诊断日志**，不进 `SessionStats`（`dropped` 语义保持不变）。
    // `flushed` 是 `queue_full` 的子集：队列满时被**截断丢掉**的旧帧数（按参考链截断，见
    // [`flush_keep`]）；两者之差是被拒绝的补丁批。
    let mut window_drop_awaiting: u32 = 0;
    let mut window_drop_queue_full: u32 = 0;
    let mut window_flushed: u32 = 0;
    let mut qos_window_start = Instant::now();
    // 帧到达抖动（A5）：上一个视频包的到达时刻、再上一个到达间隔、本窗口的抖动累加与样本数。
    let mut last_packet_at: Option<Instant> = None;
    let mut prev_packet_interval: Option<Duration> = None;
    let mut jitter_sum_us: u64 = 0;
    let mut jitter_samples: u32 = 0;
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
    // 当前观看的显示器：请求关键帧要指名道姓（被控端只认自己正在采集的那台）。
    // 初值与 UI 的选择器一致：优先主显示器，否则第一台。
    let mut selected_display = displays
        .iter()
        .find(|d| d.primary)
        .or_else(|| displays.first())
        .map_or(0, |d| d.id);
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
                // 每秒一条 `QosFeedback`，驱动被控端 AIMD（见 [`crate::qos`]）。**不新增数据面
                // 变体**——`QosFeedback` 自阶段 2 起就在协议里，阶段 2 只是定义未消费。
                // 同一节拍顺带上报本端音频播放读数（进程内，不落线）。
                if let Some(audio) = config.audio.as_ref() {
                    config.stats.report(SessionStats::AudioPlayback(audio.snapshot()));
                }
                let elapsed = qos_window_start.elapsed().as_secs_f64().max(f64::EPSILON);
                let window_bytes = f64::from(u32::try_from(recv_bytes).unwrap_or(u32::MAX));
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "收码率为有界非负值，取整后落在 u32 内"
                )]
                let window_recv_kbps = (window_bytes * 8.0 / 1000.0 / elapsed).round() as u32;
                // 反馈用的收码率按「上一条反馈 → 本条反馈」窗口算（与 sent_kbps 同口径）。
                let feedback_elapsed = feedback_sent_at
                    .elapsed()
                    .as_secs_f64()
                    .max(f64::EPSILON);
                let feedback_bytes = recv_bytes_total.saturating_sub(feedback_recv_bytes);
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    clippy::cast_precision_loss,
                    reason = "窗口字节数/收码率为有界非负值，取整后落在 u32 内"
                )]
                let recv_kbps =
                    (feedback_bytes as f64 * 8.0 / 1000.0 / feedback_elapsed).round() as u32;
                feedback_sent_at = Instant::now();
                feedback_recv_bytes = recv_bytes_total;
                let decode_ms = decode_shared.decode_ms.load(Ordering::Relaxed);
                let backlog = decode_queue.backlog();
                // 链路丢包率反馈（P0-1）：把可靠层上一个统计窗口的**新增重传段 / 新增发送段**
                // 喂给 `BandwidthEstimator::on_loss`。只有直连/打洞路径有可靠层句柄；中继/直连 TCP
                // 没有应用层重传计数（`reliable_metrics == None`），保持 `loss_permille = 0`。
                //
                // 口径：`retransmitted_segments` 是 TLP / 快速重传 / RTO 批量重传实际重发的段数，
                // `sent_segments` 是新数据段数。重传一次说明对端大概率丢了一段，故
                // `loss ≈ 重传段 / (新发段 + 重传段)`；这个比值经 `on_loss` 写入
                // `BandwidthEstimate::loss_permille`，超过 10% 时估计器会把带宽估计钳到实测值
                // （见 `crate::bw::LOSS_CLAMP_PERMILLE`），并随 `QosFeedback.loss_permille` 上报。
                if let Some(metrics) = &reliable_metrics {
                    let now_snapshot = metrics.snapshot();
                    let (lost, total) = match last_transport {
                        Some(prev) => loss_sample(prev, now_snapshot),
                        // 会话首个窗口（或迁移切换后首窗）没有可比的上一份快照。
                        None => (0, 0),
                    };
                    bw_estimator.on_loss(lost, total);
                }
                let (bw_kbps, trend_permille, trend_state, loss_permille) =
                    feedback_bandwidth_fields(&bw_estimator.estimate());
                let feedback = SessionMessage::QosFeedback {
                    rtt_ms: last_rtt_ms.unwrap_or(0),
                    recv_kbps,
                    decode_ms,
                    backlog,
                    bw_kbps,
                    trend_permille,
                    trend_state,
                    loss_permille,
                };
                // `QosFeedback` 在线上仍是 `Screen` lane，但内容只有几十字节且时延敏感，
                // 按 `outbound_class` 走控制队列（见 `OutboundClass`）。
                if let Err(err) = queues
                    .enqueue_ctrl(&cancel, SessionFrame::screen(feedback))
                    .await
                {
                    break Err(err);
                }
                // 同节拍把解码侧读数经进程内通道送到 UI（不落线）。`QosFeedback` 的字段
                // **不变**：收包/丢包/补丁/端到端/抖动只是本地观测，不进协议。
                let jitter_ms = if jitter_samples == 0 {
                    0
                } else {
                    u32::try_from(jitter_sum_us / u64::from(jitter_samples) / 1000).unwrap_or(u32::MAX)
                };
                config.stats.report(SessionStats::Decode {
                    decode_ms,
                    recv_kbps: window_recv_kbps,
                    frames: decode_shared.decoded_frames.swap(0, Ordering::Relaxed),
                    packets: window_packets,
                    dropped: window_dropped,
                    patches: decode_shared.applied_patches.swap(0, Ordering::Relaxed),
                    e2e_ms: decode_shared.e2e_ms.load(Ordering::Relaxed),
                    backlog,
                    jitter_ms,
                    clock_offset_us: decode_shared.clock_offset_us.load(Ordering::Relaxed),
                });
                // 诊断：每秒一行分阶段延迟汇总（**只在延迟诊断打开时**）。
                // 与上面的 `SessionStats::Decode` 分开：那条是 UI 角标读数，这条是逐段拆解。
                if latency::enabled() {
                    if let Some(report) =
                        latency::take_report(&decode_shared.latency, Side::Controller)
                    {
                        // 全部信息塞进 message：GUI 日志面板 / 服务端日志只保留 `message` 字段。
                        //
                        // `flushed` 是 `queue_full` 的子集：队列满时被**按参考链截断**丢掉的
                        // 旧帧数；两者之差是被拒绝的补丁批。`stale` 已随按年龄老化一起删除——
                        // 截断点只看参考链（见 [`flush_keep`]），不看时间戳。
                        info!(
                            target: "latency",
                            "controller packets={} dropped={} drop_split=awaiting:{} queue_full:{} flushed:{} rtt_ms={} {}",
                            window_packets,
                            window_dropped,
                            window_drop_awaiting,
                            window_drop_queue_full,
                            window_flushed,
                            last_rtt_ms.unwrap_or(0),
                            report.summary()
                        );
                    }
                }
                // 可靠层每秒增量（A7）。只有打洞路径有句柄；直连/中继不发（见 `ControllerConfig`）。
                // 用局部句柄而不是 `config.reliable`：迁移成功后路径会变（见 `reliable_metrics`）。
                if let Some(metrics) = &reliable_metrics {
                    let now_snapshot = metrics.snapshot();
                    if let Some(prev) = last_transport {
                        config.stats.report(SessionStats::Transport(transport_delta(prev, now_snapshot)));
                    }
                    last_transport = Some(now_snapshot);
                }
                recv_bytes = 0;
                window_packets = 0;
                window_dropped = 0;
                window_drop_awaiting = 0;
                window_drop_queue_full = 0;
                window_flushed = 0;
                jitter_sum_us = 0;
                jitter_samples = 0;
                qos_window_start = Instant::now();

                // 「长时间无帧」看门狗（阶段 3 + 方案 W7-2 分级自愈）：对端采集/编码挂住、解码器
                // 卡死、或中继半死时，画面会永久冻结且毫无报错。静止桌面**合法地**不产新帧
                // （被控端 memcmp 去重），故不是一上来就报错，而是按 [`FreezeWatchdog`] 分级升级：
                //   第 1 级（3 s）：请求一张关键帧（既有行为；常规情况只记 `debug`）；
                //   第 2 级（6 s，上一次请求仍没换回任何帧）：重置解码链路 + 立即再请求关键帧；
                //   第 3 级（10 s）：以 `deliberate: false` 收尾，交给上层自动重连。
                // 收到任何画面帧（视频包 / 补丁）都会把计数与级别清零（`FreezeWatchdog::on_frame`）。
                let now = Instant::now();
                match freeze.action(now, last_frame_at) {
                    FreezeAction::None => {}
                    FreezeAction::RequestKeyframe => {
                        // **静止桌面上这条看门狗每 3s 必触发一次，且是假警报**：被控端的 memcmp 去重
                        // 让静止画面合法地不产帧，关键帧请求会立刻换回一帧。所以常规情况只记 `debug`——
                        // `warn` 会被 `ClientLogLayer` 批量上报到服务端并落 SQLite，一个静止会话就是
                        // 1200 条/小时，既冲垮服务端日志库也淹没真正的告警。只有**上一次请求也没换回帧**
                        // （对端采集/编码真的挂住）才升到 `warn`，那时它才是真信号。
                        let since_ms = now.saturating_duration_since(last_frame_at).as_millis();
                        let next = freeze.on_request(now);
                        let level = freeze.level();
                        if next == 1 {
                            debug!(since_ms, stall_requests = next, level, "长时间未收到画面帧，请求关键帧");
                        } else {
                            warn!(
                                since_ms,
                                stall_requests = next,
                                level,
                                "请求关键帧后仍无画面帧，对端采集或编码可能已挂住"
                            );
                        }
                        let request = SessionMessage::RequestKeyframe {
                            display: selected_display,
                        };
                        if let Err(err) = queues
                            .enqueue_ctrl(&cancel, SessionFrame::screen(request))
                            .await
                        {
                            break Err(err);
                        }
                        config.stats.report(SessionStats::KeyframeRequest {
                            reason: KeyframeReason::StalledNoFrame,
                        });
                    }
                    FreezeAction::ResetDecode => {
                        // 第 2 级：上一次关键帧请求已发满一个窗口仍无任何画面帧 —— 本地解码链路
                        // （卡死的解码器 / 作废的参考链 / 积压的旧帧）也是嫌疑，先整条重置再请一张
                        // IDR 起步。解码器对象归解码任务所有，故经既有解码队列递 `Reset` 命令，
                        // 复用其「解码失败」的恢复路径（丢实例 + 清序号 + 等下一张关键帧）。
                        let since_ms = now.saturating_duration_since(last_frame_at).as_millis();
                        let next = freeze.on_decode_reset(now);
                        let dropped = decode_queue.clear_pending();
                        if matches!(decode_queue.push(DecodeJob::Reset), PushOutcome::Closed) {
                            break Err(RemoteError::Platform("画面解码任务已结束".to_owned()));
                        }
                        // 参考链作废：解码器已丢弃，新 IDR 入队前不放行 P 帧（见 [`ChainGate`]）。
                        chain.on_drop();
                        // 立即再请求一次关键帧：绕开 [`KeyframeGate`] 的去重窗口与退避。
                        let request = keyframe_gate.on_reset(
                            selected_display,
                            KeyframeReason::StalledNoFrame,
                            now,
                        );
                        warn!(
                            since_ms,
                            stall_requests = next,
                            level = freeze.level(),
                            dropped_jobs = dropped,
                            "请求关键帧后仍无画面帧，重置解码链路并再次请求关键帧（第 2 级自愈）"
                        );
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
                    FreezeAction::EndSession => {
                        // 第 3 级：请求关键帧 + 重置解码链路都没能换回任何画面帧 —— 判定本端自愈
                        // 手段已用尽，以非主动方式收尾（`deliberate: false`）交给上层自动重连。
                        warn!(
                            since_ms = now.saturating_duration_since(last_frame_at).as_millis(),
                            stall_requests = freeze.stall_requests,
                            level = 3_u8,
                            reached_level = freeze.level(),
                            "长时间无画面帧且分级自愈均未恢复，结束会话交给上层重连"
                        );
                        FREEZE_ABORT_REASON.clone_into(&mut reason);
                        break 'session Ok(SessionEnd {
                            reason: reason.clone(),
                            deliberate: false,
                        });
                    }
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
                                if let (Some(rt), Some(tx)) =
                                    (migration.as_ref(), mig_evt_tx.as_ref())
                                {
                                    let (fatal, reported) = apply_migration_actions(
                                        actions,
                                        rt,
                                        mig_handle.as_ref(),
                                        tx,
                                        &mut queues,
                                        &cancel,
                                    )
                                    .await;
                                    apply_path_report(
                                        reported,
                                        mig_handle.as_ref(),
                                        &mut current_path,
                                        &mut reliable_metrics,
                                        &mut last_transport,
                                    );
                                    if let Some(err) = fatal {
                                        break Err(err);
                                    }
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
                if let (Some(rt), Some(tx)) = (migration.as_ref(), mig_evt_tx.as_ref()) {
                    let (fatal, reported) = apply_migration_actions(
                        actions,
                        rt,
                        mig_handle.as_ref(),
                        tx,
                        &mut queues,
                        &cancel,
                    )
                    .await;
                    apply_path_report(
                        reported,
                        mig_handle.as_ref(),
                        &mut current_path,
                        &mut reliable_metrics,
                        &mut last_transport,
                    );
                    if let Some(err) = fatal {
                        break Err(err);
                    }
                }
            }
            // 迁移建立任务 / 写任务的事件（进程内，不上线）。
            Some(ev) = recv_migrate_event(&mut mig_evt_rx), if migration.is_some() => {
                let now = Instant::now();
                let actions = machine
                    .as_mut()
                    .map_or_else(Vec::new, |m| m.on_event(ev, now));
                if let (Some(rt), Some(tx)) = (migration.as_ref(), mig_evt_tx.as_ref()) {
                    let (fatal, reported) = apply_migration_actions(
                        actions,
                        rt,
                        mig_handle.as_ref(),
                        tx,
                        &mut queues,
                        &cancel,
                    )
                    .await;
                    apply_path_report(
                        reported,
                        mig_handle.as_ref(),
                        &mut current_path,
                        &mut reliable_metrics,
                        &mut last_transport,
                    );
                    if let Some(err) = fatal {
                        break Err(err);
                    }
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
                                if let (Some(rt), Some(tx)) =
                                    (migration.as_ref(), mig_evt_tx.as_ref())
                                {
                                    let (fatal, reported) = apply_migration_actions(
                                        actions,
                                        rt,
                                        mig_handle.as_ref(),
                                        tx,
                                        &mut queues,
                                        &cancel,
                                    )
                                    .await;
                                    apply_path_report(
                                        reported,
                                        mig_handle.as_ref(),
                                        &mut current_path,
                                        &mut reliable_metrics,
                                        &mut last_transport,
                                    );
                                    if let Some(err) = fatal {
                                        break Err(err);
                                    }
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
                            // 只投递原始载荷；解码在独立任务里做（见 `decode_loop`）。
                            // 同时记收码率窗口与「最近收帧时刻」（QoS 反馈 / 无帧看门狗用）。
                            recv_bytes = recv_bytes.saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));
                            recv_bytes_total = recv_bytes_total
                                .saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));
                            // 带宽估计（v14）：**与收码率同一处**统计——所有收到的视频包（含后面
                            // 等待 IDR 时被丢的 P 帧），口径是「链路送达了什么」而不是「解码了什么」。
                            feed_bandwidth_sample(
                                &mut bw_estimator,
                                &mut bw_last_sample,
                                &mut bw_last_state,
                                capture_ts_us,
                                now_us(),
                                u64::try_from(data.len()).unwrap_or(u64::MAX),
                            );
                            // 帧到了：看门狗若是「首次请求」路径，计数回到 0，下次仍只记 `debug`；
                            // 分级自愈状态同样清零（恢复供帧后不会误升级到第 2/3 级）。
                            // 注意 `last_frame_at` 衡量的是「收到包」，不是「解出帧」，故下面
                            // 主动丢弃 P 帧时也要更新它。
                            freeze.on_frame();
                            last_frame_at = Instant::now();
                            window_packets = window_packets.saturating_add(1);
                            // 帧到达抖动（A5）：相邻到达间隔的**二阶差分**，间隔 > 1s 的样本
                            // 丢弃（那是「重新开始」，不是抖动）。
                            if let Some(prev_at) = last_packet_at.replace(Instant::now()) {
                                let interval = prev_at.elapsed();
                                if interval <= Duration::from_secs(1) {
                                    if let Some(prev_interval) = prev_packet_interval {
                                        let delta = interval.abs_diff(prev_interval);
                                        jitter_sum_us = jitter_sum_us
                                            .saturating_add(u64::try_from(delta.as_micros()).unwrap_or(u64::MAX));
                                        jitter_samples = jitter_samples.saturating_add(1);
                                    }
                                    prev_packet_interval = Some(interval);
                                } else {
                                    prev_packet_interval = None;
                                }
                            }
                            // 编码尺寸（A2）：`ScreenConfig` 也会报，这里按包兜底去重。
                            if reported_dims != Some((width, height)) {
                                reported_dims = Some((width, height));
                                config.stats.report(SessionStats::EncodeDims { width, height });
                            }
                            if selected_codec.is_some_and(|selected| selected != codec) {
                                debug!(?codec, ?selected_codec, "视频包 codec 与已选 codec 不一致");
                            }
                            let keyframe = flags & VIDEO_FLAG_KEYFRAME != 0;
                            // 第一道闸门：参考链断了、且还没有新的关键帧**入队** → P 帧不入队。
                            //
                            // 旧实现读的是解码任务共享的 `awaiting_keyframe`，而它在 **IDR 解码
                            // 成功之后**才清；真机上一次 IDR 解码本身就可能 445 ms（DXVA 回读
                            // 停顿，卷宗 §2.1），这段时间里到达的 2–5 张 P 帧全被丢掉 → 每张都让
                            // 解码任务的序号出现断层 → 解码任务再重置一次、再请一张 IDR →
                            // 一次事件换回 3 张 IDR（91 秒 27 张，39% 带宽）。
                            //
                            // 正确语义是「直到 IDR **已入队**」：IDR 一旦进入队列，它之后的 P 帧
                            // 在队列里天然排在它后面、可以按序解码，闸门必须立刻打开；只有
                            // 「请求已发出、IDR 还没到」期间到达的 P 帧才必须丢。清除点见下面
                            // `chain.on_keyframe_enqueued()`。[`ChainGate`] 有单测锁住这一点。
                            if chain.should_drop(keyframe) {
                                window_dropped = window_dropped.saturating_add(1);
                                window_drop_awaiting = window_drop_awaiting.saturating_add(1);
                                if latency::enabled() {
                                    info!(
                                        target: "latency",
                                        "controller_drop seq={} reason=awaiting",
                                        seq
                                    );
                                }
                                debug!("等待关键帧期间丢弃 P 帧（不让它占用解码队列）");
                                continue;
                            }
                            let backlog = decode_queue.backlog();
                            // 队列满时**按参考链截断**（见 [`flush_keep`]）：留下最新关键帧及其
                            // 之后的帧（参考链完好，不会花屏），丢掉它之前那段作废的链。
                            match decode_queue.push(DecodeJob::Packet {
                                display,
                                seq,
                                codec,
                                flags,
                                width,
                                height,
                                data,
                                capture_ts_us,
                                recv_us: now_us(),
                            }) {
                                PushOutcome::Queued => {
                                    // **闸门的清除点**：IDR 已入队，后面的 P 帧可以正常入队。
                                    if keyframe {
                                        chain.on_keyframe_enqueued();
                                    }
                                }
                                PushOutcome::Flushed(report) => {
                                    // 本包被拒时它自己也算一帧丢弃。
                                    let dropped = report
                                        .dropped_frames
                                        .saturating_add(usize::from(!report.admitted));
                                    let dropped_u32 = u32::try_from(dropped).unwrap_or(u32::MAX);
                                    window_dropped = window_dropped.saturating_add(dropped_u32);
                                    window_drop_queue_full =
                                        window_drop_queue_full.saturating_add(dropped_u32);
                                    window_flushed = window_flushed.saturating_add(dropped_u32);
                                    if latency::enabled() {
                                        // `flushed=n` 是**截断丢掉**的旧帧数；`admitted=false`
                                        // 表示本包也一起丢了（它与留下的链之间已断开）。
                                        info!(
                                            target: "latency",
                                            "controller_drop seq={} reason=queue_full flushed={} patches={} kept_from_keyframe={} admitted={} backlog={}",
                                            seq,
                                            report.dropped_frames,
                                            report.dropped_patches,
                                            report.anchored,
                                            report.admitted,
                                            backlog
                                        );
                                    }
                                    if report.admitted {
                                        // 截断后队列里有关键帧基准：留下的帧与紧随其后的这一帧
                                        // 都能按序解码，闸门打开、不必再请 IDR。
                                        chain.on_keyframe_enqueued();
                                    } else {
                                        // 参考链上留了缺口（大概率是整队清空）：关闸门并请求
                                        // 一张 IDR，后续 P 帧一律不入队。
                                        chain.on_drop();
                                        if let Some(request) = keyframe_gate.on_break(
                                            display,
                                            KeyframeReason::QueueOverflow,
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
                                // 视频包永远可截断/可入队（见 `DecodeQueue::push`）。
                                PushOutcome::Dropped => {
                                    debug!(seq, "视频包被解码队列拒绝（不应发生）");
                                }
                                PushOutcome::Closed => {
                                    break Err(RemoteError::Platform(
                                        "画面解码任务已结束".to_owned(),
                                    ));
                                }
                            }
                            // 积压达到门槛 → 不等 1 s 节拍，立即发一条 `QosFeedback` 让被控端
                            // 提前刹车（见 [`URGENT_BACKLOG_FRAMES`]）。`backlog` 是入队前的深度。
                            let backlog_after = decode_queue.backlog();
                            if backlog.max(backlog_after) >= URGENT_BACKLOG_FRAMES {
                                let now = Instant::now();
                                let due = last_urgent_feedback.is_none_or(|at| {
                                    now.saturating_duration_since(at)
                                        >= URGENT_FEEDBACK_MIN_INTERVAL
                                });
                                if due {
                                    last_urgent_feedback = Some(now);
                                    // 收码率按「上一条反馈 → 本条反馈」窗口算：被控端
                                    // `sent_kbps` 的窗口也是同一段（`advance_meter` 在每条
                                    // QosFeedback 上推进），两边口径一致才能比投递率/排空。
                                    let elapsed = feedback_sent_at
                                        .elapsed()
                                        .as_secs_f64()
                                        .max(f64::EPSILON);
                                    let bytes = recv_bytes_total.saturating_sub(feedback_recv_bytes);
                                    #[expect(
                                        clippy::cast_possible_truncation,
                                        clippy::cast_sign_loss,
                                        clippy::cast_precision_loss,
                                        reason = "窗口字节数/收码率为有界非负值，取整后落在 u32 内"
                                    )]
                                    let recv_kbps =
                                        (bytes as f64 * 8.0 / 1000.0 / elapsed).round() as u32;
                                    feedback_sent_at = Instant::now();
                                    feedback_recv_bytes = recv_bytes_total;
                                    let (bw_kbps, trend_permille, trend_state, loss_permille) =
                                        feedback_bandwidth_fields(&bw_estimator.estimate());
                                    let feedback = SessionMessage::QosFeedback {
                                        rtt_ms: last_rtt_ms.unwrap_or(0),
                                        recv_kbps,
                                        decode_ms: decode_shared
                                            .decode_ms
                                            .load(Ordering::Relaxed),
                                        backlog: backlog_after,
                                        bw_kbps,
                                        trend_permille,
                                        trend_state,
                                        loss_permille,
                                    };
                                    if let Err(err) = queues
                                        .enqueue_ctrl(&cancel, SessionFrame::screen(feedback))
                                        .await
                                    {
                                        break 'session Err(err);
                                    }
                                    debug!(
                                        backlog = backlog_after,
                                        recv_kbps,
                                        "积压触发即时 QoS 反馈（不等 1 s 节拍）"
                                    );
                                }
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
                            // 补丁也是「收到画面帧」：它证明对端采集/编码还活着，「长时间无帧」
                            // 看门狗必须因此保持安静（否则静止桌面在补丁模式下每 3s 白请 IDR），
                            // 分级自愈的计数/级别也一并清零。
                            freeze.on_frame();
                            last_frame_at = Instant::now();
                            // 抖动读数跨模式切换不采样：补丁模式期间没有视频包，若沿用上一个
                            // 视频包的到达时刻，模式切换那一刻会被算成一个巨大的「帧间隔」，
                            // 把 A5 抖动读数冲高。补丁到达即视为序列中断，重新起算相邻视频包
                            // 间隔——抖动的定义不变（仍是相邻视频包到达间隔的二阶差分）。
                            last_packet_at = None;
                            prev_packet_interval = None;
                            // 空批 = 保活：不入队、不重绘，只让上面的看门狗计时生效。
                            if rects.is_empty() {
                                continue;
                            }
                            // 补丁载荷同样是接收码率的一部分：补丁模式下几乎没有全帧，
                            // 只统计 `VideoPacket` 会让 `recv_kbps` 失真。
                            let patch_bytes = rects.iter().fold(0_u64, |acc, rect| {
                                acc.saturating_add(
                                    u64::try_from(rect.data.len()).unwrap_or(u64::MAX),
                                )
                            });
                            recv_bytes = recv_bytes.saturating_add(patch_bytes);
                            recv_bytes_total = recv_bytes_total.saturating_add(patch_bytes);
                            // 补丁批同样喂带宽估计（与 `recv_bytes_total` 同一处）：补丁模式下
                            // 没有视频包，不喂就会让估计器窗口里没有到达样本（吞吐跌到 0/无样本）。
                            feed_bandwidth_sample(
                                &mut bw_estimator,
                                &mut bw_last_sample,
                                &mut bw_last_state,
                                capture_ts_us,
                                now_us(),
                                patch_bytes,
                            );
                            // 廉价校验放在主循环：畸形几何/超量矩形不该占用解码队列。
                            // 补丁**不允许静默丢弃**——丢弃必须换回一个关键帧。
                            if width == 0
                                || height == 0
                                || width > MAX_FRAME_DIM
                                || height > MAX_FRAME_DIM
                                || !width.is_multiple_of(2)
                                || !height.is_multiple_of(2)
                                || rects.len() > MAX_REGION_RECTS
                            {
                                debug!(
                                    monitor,
                                    width,
                                    height,
                                    rects = rects.len(),
                                    "补丁批的帧几何非法，丢弃并请求关键帧"
                                );
                                if let Some(request) =
                                    keyframe_gate.on_break(monitor, KeyframeReason::DecodeError, Instant::now())
                                {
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
                                continue;
                            }
                            // 补丁入队同样**不阻塞**：队列满时拒绝本批（补丁不可淘汰，见
                            // [`DecodeQueue`]），换一整帧重建合成帧。
                            match decode_queue.push(DecodeJob::Region {
                                display: monitor,
                                width,
                                height,
                                rects,
                                capture_ts_us,
                                recv_us: now_us(),
                            }) {
                                // 补丁只会是 `Queued` 或 `Dropped`（截断只对视频包生效）。
                                PushOutcome::Queued | PushOutcome::Flushed(_) => {}
                                PushOutcome::Dropped => {
                                    // 补丁不是参考链上的帧，**不**动 [`ChainGate`]：丢一批补丁
                                    // 不会让后续 P 帧不可解码，只需要一张全帧把合成帧重建。
                                    if latency::enabled() {
                                        // 补丁不计入 `window_drop_*`（那套计数器沿用视频包
                                        // 口径，与 `SessionStats::Decode::dropped` 对齐）。
                                        info!(
                                            target: "latency",
                                            "controller_drop seq=- reason=queue_full kind=patch monitor={}",
                                            monitor
                                        );
                                    }
                                    debug!(monitor, "解码队列已满，丢弃补丁批并请求关键帧");
                                    if let Some(request) = keyframe_gate.on_break(
                                        monitor,
                                        KeyframeReason::QueueOverflow,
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
                                PushOutcome::Closed => {
                                    break Err(RemoteError::Platform(
                                        "画面解码任务已结束".to_owned(),
                                    ));
                                }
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
                                    last_rtt_ms = Some(u32::try_from(rtt.as_millis()).unwrap_or(u32::MAX));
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
    let _ = transfer.abort_all(&reason);
    queues.close(SessionFrame::control(SessionMessage::Bye {
        reason: reason.clone(),
    }));
    drop(queues);
    let mut writer_task = writer_task;
    let _ = timeout(BYE_TIMEOUT, &mut writer_task).await;
    writer_task.abort();
    // 解码任务持有 `sink`：必须先让它停下，`on_closed` 之后才不会有画面再投进来。
    // 关闭队列让解码任务的 `pop()` 返回 `None` 并退出（它会把已入队的载荷解完）。
    decode_queue.close();
    let mut decode_task = decode_task;
    let _ = timeout(BYE_TIMEOUT, &mut decode_task).await;
    decode_task.abort();
    sink.on_closed(reason);
    result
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
enum DecodeNotice {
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

/// 主循环的「参考链已断」闸门：自上一个关键帧**入队**以来，是否丢过参考链上的帧。
///
/// **清除点必须是「IDR 入队」而不是「IDR 解出」**。旧实现把清除放在解码任务里、IDR 解码
/// 成功之后，而真机上一次 IDR 解码本身就可能 445 ms（DXVA staging 回读停顿，卷宗 §2.1）：
/// 这段时间里到达的 2–5 张 P 帧全被丢掉 → 每张都让解码任务的序号出现断层 → 解码任务重置
/// 解码器并再请求一次 IDR → 一次事件换回 3 张 IDR（91 秒 27 张、39% 带宽）。
///
/// IDR 一旦**进入队列**，它之后的 P 帧在队列里天然排在它后面、可以按序解码，闸门必须立刻
/// 打开；只有「请求已发出、IDR 还没到」期间到达的 P 帧才必须丢。
///
/// 状态**只由主循环写**（解码侧只经 [`DecodeNotice::Broken`] 告知），因此不存在「解码任务
/// 在别的时刻把它清掉」的竞态——旧实现里两处共写同一个原子，解码成功一帧就会把主循环刚
/// 建好的断链状态抹掉。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ChainGate {
    broken: bool,
}

impl ChainGate {
    /// 成功入队一张关键帧：IDR 之后的 P 帧可以正常解码，闸门打开。
    fn on_keyframe_enqueued(&mut self) {
        self.broken = false;
    }

    /// 有意丢了一帧（或解码侧报告断链）：在下一张关键帧入队前，P 帧一律不放行。
    fn on_drop(&mut self) {
        self.broken = true;
    }

    /// 本包是否应被闸门挡下。关键帧永远放行。
    #[must_use]
    fn should_drop(self, keyframe: bool) -> bool {
        self.broken && !keyframe
    }

    /// 参考链是否仍处于断开状态（P 帧继续被丢弃）。
    ///
    /// [`KeyframeGate::satisfied`] 用它区分「IDR 解出来了」与「参考链真的恢复了」：
    /// 只有后者才允许结束关键帧等待，否则重试节拍会停摆（见该函数的文档）。
    #[must_use]
    fn is_broken(self) -> bool {
        self.broken
    }
}

/// 关键帧请求闸门：**单飞 + 去重 + 超时重试**（主循环独占，纯决策 → 可单测）。
///
/// 不变量：**只要还在等 IDR，就一定有请求在路上**。
///
/// 旧实现把限频状态放在解码任务里（`last_kf_request` + 单个 `kf_pending` + `kf_tick`），而
/// 解码任务正卡在几百毫秒的同步解码调用（现为 `rt-decode` 线程）里，tick 被一起挡住；
/// 主循环侧另有三个互不相干的限频器（无帧看门狗 3 s、老化 400 ms、解码任务 400 ms），
/// 请求被其中任何一个吞掉都没有人补发——真机日志里 63 帧连续 `reason=awaiting`（4.8 s 无画面）
/// 就是这么来的。
///
/// 新模型只有一处状态：
/// - 每个「断链」事件只更新 `desired`（**按显示器/原因去重**），并且只在距上次发送已满
///   当前重试间隔时才真的发；
/// - 等待期间主循环的 `keyframe_tick` 按**指数退避**的间隔重试，直到参考链**确实恢复**
///   （[`Self::satisfied`]）：400 ms → 800 → 1600 → 2400（封顶）。
///
/// **为什么要退避**：固定 400 ms 重试时，一张 IDR 在同一条链路上要几百毫秒到 1 秒才编完/
/// 传完；每个重试都会诱使被控端再编一张 IDR，新 IDR 与旧 IDR 抢同一条链路（编码吞吐与上行
/// 带宽），形成正反馈。被控端的 `KEYFRAME_DEDUP_WINDOW`（现为 200 ms，只兜抢跑竞态）挡不住
/// 这些重试，每个重试都会换来一张真 IDR——本机 release 压测里 `bandwidth` 组 5 次请求换
/// 4 张 IDR、`4k60-mixed` 的 IDR 占出码 29%。退避后同样的等待事件只换回 1–2 张。
#[derive(Debug)]
struct KeyframeGate {
    /// 是否在等 IDR（一次「等待事件」）。
    waiting: bool,
    /// 本次等待的最近一次请求目标；重试沿用同一目标，不重复上报。
    desired: Option<(u32, KeyframeReason)>,
    /// 上一次真正发出的时刻。
    last_sent: Option<Instant>,
    /// 当前重试间隔（每次重试成功后翻倍，封顶 [`KEYFRAME_REQUEST_MAX_INTERVAL`]）。
    interval: Duration,
}

impl Default for KeyframeGate {
    fn default() -> Self {
        Self {
            waiting: false,
            desired: None,
            last_sent: None,
            interval: KEYFRAME_REQUEST_INTERVAL,
        }
    }
}

impl KeyframeGate {
    /// 断链事件：记录目标，并在窗口允许时立刻发一次。
    ///
    /// 返回 `Some` 表示调用方**现在就要**把这条 `RequestKeyframe` 发出去。
    ///
    /// 只有**从「不在等待」进入「等待」**时才把退避重置为基础间隔：等待期间同一事件簇会
    /// 源源不断地报告断链（队列每截断一次就一条），若每次都重置，退避就永远长不上去。
    fn on_break(
        &mut self,
        display: u32,
        reason: KeyframeReason,
        now: Instant,
    ) -> Option<(u32, KeyframeReason)> {
        let was_waiting = self.waiting;
        self.waiting = true;
        self.desired = Some((display, reason));
        if !was_waiting {
            self.interval = KEYFRAME_REQUEST_INTERVAL;
        }
        if self.due(now) {
            self.last_sent = Some(now);
            return self.desired;
        }
        None
    }

    /// 定时重试：仍在等待且已过当前间隔 → 再发一次，并把间隔翻倍（封顶）。
    ///
    /// 首次 `on_break` 的那一发不翻倍：它只是「立刻发一次」，真正的退避从第一次重试开始，
    /// 这样恢复链路正常时（一次重试就够）的时序与旧实现完全一致。
    fn on_tick(&mut self, now: Instant) -> Option<(u32, KeyframeReason)> {
        if !self.waiting || !self.due(now) {
            return None;
        }
        self.last_sent = Some(now);
        self.interval = (self.interval * 2).min(KEYFRAME_REQUEST_MAX_INTERVAL);
        self.desired
    }

    /// IDR 已解出。只有参考链**确实恢复**（没有待补的缺口）时才结束等待。
    ///
    /// `Satisfied` 可能来自**闸门关闭之前就已取出**的那张 IDR：它解出并不代表后来
    /// 因队列截断丢掉的帧被补上了。若此时清掉 `waiting`，`keyframe_tick` 会因
    /// `if is_waiting()` 守卫停止重试，而 `ChainGate` 仍关着 → P 帧被无限丢弃，
    /// 直到 10 s 周期 IDR。真机/本机压测都复现过 6–11 s 零帧。
    fn satisfied(&mut self, chain_broken: bool) {
        if chain_broken {
            return;
        }
        self.waiting = false;
        self.desired = None;
        self.last_sent = None;
        self.interval = KEYFRAME_REQUEST_INTERVAL;
    }

    /// 第 2 级冻结自愈：**立即**强制发一次请求（忽略去重窗口与退避）。
    ///
    /// 主循环刚把解码链路重置掉（见 [`DecodeJob::Reset`]），新解码器必须从一张新 IDR 起步；
    /// 此时闸门若正在等待，退避可能把下一次重试推到 2.4 s 后，白白拖慢恢复——故直接发，并把
    /// 退避重置回基础间隔。等待态置位，保持「只要还在等，就一定有请求在路上」的不变量。
    fn on_reset(
        &mut self,
        display: u32,
        reason: KeyframeReason,
        now: Instant,
    ) -> (u32, KeyframeReason) {
        self.waiting = true;
        self.desired = Some((display, reason));
        self.last_sent = Some(now);
        self.interval = KEYFRAME_REQUEST_INTERVAL;
        (display, reason)
    }

    #[must_use]
    fn is_waiting(&self) -> bool {
        self.waiting
    }

    fn due(&self, now: Instant) -> bool {
        self.last_sent
            .is_none_or(|sent| now.saturating_duration_since(sent) >= self.interval)
    }
}

/// 无帧看门狗在某一拍上的动作（[`FreezeWatchdog::action`] 的输出）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FreezeAction {
    /// 无帧未到判据，或仍在本轮请求的限频窗口内。
    None,
    /// 第 1 级：请求一次关键帧（[`NO_FRAME_TIMEOUT`] 窗口限频）。
    RequestKeyframe,
    /// 第 2 级：重置解码链路并立即再请求一次关键帧（绕过去重/退避）。
    ResetDecode,
    /// 第 3 级：自愈手段已用尽，以非主动方式结束会话交给上层重连。
    EndSession,
}

/// 无帧看门狗的分级自愈状态（方案 W7-2；主循环独占，纯决策 → 可单测）。
///
/// 升级只发生在「请求过关键帧仍整窗口无帧」之后，且**单调递进**：同一轮冻结里只做一次
/// 第 2 级重置（避免解码器重建风暴）；收到任何画面帧（视频包 / 补丁）即回到初始态。
/// 级别由两个计数派生、不另存一份可能失配的状态（见 [`Self::level`]）。
#[derive(Debug, Default)]
struct FreezeWatchdog {
    /// 自最近一次收到画面帧以来看门狗已发出的关键帧请求数（收到帧即归 0）。
    stall_requests: u32,
    /// 本轮冻结是否已经做过第 2 级「重置解码链路」。
    decode_reset_done: bool,
    /// 最近一次看门狗请求的时刻（[`NO_FRAME_TIMEOUT`] 窗口限频，避免静止桌面刷屏）。
    last_request_at: Option<Instant>,
}

impl FreezeWatchdog {
    /// 收到任何画面帧（视频包 / 补丁）：本轮冻结清零，下次无帧从第 1 级重新起算。
    ///
    /// `last_request_at` 不清也无妨：下次无帧满 [`NO_FRAME_TIMEOUT`] 时它必然也已过期。
    fn on_frame(&mut self) {
        self.stall_requests = 0;
        self.decode_reset_done = false;
    }

    /// 当前升级级别（0 = 健康、1 = 已请求关键帧、2 = 已重置解码链路），供日志/断言使用。
    fn level(&self) -> u8 {
        if self.decode_reset_done {
            2
        } else {
            u8::from(self.stall_requests > 0)
        }
    }

    /// `now` 这一拍看门狗该做什么（**纯决策**，不改状态；调用方按动作调 [`Self::on_request`]
    /// 或 [`Self::on_decode_reset`]）。
    ///
    /// 第 3 级先判：总无帧达 [`FREEZE_ABORT_TIMEOUT`] 时不再续命（即使这一拍本来不欠新请求）。
    /// 第 1/2 级共用 [`NO_FRAME_TIMEOUT`] 作为请求窗口：窗口未满就什么都不做。
    /// 第 2 级判据：本轮尚未重置过、且本次请求将是第 [`FREEZE_RESET_AFTER_REQUESTS`] 次
    /// （即上一次请求已发满一个窗口仍无帧）。
    fn action(&self, now: Instant, last_frame_at: Instant) -> FreezeAction {
        let since_frame = now.saturating_duration_since(last_frame_at);
        if since_frame >= FREEZE_ABORT_TIMEOUT {
            return FreezeAction::EndSession;
        }
        if since_frame < NO_FRAME_TIMEOUT {
            return FreezeAction::None;
        }
        if self
            .last_request_at
            .is_some_and(|at| now.saturating_duration_since(at) < NO_FRAME_TIMEOUT)
        {
            return FreezeAction::None;
        }
        if !self.decode_reset_done
            && self.stall_requests.saturating_add(1) >= FREEZE_RESET_AFTER_REQUESTS
        {
            FreezeAction::ResetDecode
        } else {
            FreezeAction::RequestKeyframe
        }
    }

    /// 记一次第 1 级（或第 2 级之后的常规）关键帧请求：返回累计请求数。
    fn on_request(&mut self, now: Instant) -> u32 {
        self.stall_requests = self.stall_requests.saturating_add(1);
        self.last_request_at = Some(now);
        self.stall_requests
    }

    /// 记一次第 2 级重置（其中包含一次立即请求）：返回累计请求数。
    fn on_decode_reset(&mut self, now: Instant) -> u32 {
        self.decode_reset_done = true;
        self.on_request(now)
    }
}

/// 本包的序号是否构成「意料之外的断层」（解码任务用）。
///
/// **关键帧永远不算**：它本身就是新的参考链起点，序号跳跃是正常的（主循环丢掉一批 P 帧之后
/// IDR 必然跳号）。旧实现不区分这一点，于是每次丢包之后到达的 IDR 都被判成断层 → 销毁解码器
/// + 再请求一张 IDR，这是「一次事件换回 3 张 IDR」的另一半来源。
///
/// 主循环有意丢弃的包**根本不会进入解码队列**，所以本函数只在「网络/协议真的漏了一帧」或
/// 「解码任务自己丢过包却忘了推进期望值」时返回 `true`。
#[must_use]
fn seq_is_gap(expected: Option<u64>, seq: u64, keyframe: bool) -> bool {
    !keyframe && expected.is_some_and(|expected| seq != expected)
}

/// 发一条 `RequestKeyframe` 并上报原因。
async fn dispatch_keyframe_request(
    queues: &mut OutboundQueues,
    cancel: &CancellationToken,
    stats: &SessionStatsReporter,
    (display, reason): (u32, KeyframeReason),
) -> RemoteResult<()> {
    queues
        .enqueue_ctrl(
            cancel,
            SessionFrame::screen(SessionMessage::RequestKeyframe { display }),
        )
        .await?;
    stats.report(SessionStats::KeyframeRequest { reason });
    Ok(())
}

/// 投递给常驻 `rt-decode` 线程的一次 `decode` 工作。
struct DecodeWork {
    /// 解码器实例（线程独占执行；正常返回时随回执原样交还）。
    decoder: Box<dyn VideoDecoderApi>,
    /// 待解码的压缩帧载荷。
    data: Vec<u8>,
    /// 回执端：把结果/panic/解码器交回 [`decode_loop`]。
    reply: oneshot::Sender<DecodeReply>,
}

/// 常驻 `rt-decode` 线程的回执。
enum DecodeReply {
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
struct DecodeWorker {
    /// 工作投递端；`None` = 线程尚未启动或已失效（下次投递时重建）。
    tx: Option<mpsc::UnboundedSender<DecodeWork>>,
    /// 常驻线程句柄（`shutdown` 时回收或分离）。
    handle: Option<std::thread::JoinHandle<()>>,
}

impl DecodeWorker {
    /// 空句柄：首次 `submit` 时按需起线程。
    fn new() -> Self {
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
    fn submit(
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
    fn shutdown(&mut self) -> bool {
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
async fn decode_loop(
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

/// 两份**累计**可靠层快照求差，得到每秒增量（[`TransportStats`]）。
///
/// `saturating_sub`：计数器理论上单调，但会话重建/快照竞争下出现倒退时宁可给 0，也不 panic
/// 或回绕成天文数字。
/// 一份可靠层快照增量 → `(重传段数, 发送段总数)`，供 `BandwidthEstimator::on_loss` 估算丢包率。
///
/// `sent_segments` 只计新数据段、`retransmitted_segments` 计实际重传段（TLP / 快速重传 /
/// RTO 批量重传逐段累加），两者互不重叠，所以「总发送量 = 新发 + 重传」、丢包数的下界就是
/// 触发重传的段数。所有差值都用 `saturating_sub`：快照是 `Relaxed` 独立读取的，极端情况下
/// 后一份的某个字段可能暂时领先（例如迁移切换后的第一份），这里只保证不 panic。
fn loss_sample(prev: ReliableSnapshot, now: ReliableSnapshot) -> (u32, u32) {
    let sent = now.sent_segments.saturating_sub(prev.sent_segments);
    let retx = now
        .retransmitted_segments
        .saturating_sub(prev.retransmitted_segments);
    let total = sent.saturating_add(retx);
    let lost = retx.min(total);
    (
        u32::try_from(lost).unwrap_or(u32::MAX),
        u32::try_from(total).unwrap_or(u32::MAX),
    )
}

fn transport_delta(prev: ReliableSnapshot, now: ReliableSnapshot) -> TransportStats {
    let delta = |now: u64, prev: u64| u32::try_from(now.saturating_sub(prev)).unwrap_or(u32::MAX);
    TransportStats {
        rto: delta(now.rto_timeouts, prev.rto_timeouts),
        fast_retransmit: delta(now.fast_retransmits, prev.fast_retransmits),
        out_of_order: delta(now.out_of_order_segments, prev.out_of_order_segments),
        duplicate: delta(now.duplicate_segments, prev.duplicate_segments),
        out_of_window: delta(now.out_of_window_drops, prev.out_of_window_drops),
    }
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

/// 控制器 `CodecOffer.h265_444` 的判定：受 H.265 偏好开关与解码器工厂能力共同约束。
///
/// 偏好关闭（或环境变量强制关闭 H.265）时一律不声明，避免被控端选到用户已禁用的 HEVC。
fn offer_h265_444(prefer_h265: bool, factory: Option<&Arc<dyn VideoDecoderFactory>>) -> bool {
    prefer_h265 && factory.is_some_and(|factory| factory.supports_h265_444())
}

/// 两次解码完成之间的空闲间隔（毫秒），**纯函数**便于单测。
///
/// `last_done_us == 0` 是「本会话还没解码过」的哨兵，返回 0（不能拿进程启动至今去减，
/// 否则首个可解码帧会被报成一个巨大的空闲）。时钟倒退同样饱和成 0：这里只描述
/// 「闲置了多久」，负值是毫无意义的噪声，不该在日志里变成天文数字。
fn idle_ms(now_us: u64, last_done_us: u64) -> u64 {
    if last_done_us == 0 {
        return 0;
    }
    now_us.saturating_sub(last_done_us) / 1000
}

/// 把 [`TransferHub::abort_all`] 返回的 `FileError` 依次投进出站队列。
///
/// **必须回发**：发送方读文件失败后不会再有任何 chunk 流动，对端既等不到 `FileDone` 也等不到
/// 错误，会一直挂在半途（UI 停在 99%）。`FileError` 属 file 类：队列满时进暂存区、下一拍重试，
/// 绝不阻塞主循环。
async fn send_file_errors(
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
mod tests {
    use super::*;
    use crate::auth::ack_mac;
    use crate::crypto::{derive_session_keys, Cipher, EphemeralKeyPair};
    use crate::error::RemoteResult;
    use crate::input_buffer::InputBuffer;
    use crate::screen::{DecodedFrame, DisplayInfo, FrameSink, InputEvent, KeyEvent};
    use crate::session::{
        plan_controller_handshake, ControllerHandshake, SessionCodec, SessionFrame, SessionMessage,
        LIVENESS_TIMEOUT,
    };
    use crate::transfer::{TransferEvent, TransferHub};
    use crate::transport::BoxDuplex;
    // `.send(..)` 只有测试里的 peer writer 用得到（lib 层所有出站都走队列，不再直接写 writer），
    // 故 `SinkExt` 只在测试模块引入。
    use futures_util::SinkExt as _;
    use rust_tunnel_common::protocol::RemoteMode;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{ReadHalf, WriteHalf};
    use tokio::sync::{mpsc, Notify};
    use tokio_util::codec::{FramedRead, FramedWrite};
    use tokio_util::sync::CancellationToken;

    /// 单条等待上限，避免测试挂死。
    const WAIT: Duration = Duration::from_secs(5);

    /// 取消 / 命令通道关闭**同时**就绪这一竞态的重复轮数（见用例 5）。
    const RACE_ROUNDS: usize = 16;

    type PeerRead = FramedRead<ReadHalf<BoxDuplex>, SessionCodec>;
    type PeerWrite = FramedWrite<WriteHalf<BoxDuplex>, SessionCodec>;

    /// 记录 `on_closed` 的假上报目标。
    #[derive(Default)]
    struct FakeSink {
        closed: Mutex<Option<String>>,
    }

    impl FrameSink for FakeSink {
        fn on_displays(&self, _displays: Vec<DisplayInfo>) {}
        fn on_frame(&self, _frame: DecodedFrame) {}
        fn on_closed(&self, reason: String) {
            if let Ok(mut guard) = self.closed.lock() {
                *guard = Some(reason);
            }
        }
    }

    /// 空闲的传输状态机（这些用例不测文件传输）。
    fn transfer_hub() -> (TransferHub, mpsc::UnboundedReceiver<TransferEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (TransferHub::new(None, std::env::temp_dir(), tx), rx)
    }

    /// 作为「被控端」完成握手：回一个合法的 `HelloAck`，返回装好加密的读写半边。
    ///
    /// 会话循环不发 `Hello`（由建立阶段流水线写出），故这里直接用 `plan` 里的控制器临时公钥
    /// 算 MAC，无需真的先读一帧。
    async fn controlled_peer_handshake(
        stream: BoxDuplex,
        plan: &ControllerHandshake,
        token: &str,
        session_id: &str,
    ) -> (PeerRead, PeerWrite) {
        // 被测控制器引擎现在走 ChunkStream：对端替身需同层对讲（首写 HelloAck 保持原始帧）。
        let stream = crate::chunk_stream::wrap_test_peer_controlled(stream);
        let (read_half, write_half) = tokio::io::split(stream);
        let mut reader = FramedRead::new(read_half, SessionCodec::new());
        let mut writer = FramedWrite::new(write_half, SessionCodec::new());

        let responder = EphemeralKeyPair::generate();
        let responder_pub = responder.public_bytes();
        let initiator_pub = plan.keypair.public_bytes();
        let mac = ack_mac(token, session_id, &responder_pub, &initiator_pub);
        writer
            .send(SessionFrame::control(SessionMessage::HelloAck {
                accepted: true,
                reason: None,
                displays: Vec::new(),
                x25519_pub: responder_pub.to_vec(),
                hmac_ack: mac,
            }))
            .await
            .expect("回 HelloAck 应成功");

        let shared = responder
            .diffie_hellman(&initiator_pub)
            .expect("ECDH 应成功");
        // 本端扮演被控端（响应方）：`initiator=false`。
        let keys = derive_session_keys(
            token,
            &shared,
            session_id,
            &initiator_pub,
            &responder_pub,
            false,
        );
        reader
            .decoder_mut()
            .set_cipher(Cipher::new(keys.recv).expect("密钥长度合法"));
        writer
            .encoder_mut()
            .set_cipher(Cipher::new(keys.send).expect("密钥长度合法"));
        (reader, writer)
    }

    /// 后台把对端读端排空（用于让收尾的 `Bye` 能落地）。
    fn spawn_drain(mut reader: PeerRead) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while let Some(item) = reader.next().await {
                if item.is_err() {
                    break;
                }
            }
        })
    }

    fn config(session_id: &str, token: &str) -> ControllerConfig {
        ControllerConfig {
            session_id: session_id.to_owned(),
            token: token.to_owned(),
            local_name: "111111111".to_owned(),
            mode: RemoteMode::Control,
            stats: SessionStatsReporter::noop(),
            h264_decoder_factory: None,
            h265_decoder_factory: None,
            prefer_h265: true,
            audio: None,
            audio_enabled: false,
            reliable: None,
        }
    }

    fn controller_task(
        stream: BoxDuplex,
        plan: ControllerHandshake,
        cmd_rx: mpsc::Receiver<ControllerCommand>,
        sink: Arc<dyn FrameSink>,
        cancel: CancellationToken,
    ) -> tokio::task::JoinHandle<RemoteResult<SessionEnd>> {
        tokio::spawn(run_controller(
            stream,
            config("sess-1", "TOK"),
            plan,
            cmd_rx,
            transfer_hub().0,
            sink,
            cancel,
        ))
    }

    /// 1. 取消必须能打断「已阻塞在发送里」的会话循环（核心回归）。
    ///
    /// 对端**完全不读**，先灌一条 1 MiB 的命令把写缓冲填满，使循环卡在 `send_cancellable`；
    /// 此时 fire 取消，循环必须脱身并让整个 `run_controller` 返回。修复前该发送发生在 `select!`
    /// 的 handler 内，取消分支得不到轮询，循环会一直阻塞到测试超时。
    ///
    /// 注意**不能**在取消后再去读对端：读端一消费，被卡住的发送就能推进，连修复前的代码也会
    /// 「自行恢复」，测试就测不到取消了。故这里对端自始至终不读，收尾的 `Bye` 只能等满
    /// `BYE_TIMEOUT`（2s），返回时间以 3s 为上界。
    #[tokio::test]
    async fn cancel_interrupts_blocked_send() {
        // duplex 容量远小于要发的帧：写缓冲很快填满，`send` 必然挂起。
        let (a, b) = tokio::io::duplex(16 * 1024);
        let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
        // 对端**完全不读**：读半边攥着不放（drop 掉会让控制器写拿到 broken pipe，就测不到阻塞了）。
        let (_peer_reader, _peer_writer) =
            controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;

        let sink = Arc::new(FakeSink::default());
        let (cmd_tx, cmd_rx) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let task = controller_task(Box::new(a), plan, cmd_rx, sink.clone(), cancel.clone());

        // 等握手进入主循环，再灌一条大命令把写缓冲填满。
        tokio::time::sleep(Duration::from_millis(100)).await;
        cmd_tx
            .send(ControllerCommand::Clipboard("x".repeat(1_000_000)))
            .await
            .expect("投递命令");
        tokio::time::sleep(Duration::from_millis(200)).await;

        // 此刻循环卡在 `send_cancellable` 里。fire 取消 → 必须脱身。
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("取消后应脱身并返回（修复前会永久阻塞在 handler 内的发送里）")
            .expect("任务不应 panic");
        assert!(result.is_ok(), "取消应正常收尾，实得 {result:?}");
    }

    /// 2. 取消后不能卡在收尾：即便对端**始终不读**，`Bye` 也会因限时而放弃，并在其后投递
    ///    `on_closed`（覆盖 `BYE_TIMEOUT`）。
    #[tokio::test]
    async fn cancel_does_not_block_teardown() {
        let (a, b) = tokio::io::duplex(16 * 1024);
        let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
        let (_peer_reader, _peer_writer) =
            controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;

        let sink = Arc::new(FakeSink::default());
        let (cmd_tx, cmd_rx) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let task = controller_task(Box::new(a), plan, cmd_rx, sink.clone(), cancel.clone());

        tokio::time::sleep(Duration::from_millis(100)).await;
        cmd_tx
            .send(ControllerCommand::Clipboard("x".repeat(1_000_000)))
            .await
            .expect("投递命令");
        tokio::time::sleep(Duration::from_millis(200)).await;

        // 对端**始终不读**：收尾 `Bye` 发不出去，只能等 `BYE_TIMEOUT`；但 teardown 必须继续，
        // `on_closed` 必须照投——限时失效会在这里超时。
        cancel.cancel();
        let result = tokio::time::timeout(WAIT, task)
            .await
            .expect("取消后整个 run_controller 应在有限时间内返回（Bye 限时失效会出现此超时）")
            .expect("任务不应 panic");
        assert!(result.is_ok(), "取消应正常收尾，实得 {result:?}");
        assert_eq!(
            sink.closed.lock().unwrap().as_deref(),
            Some("用户中断"),
            "收尾原因应为用户中断，说明 on_closed 在 Bye 限时后仍被投递"
        );
    }

    /// 3. 命令通道关闭时循环必须退出，而不是空转（`recv()` 对已关闭通道每次都 `Ready(None)`）。
    #[tokio::test]
    async fn closed_command_channel_exits_loop() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
        let (peer_reader, _peer_writer) =
            controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;
        let _drain = spawn_drain(peer_reader);

        let sink = Arc::new(FakeSink::default());
        let (cmd_tx, cmd_rx) = mpsc::channel::<ControllerCommand>(4);
        let cancel = CancellationToken::new();
        let task = controller_task(Box::new(a), plan, cmd_rx, sink.clone(), cancel);

        // 等进入主循环后 drop 命令发送端。
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(cmd_tx);

        let result = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("命令通道关闭后循环应立即退出，而不是空转")
            .expect("任务不应 panic");
        assert!(
            result.is_ok(),
            "命令通道关闭应按正常结束处理，实得 {result:?}"
        );
        assert_eq!(
            sink.closed.lock().unwrap().as_deref(),
            Some("会话命令通道已关闭"),
            "收尾原因应指明命令通道关闭"
        );
    }

    /// 4. 会话一建立就发一次心跳，往返被算成延迟样本上报。
    ///
    /// UI 的「开窗即有读数」全靠这一点：心跳 interval 的起点写成 `now + HEARTBEAT_INTERVAL` 时，
    /// 首个样本要等满一个周期才出现，用户开窗看到的是空白。所以这里用 **300ms** 的上限锁住
    /// 「立即」——远小于 [`HEARTBEAT_INTERVAL`]（1s），写成延迟起点必然超时。
    #[tokio::test]
    async fn session_start_reports_rtt_immediately() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
        let (mut peer_reader, mut peer_writer) =
            controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;

        // 被控端：把收到的 `Heartbeat` 回一个 `HeartbeatAck`（其余帧不管）。
        let peer = tokio::spawn(async move {
            while let Some(Ok(frame)) = peer_reader.next().await {
                if matches!(frame.message, SessionMessage::Heartbeat { .. })
                    && peer_writer
                        .send(SessionFrame::control(SessionMessage::HeartbeatAck {
                            t2_us: 1,
                            t3_us: 2,
                        }))
                        .await
                        .is_err()
                {
                    break;
                }
            }
        });

        let sink = Arc::new(FakeSink::default());
        let (_cmd_tx, cmd_rx) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let (stats_tx, mut stats_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_controller(
            Box::new(a),
            ControllerConfig {
                stats: SessionStatsReporter::new(stats_tx),
                ..config("sess-1", "TOK")
            },
            plan,
            cmd_rx,
            transfer_hub().0,
            sink,
            cancel.clone(),
        ));

        // 首个样本应是 RTT（心跳的起点取 `now`，首个 tick 立即到期）；解码侧读数要等 1s 的
        // QoS 窗口，故这里跳过非 RTT 事件，直到拿到 RTT 或超时。
        let rtt = tokio::time::timeout(Duration::from_millis(300), async {
            loop {
                match stats_rx.recv().await {
                    Some(SessionStats::Rtt(rtt)) => break rtt,
                    // 解码侧读数（每秒一条）先于 RTT 到达时跳过它。
                    Some(_) => {}
                    None => panic!("统计通道不该被关闭"),
                }
            }
        })
        .await
        .expect("会话建立后 300ms 内就该有延迟样本（首个 tick 立即到期）");
        assert!(
            rtt < Duration::from_millis(300),
            "内存管道 RTT 不该是 {rtt:?}"
        );

        cancel.cancel();
        let _ = tokio::time::timeout(WAIT, task).await;
        peer.abort();
    }

    /// 6. 控制器每秒发一条 `QosFeedback`（阶段 3 闭环的输入端；不新增协议变体）。
    ///
    /// 首个 QoS tick 在 `+1s`，故这里用 1.5s 的上限锁住「每秒一条」；写成「不发」必然超时。
    #[tokio::test]
    async fn controller_sends_qos_feedback_periodically() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
        let (mut peer_reader, _peer_writer) =
            controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;

        let sink = Arc::new(FakeSink::default());
        let (_cmd_tx, cmd_rx) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let task = controller_task(Box::new(a), plan, cmd_rx, sink, cancel.clone());

        let saw = tokio::time::timeout(Duration::from_millis(1500), async {
            while let Some(Ok(frame)) = peer_reader.next().await {
                if matches!(frame.message, SessionMessage::QosFeedback { .. }) {
                    return true;
                }
            }
            false
        })
        .await
        .expect("1.5s 内应收到一条 QosFeedback（每秒一条）");
        assert!(saw, "被控端应收到 QosFeedback");

        cancel.cancel();
        let _ = tokio::time::timeout(WAIT, task).await;
    }

    /// 7. 对端不再回 `HeartbeatAck` 时，必须在 `LIVENESS_TIMEOUT` 附近以**非主动**方式结束。
    ///
    /// 中继停转发但 TCP 不断（半开/零窗口）时，对端不会给我们任何错误——没有这个判据，会话会
    /// 永久冻结而 UI 仍显示在线。用 `start_paused` 的虚拟时钟跳过真实的 4s 等待。
    #[tokio::test(start_paused = true)]
    async fn heartbeat_timeout_ends_session_as_link_failure() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
        let (mut peer_reader, peer_writer) =
            controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;

        // 对端只排空、**从不回 HeartbeatAck**。writer 必须攥在手里：drop 掉会让控制器读到
        // EOF，会话将以「对端已关闭连接」提前结束，测到的就不是超时判据了。
        let peer = tokio::spawn(async move {
            let _keep_writer = peer_writer;
            while let Some(Ok(_frame)) = peer_reader.next().await {}
        });

        let sink = Arc::new(FakeSink::default());
        let (_cmd_tx, cmd_rx) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let task = controller_task(Box::new(a), plan, cmd_rx, sink.clone(), cancel);

        // 首个心跳立即发出，此后每 `HEARTBEAT_INTERVAL` 一拍；队首变老到 `LIVENESS_TIMEOUT`
        // 的那一拍判定超时。外层上限留足收尾余量，绝不能退化成「等 WAIT 超时」。
        let end = tokio::time::timeout(LIVENESS_TIMEOUT + Duration::from_secs(3), task)
            .await
            .expect("心跳超时后应结束会话，而不是永久冻结")
            .expect("任务不应 panic")
            .expect("心跳超时属于正常收尾（不是 IO 错误）");
        assert_eq!(end.reason, "对端心跳超时（链路可能已中断）");
        assert!(
            !end.deliberate,
            "心跳超时是链路故障，deliberate 必须为 false，否则不会触发自动重连"
        );
        assert_eq!(
            sink.closed.lock().unwrap().as_deref(),
            Some("对端心跳超时（链路可能已中断）"),
            "on_closed 也应收到同一原因"
        );
        peer.abort();
    }

    /// 8. 外部输入缓冲的整批事件按入队顺序写出，且连续鼠标移动只发最后一条。
    ///
    /// 这是「输入不丢 + 合并」的接线锁：只测 `InputBuffer` 的纯逻辑不够，还要证明会话循环
    /// 真的用 `drain()` 的返回值、按顺序写进 `SessionMessage::Input`。
    #[tokio::test]
    async fn buffered_input_is_written_in_order_and_merged() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
        let (mut peer_reader, mut peer_writer) =
            controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;

        // 被控端：应答心跳，并把收到的输入事件按线上顺序转发出来。
        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel::<InputEvent>();
        let peer = tokio::spawn(async move {
            while let Some(Ok(frame)) = peer_reader.next().await {
                match frame.message {
                    SessionMessage::Heartbeat { .. } => {
                        if peer_writer
                            .send(SessionFrame::control(SessionMessage::HeartbeatAck {
                                t2_us: 1,
                                t3_us: 2,
                            }))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    SessionMessage::Input(event) => {
                        if seen_tx.send(event).is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        });

        let input = Arc::new(InputBuffer::new());
        // 连续两条移动合并成最后一条；抬起事件必须原样排队。
        input.push(InputEvent::MouseMove {
            x: 1,
            y: 0,
            display: 0,
        });
        input.push(InputEvent::MouseMove {
            x: 2,
            y: 0,
            display: 0,
        });
        let key_up = InputEvent::Key(KeyEvent {
            code: 13,
            pressed: false,
            text: None,
            modifiers: 0,
        });
        input.push(key_up.clone());

        let sink = Arc::new(FakeSink::default());
        let (_cmd_tx, cmd_rx) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_controller_with_input(
            Box::new(a),
            config("sess-1", "TOK"),
            plan,
            cmd_rx,
            Arc::clone(&input),
            transfer_hub().0,
            sink,
            cancel.clone(),
        ));

        let first = tokio::time::timeout(WAIT, seen_rx.recv())
            .await
            .expect("首个输入事件应及时写出")
            .expect("输入转发通道不应关闭");
        let second = tokio::time::timeout(WAIT, seen_rx.recv())
            .await
            .expect("抬起事件应及时写出")
            .expect("输入转发通道不应关闭");
        assert_eq!(
            first,
            InputEvent::MouseMove {
                x: 2,
                y: 0,
                display: 0
            },
            "连续移动应只发最后一条"
        );
        assert_eq!(second, key_up, "抬起事件必须原样送达且排在移动之后");

        cancel.cancel();
        let _ = tokio::time::timeout(WAIT, task).await;
        peer.abort();
    }

    /// 5. 取消与命令发送端**同时**失效时，必须判定为「用户中断」，而不是「命令通道已关闭」。
    ///
    /// 这正是 `abort_active` 的真实时序：`conclude_session` 背靠背地 fire 取消、drop `cmd_tx`，
    /// 本循环下一次轮询时两个分支同时就绪。没有 `biased` 时随机轮询会有一半概率走
    /// `recv() == None` 分支，把一次「用户主动挂断」记成 `deliberate: false`——本端随即会去
    /// **自动重连用户刚刚亲手结束的会话**，发给对端的 `Bye.reason` 也跟着变成错的。
    ///
    /// 两个信号在测试任务里同步 fire（中间不让出执行权），故任务被轮询时二者必然同时就绪；
    /// 单轮的「漏判」概率约 1/2，重复 [`RACE_ROUNDS`] 次把漏网概率压到可忽略——真按随机轮询
    /// 跑的实现在这里必然失败。等待首个心跳（起点取 `now`，首个 tick 立即到期）作为「已进入
    /// 主循环」的确定信号，比 sleep 一个猜出来的时长可靠。
    #[tokio::test]
    async fn cancel_wins_over_closed_command_channel() {
        for round in 0..RACE_ROUNDS {
            let (a, b) = tokio::io::duplex(64 * 1024);
            let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
            let (mut peer_reader, _peer_writer) =
                controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;

            // 被控端只观察首个心跳并继续排空（让收尾的 `Bye` 能落地）。
            let ready = Arc::new(Notify::new());
            let peer_ready = ready.clone();
            tokio::spawn(async move {
                while let Some(Ok(frame)) = peer_reader.next().await {
                    if matches!(frame.message, SessionMessage::Heartbeat { .. }) {
                        peer_ready.notify_one();
                    }
                }
            });

            let sink = Arc::new(FakeSink::default());
            let (cmd_tx, cmd_rx) = mpsc::channel::<ControllerCommand>(4);
            let cancel = CancellationToken::new();
            let task = controller_task(Box::new(a), plan, cmd_rx, sink.clone(), cancel.clone());

            tokio::time::timeout(WAIT, ready.notified())
                .await
                .expect("会话应进入主循环并发出首个心跳");

            // 同步 fire：轮询时取消与命令通道关闭同时就绪。
            cancel.cancel();
            drop(cmd_tx);

            let end = tokio::time::timeout(WAIT, task)
                .await
                .expect("取消后循环必须退出")
                .expect("任务不应 panic")
                .expect("取消属正常收尾");
            assert_eq!(
                end.reason, "用户中断",
                "第 {round} 轮：取消应压过命令通道关闭"
            );
            assert!(
                end.deliberate,
                "第 {round} 轮：用户主动中断必须是 deliberate，否则会触发自动重连"
            );
            assert_eq!(
                sink.closed.lock().unwrap().as_deref(),
                Some("用户中断"),
                "第 {round} 轮：on_closed 的原因也应与之一致"
            );
        }
    }

    /// 声明支持 HEVC 4:4:4 的假解码器工厂（只用于验证 offer 判定）。
    #[derive(Debug)]
    struct Claim444DecoderFactory;

    impl VideoDecoderFactory for Claim444DecoderFactory {
        fn codec(&self) -> CodecId {
            CodecId::H265
        }

        fn create(&self) -> RemoteResult<Box<dyn VideoDecoderApi>> {
            Err(RemoteError::Platform("仅用于能力判定测试".to_owned()))
        }

        fn supports_h265_444(&self) -> bool {
            true
        }
    }

    /// `CodecOffer.h265_444` 必须同时满足「H.265 偏好打开」与「解码器工厂声明支持 4:4:4」。
    #[test]
    fn h265_444_offer_requires_preference_and_factory_capability() {
        let capable: Arc<dyn VideoDecoderFactory> = Arc::new(Claim444DecoderFactory);
        let plain: Arc<dyn VideoDecoderFactory> = vp9_decoder_factory();
        assert!(offer_h265_444(true, Some(&capable)));
        assert!(
            !offer_h265_444(false, Some(&capable)),
            "偏好关闭时不得声明 HEVC 4:4:4"
        );
        assert!(
            !offer_h265_444(true, Some(&plain)),
            "默认工厂不支持 4:4:4（trait 默认值必须为 false）"
        );
        assert!(!offer_h265_444(true, None), "没有解码器工厂时不得声明");
    }

    /// 假解码器记录到的生命周期调用（按发生顺序）。
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum DecoderCall {
        /// `configure(width, height)`。
        Configure(u32, u32),
        /// `decode(..)`。
        Decode,
    }

    /// 记录创建次数与生命周期调用的假解码器工厂。
    #[derive(Debug)]
    struct RecordingDecoderFactory {
        codec: CodecId,
        created: Arc<std::sync::atomic::AtomicUsize>,
        calls: Arc<Mutex<Vec<DecoderCall>>>,
    }

    impl VideoDecoderFactory for RecordingDecoderFactory {
        fn codec(&self) -> CodecId {
            self.codec
        }

        fn create(&self) -> RemoteResult<Box<dyn VideoDecoderApi>> {
            self.created.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(RecordingDecoder {
                calls: Arc::clone(&self.calls),
            }))
        }
    }

    /// 假解码器：记录 `configure` / `decode` 顺序，固定返回一帧 2×2。
    struct RecordingDecoder {
        calls: Arc<Mutex<Vec<DecoderCall>>>,
    }

    impl VideoDecoderApi for RecordingDecoder {
        fn configure(&mut self, width: u32, height: u32) -> RemoteResult<()> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(DecoderCall::Configure(width, height));
            Ok(())
        }

        fn decode(
            &mut self,
            _data: &[u8],
        ) -> RemoteResult<Option<crate::video::DecodedVideoFrame>> {
            self.calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(DecoderCall::Decode);
            Ok(Some(crate::video::DecodedVideoFrame {
                width: 2,
                height: 2,
                rgba: vec![0u8; 2 * 2 * 4],
                nv12: None,
            }))
        }
    }

    /// 记录收到帧数的假上报目标。
    #[derive(Default)]
    struct CountingSink {
        frames: std::sync::atomic::AtomicUsize,
    }

    impl FrameSink for CountingSink {
        fn on_displays(&self, _displays: Vec<DisplayInfo>) {}
        fn on_frame(&self, _frame: DecodedFrame) {
            self.frames.fetch_add(1, Ordering::SeqCst);
        }
        fn on_closed(&self, _reason: String) {}
    }

    /// **协商不变量**：`CodecSelect{H264}` 必须让解码任务改用注入的 H.264 工厂建解码器。
    ///
    /// 破坏它会怎样：控制器仍然建 VP9 解码器，H.264 字节流每帧解码失败 → 无限请求关键帧，
    /// 画面永远黑屏。这里用记录创建次数的假工厂做机械断言。
    #[tokio::test]
    async fn codec_select_uses_injected_h264_decoder_factory() {
        let queue = Arc::new(DecodeQueue::new());
        let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<DecodeNotice>();
        let sink = Arc::new(CountingSink::default());
        let cancel = CancellationToken::new();
        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
            codec: CodecId::H264,
            created: Arc::clone(&created),
            calls: Arc::clone(&calls),
        });
        let task = tokio::spawn(decode_loop(
            Arc::clone(&queue),
            notice_tx,
            sink.clone(),
            cancel.clone(),
            Arc::new(DecodeShared::new()),
            Some(factory),
            None,
            SessionStatsReporter::noop(),
        ));

        queue.push(DecodeJob::SelectCodec(CodecId::H264));
        queue.push(DecodeJob::Packet {
            display: 0,
            seq: 1,
            codec: CodecId::H264,
            flags: VIDEO_FLAG_KEYFRAME,
            width: 2,
            height: 2,
            data: vec![1, 2, 3],
            capture_ts_us: 0,
            recv_us: 0,
        });

        // 等解码任务真的建了解码器并投出一帧。
        let decoded = tokio::time::timeout(WAIT, async {
            for _ in 0..200 {
                if sink.frames.load(Ordering::SeqCst) >= 1 {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            false
        })
        .await
        .expect("解码任务应及时出帧");
        assert!(decoded, "应收到解码帧");
        assert_eq!(
            created.load(Ordering::SeqCst),
            1,
            "H.264 选择必须由注入的工厂创建解码器（且只建一次）"
        );
        assert_eq!(
            calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_slice(),
            &[DecoderCall::Configure(2, 2), DecoderCall::Decode],
            "首个包必须先 configure 编码尺寸再 decode"
        );

        cancel.cancel();
        let _ = tokio::time::timeout(WAIT, task).await;
    }

    /// **协商不变量（H.265）**：`CodecSelect{H265}` 必须让解码任务改用注入的 H.265 工厂。
    ///
    /// 与 H.264 用例同构：破坏它会用 VP9 解码器去解 HEVC 码流，画面永远黑屏。这里用
    /// 记录创建次数的假工厂做机械断言，并确认它**没有**误用 H.264 工厂。
    #[tokio::test]
    async fn codec_select_uses_injected_h265_decoder_factory() {
        let queue = Arc::new(DecodeQueue::new());
        let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<DecodeNotice>();
        let sink = Arc::new(CountingSink::default());
        let cancel = CancellationToken::new();
        let h265_created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h264_created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let h265_factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
            codec: CodecId::H265,
            created: Arc::clone(&h265_created),
            calls: Arc::clone(&calls),
        });
        let h264_factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
            codec: CodecId::H264,
            created: Arc::clone(&h264_created),
            calls: Arc::clone(&calls),
        });
        let task = tokio::spawn(decode_loop(
            Arc::clone(&queue),
            notice_tx,
            sink.clone(),
            cancel.clone(),
            Arc::new(DecodeShared::new()),
            Some(h264_factory),
            Some(h265_factory),
            SessionStatsReporter::noop(),
        ));

        queue.push(DecodeJob::SelectCodec(CodecId::H265));
        queue.push(DecodeJob::Packet {
            display: 0,
            seq: 1,
            codec: CodecId::H265,
            flags: VIDEO_FLAG_KEYFRAME,
            width: 2,
            height: 2,
            data: vec![1, 2, 3],
            capture_ts_us: 0,
            recv_us: 0,
        });

        let decoded = tokio::time::timeout(WAIT, async {
            for _ in 0..200 {
                if sink.frames.load(Ordering::SeqCst) >= 1 {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            false
        })
        .await
        .expect("解码任务应及时出帧");
        assert!(decoded, "应收到解码帧");
        assert_eq!(
            h265_created.load(Ordering::SeqCst),
            1,
            "H.265 选择必须由注入的 H.265 工厂创建解码器（且只建一次）"
        );
        assert_eq!(
            h264_created.load(Ordering::SeqCst),
            0,
            "选择 H.265 时不得创建 H.264 解码器"
        );

        cancel.cancel();
        let _ = tokio::time::timeout(WAIT, task).await;
    }

    /// **解码器生命周期**：首个包先 `configure` 再 `decode`；尺寸不变不重复 configure；
    /// 尺寸变化再次 configure。
    ///
    /// 这是 H.264 硬件解码器的硬需求：MFT 必须在建/重建时知道 `MF_MT_FRAME_SIZE`，而尺寸只
    /// 存在于 `VideoPacket` 里（`ScreenConfig` 不经过解码队列）。VP9 用默认空实现，不受影响。
    #[tokio::test]
    async fn decoder_configure_runs_on_first_packet_and_on_size_change_only() {
        let queue = Arc::new(DecodeQueue::new());
        let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<DecodeNotice>();
        let sink = Arc::new(CountingSink::default());
        let cancel = CancellationToken::new();
        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
            codec: CodecId::H264,
            created: Arc::clone(&created),
            calls: Arc::clone(&calls),
        });
        let task = tokio::spawn(decode_loop(
            Arc::clone(&queue),
            notice_tx,
            sink.clone(),
            cancel.clone(),
            Arc::new(DecodeShared::new()),
            Some(factory),
            None,
            SessionStatsReporter::noop(),
        ));

        queue.push(DecodeJob::SelectCodec(CodecId::H264));

        let packet = |seq: u64, flags: u8, width: u32, height: u32| DecodeJob::Packet {
            display: 0,
            seq,
            codec: CodecId::H264,
            flags,
            width,
            height,
            data: vec![1, 2, 3],
            capture_ts_us: 0,
            recv_us: 0,
        };
        // 首包（关键帧）→ configure + decode。
        queue.push(packet(1, VIDEO_FLAG_KEYFRAME, 64, 48));
        // 同尺寸 → 只 decode，不重复 configure。
        queue.push(packet(2, 0, 64, 48));
        // 尺寸变化（关键帧）→ 再次 configure + decode。
        queue.push(packet(3, VIDEO_FLAG_KEYFRAME, 96, 64));

        let decoded = tokio::time::timeout(WAIT, async {
            for _ in 0..200 {
                if sink.frames.load(Ordering::SeqCst) >= 3 {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            false
        })
        .await
        .expect("解码任务应及时出帧");
        assert!(decoded, "应收到 3 帧");

        assert_eq!(
            calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_slice(),
            &[
                DecoderCall::Configure(64, 48),
                DecoderCall::Decode,
                DecoderCall::Decode,
                DecoderCall::Configure(96, 64),
                DecoderCall::Decode,
            ],
            "首个包先 configure；同尺寸不重复；尺寸变化再 configure"
        );
        assert_eq!(created.load(Ordering::SeqCst), 1, "尺寸变化不应重建解码器");

        cancel.cancel();
        let _ = tokio::time::timeout(WAIT, task).await;
    }

    // ── 协议 v5 脏矩形补丁（控制器侧）────────────────────────────────

    /// 上报目标看到的事件（顺序即 [`FrameSink`] 的调用顺序）。
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum PatchEvent {
        /// 一帧全帧。
        Frame,
        /// 一批补丁。
        Patch(DecodedPatch),
    }

    /// 记录全帧/补丁及其**调用顺序**的假上报目标。
    #[derive(Default)]
    struct PatchSink {
        frames: std::sync::atomic::AtomicUsize,
        events: Mutex<Vec<PatchEvent>>,
    }

    impl FrameSink for PatchSink {
        fn on_displays(&self, _displays: Vec<DisplayInfo>) {}
        fn on_frame(&self, _frame: DecodedFrame) {
            self.frames.fetch_add(1, Ordering::SeqCst);
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(PatchEvent::Frame);
        }
        fn on_patch(&self, patch: DecodedPatch) {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(PatchEvent::Patch(patch));
        }
        fn on_closed(&self, _reason: String) {}
    }

    impl PatchSink {
        fn frames(&self) -> usize {
            self.frames.load(Ordering::SeqCst)
        }

        /// 已上屏的补丁批（按到达顺序）。
        fn patches(&self) -> Vec<DecodedPatch> {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter_map(|event| match event {
                    PatchEvent::Patch(patch) => Some(patch.clone()),
                    PatchEvent::Frame => None,
                })
                .collect()
        }

        /// 取走最早一批尚未取走的补丁。
        fn take_next_patch(&self) -> Option<DecodedPatch> {
            let mut guard = self
                .events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let index = guard
                .iter()
                .position(|event| matches!(event, PatchEvent::Patch(_)))?;
            match guard.remove(index) {
                PatchEvent::Patch(patch) => Some(patch),
                PatchEvent::Frame => None,
            }
        }
    }

    /// 解码任务测试装置：H.264 假工厂 + 记录型 sink + 通知接收端。
    struct DecodeHarness {
        queue: Arc<DecodeQueue>,
        notices: mpsc::UnboundedReceiver<DecodeNotice>,
        sink: Arc<PatchSink>,
        created: Arc<std::sync::atomic::AtomicUsize>,
        cancel: CancellationToken,
        task: tokio::task::JoinHandle<()>,
    }

    impl DecodeHarness {
        fn spawn() -> Self {
            let queue = Arc::new(DecodeQueue::new());
            let (notice_tx, notices) = mpsc::unbounded_channel::<DecodeNotice>();
            let sink = Arc::new(PatchSink::default());
            let cancel = CancellationToken::new();
            let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
                codec: CodecId::H264,
                created: Arc::clone(&created),
                calls: Arc::new(Mutex::new(Vec::new())),
            });
            let task = tokio::spawn(decode_loop(
                Arc::clone(&queue),
                notice_tx,
                sink.clone(),
                cancel.clone(),
                Arc::new(DecodeShared::new()),
                Some(factory),
                None,
                SessionStatsReporter::noop(),
            ));
            Self {
                queue,
                notices,
                sink,
                created,
                cancel,
                task,
            }
        }

        /// 走完「选 codec → 首帧关键帧」，让解码任务进入可应用补丁的状态。
        async fn prime(&self, width: u32, height: u32) {
            self.queue.push(DecodeJob::SelectCodec(CodecId::H264));
            self.queue.push(DecodeJob::Packet {
                display: 0,
                seq: 1,
                codec: CodecId::H264,
                flags: VIDEO_FLAG_KEYFRAME,
                width,
                height,
                data: vec![1, 2, 3],
                capture_ts_us: 0,
                recv_us: 0,
            });
            let decoded = tokio::time::timeout(WAIT, async {
                for _ in 0..200 {
                    if self.sink.frames() >= 1 {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                false
            })
            .await
            .expect("解码任务应及时出帧");
            assert!(decoded, "prime 应解出一个全帧");
        }

        fn region(&self, width: u32, height: u32, rects: Vec<RegionRect>) {
            self.queue.push(DecodeJob::Region {
                display: 0,
                width,
                height,
                rects,
                capture_ts_us: 0,
                recv_us: 0,
            });
        }

        /// 等一批补丁上屏（解码是异步的）。
        async fn next_patch(&self) -> DecodedPatch {
            tokio::time::timeout(WAIT, async {
                loop {
                    if let Some(patch) = self.sink.take_next_patch() {
                        return patch;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("应收到补丁批")
        }

        /// 等解码任务报告「参考链断了」；返回 `(显示器, 原因)`。
        async fn expect_keyframe(&mut self) -> (u32, KeyframeReason) {
            loop {
                match tokio::time::timeout(WAIT, self.notices.recv())
                    .await
                    .expect("补丁被丢弃时必须报告断链")
                    .expect("通知通道不应关闭")
                {
                    DecodeNotice::Broken { display, reason } => return (display, reason),
                    // 只要解码成功就会有一条 `Satisfied`，跳过它继续等断链通知。
                    DecodeNotice::Satisfied => {}
                }
            }
        }
    }

    impl Drop for DecodeHarness {
        fn drop(&mut self) {
            self.cancel.cancel();
            self.task.abort();
        }
    }

    /// 断言通知通道里没有「参考链断了」（`Satisfied` 忽略不计）。
    fn assert_no_break(notices: &mut mpsc::UnboundedReceiver<DecodeNotice>) {
        while let Ok(notice) = notices.try_recv() {
            assert!(
                !matches!(notice, DecodeNotice::Broken { .. }),
                "不应报告断链，实得 {notice:?}"
            );
        }
    }

    /// **解压正确性**：zstd 矩形与原始矩形都要原样变成 [`ScreenPatch`] 交给 sink。
    #[tokio::test]
    async fn region_update_delivers_zstd_and_raw_rects() {
        let mut harness = DecodeHarness::spawn();
        harness.prime(8, 8).await;

        let zstd_nv12 = vec![0x11_u8; 4 * 4 * 3 / 2];
        let zstd_data = zstd::bulk::compress(&zstd_nv12, 1).expect("压缩应成功");
        let raw_nv12 = vec![0x22_u8; 2 * 2 * 3 / 2];
        harness.region(
            8,
            8,
            vec![
                RegionRect {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 4,
                    flags: REGION_FLAG_ZSTD,
                    data: zstd_data,
                },
                RegionRect {
                    x: 4,
                    y: 4,
                    width: 2,
                    height: 2,
                    flags: 0,
                    data: raw_nv12.clone(),
                },
            ],
        );

        let patch = harness.next_patch().await;
        assert_eq!(patch.display, 0);
        assert_eq!((patch.width, patch.height), (8, 8));
        assert_eq!(
            patch.rects,
            vec![
                ScreenPatch {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 4,
                    nv12: zstd_nv12,
                },
                ScreenPatch {
                    x: 4,
                    y: 4,
                    width: 2,
                    height: 2,
                    nv12: raw_nv12,
                },
            ],
            "两种 flags 都应解成同一份紧包 NV12"
        );
        assert_no_break(&mut harness.notices);
    }

    /// **基底不存在**：首个全帧之前到达的补丁没有可应用的目标，必须丢弃并请求关键帧。
    #[tokio::test]
    async fn region_update_before_any_video_packet_drops_and_requests_keyframe() {
        let mut harness = DecodeHarness::spawn();
        // 只选 codec、不投视频包：`configured_dims` 仍为空。
        harness.queue.push(DecodeJob::SelectCodec(CodecId::H264));
        harness.region(
            8,
            8,
            vec![RegionRect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
                flags: 0,
                data: vec![0_u8; 6],
            }],
        );

        assert_eq!(
            harness.expect_keyframe().await,
            (0, KeyframeReason::DecodeError)
        );
        assert!(
            harness.sink.patches().is_empty(),
            "没有全帧基底时补丁不得上屏"
        );
    }

    /// 起一个已 prime 的解码任务，投一批非法补丁，断言「丢弃 + 请求关键帧 + 零上屏」。
    async fn assert_bad_region_requests_keyframe(rect: RegionRect) {
        let mut harness = DecodeHarness::spawn();
        harness.prime(8, 8).await;
        harness.region(8, 8, vec![rect]);
        assert_eq!(
            harness.expect_keyframe().await,
            (0, KeyframeReason::DecodeError)
        );
        assert!(harness.sink.patches().is_empty(), "非法补丁不得上屏");
    }

    /// **载荷损坏/长度不符**：解压失败与原始长度错误都必须整批丢弃并请求关键帧。
    #[tokio::test]
    async fn corrupt_or_mismatched_region_payload_requests_keyframe() {
        // 不是合法 zstd 帧（魔数都不对）。
        assert_bad_region_requests_keyframe(RegionRect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            flags: REGION_FLAG_ZSTD,
            data: vec![0xFF, 0x00, 0x13],
        })
        .await;
        // 未压缩但长度不等于 2*2*3/2 = 6。
        assert_bad_region_requests_keyframe(RegionRect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            flags: 0,
            data: vec![0_u8; 5],
        })
        .await;
    }

    /// **几何非法**：奇数坐标/奇数尺寸/越界都必须拒绝（否则 UV 会错位或写出缓冲）。
    #[tokio::test]
    async fn invalid_region_geometry_requests_keyframe() {
        // 奇数 X。
        assert_bad_region_requests_keyframe(RegionRect {
            x: 1,
            y: 0,
            width: 2,
            height: 2,
            flags: 0,
            data: vec![0_u8; 6],
        })
        .await;
        // 奇数高度。
        assert_bad_region_requests_keyframe(RegionRect {
            x: 0,
            y: 0,
            width: 2,
            height: 3,
            flags: 0,
            data: vec![0_u8; 9],
        })
        .await;
        // 越界：x + width = 10 > 8。
        assert_bad_region_requests_keyframe(RegionRect {
            x: 6,
            y: 0,
            width: 4,
            height: 2,
            flags: 0,
            data: vec![0_u8; 12],
        })
        .await;
    }

    /// **顺序保证**：全帧先于它的补丁到达 sink（同一条解码队列 ⇒ 调用顺序即线上顺序）。
    ///
    /// 破坏它会怎样：UI 把补丁拼到一块还没建立的合成帧上（或拼到上一帧上），画面缺块。
    #[tokio::test]
    async fn patch_is_delivered_after_the_full_frame_it_builds_on() {
        let harness = DecodeHarness::spawn();
        harness.prime(8, 8).await;
        harness.region(
            8,
            8,
            vec![RegionRect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
                flags: 0,
                data: vec![7_u8; 6],
            }],
        );
        // 等补丁上屏，但**不要取走**事件——下面要检查完整顺序。
        tokio::time::timeout(WAIT, async {
            loop {
                if !harness.sink.patches().is_empty() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("应收到补丁批");

        let events = harness
            .sink
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(events.len(), 2, "一次全帧 + 一批补丁只应产生两个事件");
        assert!(
            matches!(events.first(), Some(PatchEvent::Frame)),
            "首个事件必须是全帧"
        );
        assert!(
            matches!(events.get(1), Some(PatchEvent::Patch(_))),
            "补丁必须排在它的基底全帧之后"
        );
    }

    /// 造一条视频包（内容无所谓，解码器是假的）。
    fn packet(seq: u64, keyframe: bool) -> DecodeJob {
        DecodeJob::Packet {
            display: 0,
            seq,
            codec: CodecId::H264,
            flags: if keyframe { VIDEO_FLAG_KEYFRAME } else { 0 },
            width: 2,
            height: 2,
            data: vec![1, 2, 3],
            capture_ts_us: 0,
            recv_us: 0,
        }
    }

    /// 造一批补丁。
    fn patch_batch() -> DecodeJob {
        DecodeJob::Region {
            display: 0,
            width: 2,
            height: 2,
            rects: vec![RegionRect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
                flags: 0,
                data: vec![0_u8; 6],
            }],
            capture_ts_us: 0,
            recv_us: 0,
        }
    }

    // ── W4-2 解码全部、呈现最新 / W4-3 慢解码健康兜底 ─────────────────────

    /// 记录 `on_frame`（呈现）与 `on_frame_stale`（跳过呈现的零拷贝占位帧）序号的假上报目标。
    #[derive(Default)]
    struct SeqSink {
        presented: Mutex<Vec<u64>>,
        stale: Mutex<Vec<u64>>,
    }

    impl SeqSink {
        fn presented(&self) -> Vec<u64> {
            self.presented
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }

        fn stale(&self) -> Vec<u64> {
            self.stale
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    impl FrameSink for SeqSink {
        fn on_displays(&self, _displays: Vec<DisplayInfo>) {}
        fn on_frame(&self, frame: DecodedFrame) {
            self.presented
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(frame.seq);
        }
        fn on_frame_stale(&self, frame: DecodedFrame) {
            self.stale
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(frame.seq);
        }
        fn on_closed(&self, _reason: String) {}
    }

    /// 记录全帧（带序号）/ 补丁顺序的假上报目标（验证补丁永不被呈现节流）。
    #[derive(Default)]
    struct PatchSeqSink {
        events: Mutex<Vec<PatchSeqEvent>>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum PatchSeqEvent {
        Frame(u64),
        Patch,
    }

    impl FrameSink for PatchSeqSink {
        fn on_displays(&self, _displays: Vec<DisplayInfo>) {}
        fn on_frame(&self, frame: DecodedFrame) {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(PatchSeqEvent::Frame(frame.seq));
        }
        fn on_patch(&self, _patch: DecodedPatch) {
            self.events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(PatchSeqEvent::Patch);
        }
        fn on_closed(&self, _reason: String) {}
    }

    /// 造一条带采集时间戳的视频包（W4-2 年龄陈旧 / W4-3 帧间隔估计用）。
    fn packet_at(seq: u64, keyframe: bool, capture_ts_us: u64) -> DecodeJob {
        DecodeJob::Packet {
            display: 0,
            seq,
            codec: CodecId::H264,
            flags: if keyframe { VIDEO_FLAG_KEYFRAME } else { 0 },
            width: 2,
            height: 2,
            data: vec![1, 2, 3],
            capture_ts_us,
            recv_us: 0,
        }
    }

    /// 起一个 `decode_loop`（自定义 sink + 注入 H.264 工厂），返回测试所需句柄。
    fn spawn_decode_loop<S: FrameSink>(
        sink: Arc<S>,
        factory: Arc<dyn VideoDecoderFactory>,
    ) -> (
        Arc<DecodeQueue>,
        mpsc::UnboundedReceiver<DecodeNotice>,
        Arc<DecodeShared>,
        CancellationToken,
        tokio::task::JoinHandle<()>,
    ) {
        let sink: Arc<dyn FrameSink> = sink;
        let queue = Arc::new(DecodeQueue::new());
        let (notice_tx, notices) = mpsc::unbounded_channel::<DecodeNotice>();
        let shared = Arc::new(DecodeShared::new());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(decode_loop(
            Arc::clone(&queue),
            notice_tx,
            sink,
            cancel.clone(),
            Arc::clone(&shared),
            Some(factory),
            None,
            SessionStatsReporter::noop(),
        ));
        (queue, notices, shared, cancel, task)
    }

    /// 每次 `decode` 固定耗时 `sleep` 的假解码器工厂（W4-3 慢解码用例）。
    #[derive(Debug)]
    struct TimedDecoderFactory {
        sleep: Duration,
        created: Arc<std::sync::atomic::AtomicUsize>,
        dropped: Arc<std::sync::atomic::AtomicUsize>,
        decode_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl VideoDecoderFactory for TimedDecoderFactory {
        fn codec(&self) -> CodecId {
            CodecId::H264
        }

        fn create(&self) -> RemoteResult<Box<dyn VideoDecoderApi>> {
            self.created.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(TimedDecoder {
                sleep: self.sleep,
                dropped: Arc::clone(&self.dropped),
                decode_calls: Arc::clone(&self.decode_calls),
            }))
        }
    }

    /// 固定耗时、丢弃时递增计数的假解码器。
    #[derive(Debug)]
    struct TimedDecoder {
        sleep: Duration,
        dropped: Arc<std::sync::atomic::AtomicUsize>,
        decode_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Drop for TimedDecoder {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl VideoDecoderApi for TimedDecoder {
        fn decode(
            &mut self,
            _data: &[u8],
        ) -> RemoteResult<Option<crate::video::DecodedVideoFrame>> {
            self.decode_calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(self.sleep);
            Ok(Some(crate::video::DecodedVideoFrame {
                width: 2,
                height: 2,
                rgba: vec![0_u8; 2 * 2 * 4],
                nv12: None,
            }))
        }
    }

    /// **W4-2 纯状态机**：连续积压时每 ≤4 帧呈现一次（不冻结、不逐帧慢放）；
    /// 追平后的最新帧立即呈现；IDR、补丁基底帧始终呈现并清零计数；`reset` 清连续计数。
    #[test]
    fn present_throttle_presents_at_least_once_per_four_stale_frames() {
        let ctx = |keyframe: bool, stale: bool, patch_pending: bool| PresentContext {
            keyframe,
            stale,
            patch_pending,
        };
        // 连续 20 帧积压：跳过 3 帧 → 第 4 帧强制呈现（呈现间隔 ≤ 4 帧）。
        let mut throttle = PresentThrottle::new();
        let outcomes: Vec<PresentOutcome> = (0..20)
            .map(|_| throttle.decide(ctx(false, true, false)))
            .collect();
        let mut skipped_run = 0_u32;
        for (index, outcome) in outcomes.iter().enumerate() {
            match outcome {
                PresentOutcome::Skipped => {
                    skipped_run += 1;
                    assert!(
                        skipped_run < STALE_PRESENT_EVERY,
                        "呈现间隔不得超过 {STALE_PRESENT_EVERY} 帧（index={index}）"
                    );
                }
                PresentOutcome::ForcedStale => {
                    skipped_run = 0;
                    assert_eq!(index % 4, 3, "第 {} 帧应到期强制呈现", index + 1);
                }
                PresentOutcome::Fresh => panic!("积压的普通帧不应判为 Fresh"),
            }
        }

        // 按年龄陈旧与按积压陈旧同款节流；追平的下一帧（不陈旧）立即呈现并清零计数。
        let mut throttle = PresentThrottle::new();
        for _ in 0..3 {
            assert_eq!(
                throttle.decide(ctx(false, true, false)),
                PresentOutcome::Skipped
            );
        }
        assert_eq!(
            throttle.decide(ctx(false, false, false)),
            PresentOutcome::Fresh
        );
        // 清零后再来 3 帧陈旧才到期强制呈现（不是从旧计数继续）。
        for _ in 0..3 {
            assert_eq!(
                throttle.decide(ctx(false, true, false)),
                PresentOutcome::Skipped
            );
        }
        assert_eq!(
            throttle.decide(ctx(false, true, false)),
            PresentOutcome::ForcedStale
        );

        // IDR 始终呈现（即使积压/老化），并清零连续计数。
        let mut throttle = PresentThrottle::new();
        assert_eq!(
            throttle.decide(ctx(false, true, false)),
            PresentOutcome::Skipped
        );
        assert_eq!(
            throttle.decide(ctx(true, true, false)),
            PresentOutcome::Fresh
        );
        assert_eq!(
            throttle.decide(ctx(false, true, false)),
            PresentOutcome::Skipped
        );

        // 补丁基底帧始终呈现（补丁本身不经过节流）。
        let mut throttle = PresentThrottle::new();
        assert_eq!(
            throttle.decide(ctx(false, true, true)),
            PresentOutcome::Fresh
        );

        // reset（Reset / codec 切换 / 慢解码重建）清连续计数。
        let mut throttle = PresentThrottle::new();
        for _ in 0..2 {
            assert_eq!(
                throttle.decide(ctx(false, true, false)),
                PresentOutcome::Skipped
            );
        }
        throttle.reset();
        for _ in 0..3 {
            assert_eq!(
                throttle.decide(ctx(false, true, false)),
                PresentOutcome::Skipped
            );
        }
        assert_eq!(
            throttle.decide(ctx(false, true, false)),
            PresentOutcome::ForcedStale
        );
    }

    /// **W4-2 年龄陈旧**：只用同一被控端 `capture_ts_us` 时钟比较；缺少时间戳不参与判定；
    /// 阈值边界为严格大于 [`STALE_AGE_US`]。
    #[test]
    fn present_context_age_uses_only_remote_capture_clock() {
        let view = |latest_capture_ts_us| PendingView {
            backlogged: false,
            patch_pending: false,
            latest_capture_ts_us,
        };
        assert!(!PresentContext::for_frame(false, 1_000_000, view(1_000_000 + STALE_AGE_US)).stale);
        assert!(
            PresentContext::for_frame(false, 1_000_000, view(1_000_000 + STALE_AGE_US + 1)).stale
        );
        // 时间戳缺失（0）不参与年龄判定。
        assert!(!PresentContext::for_frame(false, 0, view(1_000_000)).stale);
        assert!(!PresentContext::for_frame(false, 1_000_000, view(0)).stale);
        // 最新时间戳不晚于本帧（乱序/时钟重置）不算陈旧。
        assert!(!PresentContext::for_frame(false, 2_000_000, view(1_000_000)).stale);
    }

    /// **W4-3 不误触发**：正常 60 fps 解码（10–14 ms/帧）即使时间戳缺失走兜底帧间隔也绝不
    /// 触发重建。
    #[test]
    fn slow_decode_watch_ignores_normal_60fps_decode() {
        let mut watch = SlowDecodeWatch::default();
        watch.on_new_decoder();
        let mut ts = 1_000_000_u64;
        // 关键帧即使偏慢也不算（并且不消耗预热）。
        assert!(!watch.observe(18_000, ts, true, 0));
        for index in 0..64_u64 {
            ts += 16_667;
            let dec_us = 10_000 + (index % 5) * 1_000; // 10–14 ms/帧
            assert!(
                !watch.observe(dec_us, ts, false, 1_000 + index * 16_667),
                "正常 60 fps 解码（10–14 ms/帧）不得触发慢解码重建（第 {index} 帧）"
            );
        }
        // 帧间隔缺失（capture_ts_us == 0）按 30 fps 兜底（阈值 66.7 ms），同样不触发。
        let mut watch = SlowDecodeWatch::default();
        watch.on_new_decoder();
        for index in 0..32_u64 {
            assert!(!watch.observe(14_000, 0, index == 0, 1_000 + index * 33_333));
        }
    }

    /// **W4-3 触发与限频**：连续 6 帧慢（> 2×帧间隔）才触发；关键帧与预热帧不计；单帧
    /// >500 ms 立即触发；触发后 10 s 冷却内不重复触发，冷却到期仍慢才再触发。
    #[test]
    fn slow_decode_watch_triggers_on_streak_spike_and_is_rate_limited() {
        let mut watch = SlowDecodeWatch::default();
        watch.on_new_decoder();
        let mut ts = 0_u64;
        // 关键帧不计数（即使单帧 800 ms）。
        assert!(!watch.observe(800_000, 0, true, 0));
        // 预热 2 帧（慢也不计）。
        for _ in 0..2 {
            ts += 16_667;
            assert!(!watch.observe(50_000, ts, false, 100_000));
        }
        // 连续 5 帧慢不触发，第 6 帧触发。
        for index in 0..5_u64 {
            ts += 16_667;
            assert!(
                !watch.observe(50_000, ts, false, 100_000 + index),
                "连续慢解码未达阈值不应触发"
            );
        }
        ts += 16_667;
        assert!(watch.observe(50_000, ts, false, 100_000));
        // 触发后预热 2 帧不算；冷却期内即便再连续 6 帧慢也不重复触发。
        for _ in 0..2 {
            ts += 16_667;
            assert!(!watch.observe(50_000, ts, false, 200_000));
        }
        for index in 0..6_u64 {
            ts += 16_667;
            assert!(
                !watch.observe(50_000, ts, false, 200_000 + index),
                "冷却期内不得重复触发重建"
            );
        }
        // 冷却到期（≥10 s）且仍然连续慢 → 再触发一次。
        ts += 16_667;
        assert!(watch.observe(50_000, ts, false, 100_000 + SLOW_DECODE_REBUILD_COOLDOWN_US));

        // 单帧 >500 ms 立即触发；恰好 500 ms 只算一帧慢（不触发）。
        let mut watch = SlowDecodeWatch::default();
        watch.on_new_decoder();
        let mut ts = 0_u64;
        for _ in 0..SLOW_DECODE_WARMUP_FRAMES {
            ts += 16_667;
            assert!(!watch.observe(10_000, ts, false, 1_000));
        }
        ts += 16_667;
        assert!(
            !watch.observe(SLOW_DECODE_SPIKE_US, ts, false, 1_000),
            "恰好 500 ms 不算 spike（阈值是严格大于）"
        );
        ts += 16_667;
        assert!(
            watch.observe(SLOW_DECODE_SPIKE_US + 1, ts, false, 1_000),
            "单帧 >500 ms 应立即触发重建"
        );
    }

    /// **W4-2 集成（积压）**：一次性入队 20 帧（1 张 IDR + 19 张 P）后关闭队列。解码任务
    /// 必须**逐帧解完**（参考链不断），呈现侧跳过陈旧帧但每 ≤4 帧呈现一次；IDR 始终呈现；
    /// 队列排空后的最新帧立即呈现。
    #[tokio::test]
    async fn backlog_decodes_every_frame_but_presents_latest_with_pacing() {
        let sink = Arc::new(SeqSink::default());
        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
            codec: CodecId::H264,
            created: Arc::clone(&created),
            calls: Arc::clone(&calls),
        });
        let (queue, _notices, shared, cancel, task) = spawn_decode_loop(Arc::clone(&sink), factory);

        queue.push(DecodeJob::SelectCodec(CodecId::H264));
        queue.push(packet(1, true));
        for seq in 2..=20 {
            queue.push(packet(seq, false));
        }
        // 关闭队列：解码任务把已入队的 20 帧全部解完后自行退出（确定性等待，不用轮询）。
        queue.close();
        tokio::time::timeout(WAIT, task)
            .await
            .expect("解码任务应排空并退出")
            .expect("解码任务不应 panic");

        // 参考链完整：每一帧都真的解码了（1 次 configure + 20 次 decode）。
        let calls = calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(calls.first(), Some(&DecoderCall::Configure(2, 2)));
        assert_eq!(
            calls
                .iter()
                .filter(|call| matches!(call, DecoderCall::Decode))
                .count(),
            20,
            "积压帧必须逐帧解码以维持参考链（不能跳过解码）"
        );
        assert_eq!(created.load(Ordering::SeqCst), 1, "不应重建解码器");
        assert!(
            sink.stale().is_empty(),
            "普通 CPU 帧被跳过时不应调用 on_frame_stale"
        );

        let presented = sink.presented();
        assert_eq!(
            presented,
            vec![1, 5, 9, 13, 17, 19, 20],
            "IDR 始终呈现；积压中每 4 帧强制呈现一次；队列排空后的最新帧立即呈现"
        );
        for pair in presented.windows(2) {
            assert!(
                pair[1] - pair[0] <= u64::from(STALE_PRESENT_EVERY),
                "任意两次呈现的间隔不得超过 {STALE_PRESENT_EVERY} 帧：{pair:?}"
            );
        }
        assert_eq!(
            shared.decoded_frames.load(Ordering::Relaxed),
            7,
            "decoded_frames 只统计真正呈现的帧"
        );
        assert_eq!(shared.stale_skipped.load(Ordering::Relaxed), 13);
        assert_eq!(shared.stale_presented.load(Ordering::Relaxed), 5);
        cancel.cancel();
    }

    /// **W4-2 集成（积压中的 IDR）**：积压队列中间的 keyframe（seq 10）必须始终呈现，
    /// 不被陈旧节流跳过。
    #[tokio::test]
    async fn backlogged_keyframe_is_always_presented() {
        let sink = Arc::new(SeqSink::default());
        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
            codec: CodecId::H264,
            created: Arc::clone(&created),
            calls: Arc::clone(&calls),
        });
        let (queue, _notices, _shared, cancel, task) =
            spawn_decode_loop(Arc::clone(&sink), factory);

        queue.push(DecodeJob::SelectCodec(CodecId::H264));
        queue.push(packet(1, true));
        for seq in 2..=20 {
            queue.push(packet(seq, seq == 10));
        }
        queue.close();
        tokio::time::timeout(WAIT, task)
            .await
            .expect("解码任务应排空并退出")
            .expect("解码任务不应 panic");

        assert_eq!(
            calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter(|call| matches!(call, DecoderCall::Decode))
                .count(),
            20,
            "中间 IDR 不改变「每帧都解码」"
        );
        let presented = sink.presented();
        assert!(
            presented.contains(&10),
            "积压中的 IDR 必须始终呈现：{presented:?}"
        );
        assert_eq!(presented, vec![1, 5, 9, 10, 14, 18, 19, 20]);
        cancel.cancel();
    }

    /// **W4-2 集成（补丁）**：补丁永不被呈现节流跳过；紧邻补丁之前的基底整帧（P6）即使在
    /// 积压中也必须呈现，且补丁严格排在它的基底帧之后。
    #[tokio::test]
    async fn backlogged_patches_are_never_skipped_and_their_base_frame_is_presented() {
        let sink = Arc::new(PatchSeqSink::default());
        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
            codec: CodecId::H264,
            created: Arc::clone(&created),
            calls: Arc::clone(&calls),
        });
        let (queue, _notices, _shared, cancel, task) =
            spawn_decode_loop(Arc::clone(&sink), factory);

        queue.push(DecodeJob::SelectCodec(CodecId::H264));
        queue.push(packet(1, true));
        for seq in 2..=6 {
            queue.push(packet(seq, false));
        }
        queue.push(patch_batch());
        queue.push(packet(7, false));
        queue.push(packet(8, false));
        queue.close();
        tokio::time::timeout(WAIT, task)
            .await
            .expect("解码任务应排空并退出")
            .expect("解码任务不应 panic");

        let events = sink
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, PatchSeqEvent::Patch))
                .count(),
            1,
            "积压中补丁也必须全部 on_patch（不得被呈现节流跳过）：{events:?}"
        );
        let patch_index = events
            .iter()
            .position(|event| matches!(event, PatchSeqEvent::Patch))
            .expect("补丁应送达 sink");
        assert!(patch_index >= 1, "补丁前必须有它的基底整帧：{events:?}");
        assert_eq!(
            events.get(patch_index - 1),
            Some(&PatchSeqEvent::Frame(6)),
            "补丁的基底整帧（紧邻其前的 P6）必须呈现，且补丁严格排在其后：{events:?}"
        );
        cancel.cancel();
    }

    /// **W4-2 无积压回归**：逐帧到达（解码完成时队列为空）时每帧立即呈现，不触发任何节流。
    #[tokio::test]
    async fn steady_state_presents_every_frame_without_throttling() {
        let sink = Arc::new(SeqSink::default());
        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
            codec: CodecId::H264,
            created: Arc::clone(&created),
            calls: Arc::clone(&calls),
        });
        let (queue, _notices, shared, cancel, task) = spawn_decode_loop(Arc::clone(&sink), factory);

        queue.push(DecodeJob::SelectCodec(CodecId::H264));
        for seq in 1..=6_u64 {
            queue.push(packet_at(seq, seq == 1, 1_000_000 + (seq - 1) * 16_667));
            // 逐帧等待上一帧呈现后再投下一帧：解码完成时队列为空（正常 60 fps 稳态）。
            let expected = usize::try_from(seq).unwrap();
            let ok = tokio::time::timeout(WAIT, async {
                loop {
                    if sink.presented().len() >= expected {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("解码任务应及时出帧");
            assert!(ok);
        }
        assert_eq!(sink.presented(), vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(shared.stale_skipped.load(Ordering::Relaxed), 0);
        assert_eq!(shared.stale_presented.load(Ordering::Relaxed), 0);
        cancel.cancel();
        let _ = tokio::time::timeout(WAIT, task).await;
    }

    /// **W4-3 集成**：连续慢解码（30 ms/帧、帧间隔 5 ms）在关键帧 + 预热后第 6 帧触发：
    /// 丢弃旧实例、经既有通知通道报告断链（→ 主循环 KeyframeGate 请求 IDR），下一张关键帧
    /// 到达才重建新实例。
    #[tokio::test]
    async fn slow_decode_streak_rebuilds_decoder_and_requests_keyframe() {
        let sink = Arc::new(SeqSink::default());
        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let decode_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory: Arc<dyn VideoDecoderFactory> = Arc::new(TimedDecoderFactory {
            // 30 ms > max(2 × 5 ms, 20 ms) = 20 ms：每帧都算慢。9 帧 ≈ 300 ms。
            sleep: Duration::from_millis(30),
            created: Arc::clone(&created),
            dropped: Arc::clone(&dropped),
            decode_calls: Arc::clone(&decode_calls),
        });
        let (queue, mut notices, _shared, cancel, task) =
            spawn_decode_loop(Arc::clone(&sink), factory);

        queue.push(DecodeJob::SelectCodec(CodecId::H264));
        for seq in 1..=9_u64 {
            queue.push(packet_at(seq, seq == 1, 1_000_000 + (seq - 1) * 5_000));
        }

        // 第 9 帧（关键帧 + 2 帧预热 + 6 帧连续慢）触发：旧实例被丢弃。
        let dropped_ok = tokio::time::timeout(WAIT, async {
            loop {
                if dropped.load(Ordering::SeqCst) >= 1 {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("慢解码应触发重建");
        assert!(dropped_ok);
        assert_eq!(decode_calls.load(Ordering::SeqCst), 9);

        // 通知里应出现一条 Broken(DecodeError)（此前的 Satisfied 跳过）。
        let mut broken = None;
        let deadline = tokio::time::Instant::now() + WAIT;
        while broken.is_none() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, notices.recv()).await {
                Ok(Some(DecodeNotice::Broken { display, reason })) => {
                    broken = Some((display, reason));
                }
                Ok(Some(DecodeNotice::Satisfied)) => {}
                _ => break,
            }
        }
        assert_eq!(broken, Some((0, KeyframeReason::DecodeError)));
        assert_eq!(
            created.load(Ordering::SeqCst),
            1,
            "触发时只丢弃旧实例，等关键帧到达才重建"
        );

        // 新关键帧到达才重建解码器（created → 2）。
        queue.push(packet_at(10, true, 1_000_000 + 9 * 5_000));
        let rebuilt = tokio::time::timeout(WAIT, async {
            loop {
                if created.load(Ordering::SeqCst) >= 2 {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("新关键帧应重建解码器");
        assert!(rebuilt);
        assert!(!task.is_finished(), "解码任务应继续运行");
        cancel.cancel();
        let _ = tokio::time::timeout(WAIT, task).await;
    }

    /// **W4-3 集成（不误触发）**：正常 60 fps 解码（12 ms/帧、16.667 ms 帧间隔）即使连续
    /// 处理一批帧也绝不触发重建、不报告断链。
    #[tokio::test]
    async fn normal_60fps_decode_does_not_trigger_slow_rebuild() {
        let sink = Arc::new(SeqSink::default());
        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let decode_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory: Arc<dyn VideoDecoderFactory> = Arc::new(TimedDecoderFactory {
            sleep: Duration::from_millis(12),
            created: Arc::clone(&created),
            dropped: Arc::clone(&dropped),
            decode_calls: Arc::clone(&decode_calls),
        });
        let (queue, mut notices, _shared, cancel, task) =
            spawn_decode_loop(Arc::clone(&sink), factory);

        queue.push(DecodeJob::SelectCodec(CodecId::H264));
        for seq in 1..=11_u64 {
            queue.push(packet_at(seq, seq == 1, 1_000_000 + (seq - 1) * 16_667));
        }
        queue.close();
        tokio::time::timeout(WAIT, task)
            .await
            .expect("解码任务应排空并退出")
            .expect("解码任务不应 panic");

        assert_eq!(
            created.load(Ordering::SeqCst),
            1,
            "正常 60 fps 解码不得触发重建"
        );
        assert_eq!(
            decode_calls.load(Ordering::SeqCst),
            11,
            "全部帧都应正常解码"
        );
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            1,
            "只有任务退出时丢弃一次实例"
        );
        while let Ok(notice) = notices.try_recv() {
            assert!(
                !matches!(notice, DecodeNotice::Broken { .. }),
                "正常解码不得报告断链：{notice:?}"
            );
        }
        cancel.cancel();
    }

    /// **按参考链截断**：只保留最新关键帧及其之后的条目（`SelectCodec` 永远保留）。
    ///
    /// H.264/VP9 的参考链是线性的：`P5` 依赖 `P4` 依赖 `P3`……单独丢一帧会让排在它后面的
    /// 帧全部解出花屏。唯一安全的切点因此是关键帧。
    #[test]
    fn flush_keep_truncates_to_the_newest_keyframe() {
        use JobKind::{Codec, Frame, Keyframe, Patch};
        // 没有关键帧：一个都不留（整条链作废）。
        assert_eq!(flush_keep(&[Frame, Frame, Frame, Frame]), [false; 4]);
        // 关键帧在中间：丢掉它之前那段（它们排在关键帧之前，本来就会被跳过）。
        assert_eq!(
            flush_keep(&[Frame, Frame, Keyframe, Frame]),
            [false, false, true, true]
        );
        // 关键帧在队首：全都保留（参考链完好）。
        assert_eq!(
            flush_keep(&[Keyframe, Frame, Patch, Frame]),
            [true, true, true, true]
        );
        // 有多张关键帧：以**最新**那张为切点。
        assert_eq!(
            flush_keep(&[Keyframe, Frame, Keyframe, Frame]),
            [false, false, true, true]
        );
        // 控制项在任何位置都不丢。
        assert_eq!(
            flush_keep(&[Codec, Frame, Frame, Frame]),
            [true, false, false, false]
        );
        assert_eq!(flush_keep(&[]), Vec::<bool>::new());
    }

    /// `[P×N] + P` → **整队清空且本包不入队**（它引用的链全被丢了，留下只会花屏）。
    #[test]
    fn queue_flush_discards_everything_when_no_keyframe_is_queued() {
        assert_eq!(DECODE_QUEUE, 40, "40 帧 @60fps 约 660 ms 传输突发吸收容量");
        let depth = u64::try_from(DECODE_QUEUE).unwrap();
        let queue = DecodeQueue::new();
        for seq in 1..=depth {
            assert!(matches!(
                queue.push(packet(seq, false)),
                PushOutcome::Queued
            ));
        }
        match queue.push(packet(depth + 1, false)) {
            PushOutcome::Flushed(report) => {
                assert_eq!(
                    report,
                    FlushReport {
                        dropped_frames: DECODE_QUEUE,
                        dropped_patches: 0,
                        admitted: false,
                        anchored: false,
                    },
                    "没有关键帧基准时必须整队作废，且本包也一起丢"
                );
            }
            other => panic!("满队列应走截断路径，实得 {other:?}"),
        }
        assert_eq!(queue.backlog(), 0, "队列必须清空");
    }

    /// `[P,P,IDR,P…] + P` → 保留 `[IDR…]` 并收下本包（关键帧之后参考链完好，不花屏、不请 IDR）。
    #[test]
    fn queue_flush_keeps_frames_after_the_newest_keyframe() {
        let depth = u64::try_from(DECODE_QUEUE).unwrap();
        let queue = DecodeQueue::new();
        // 队列：P1, P2, IDR3, P4…P_N（满）。
        for seq in 1..=depth {
            queue.push(packet(seq, seq == 3));
        }
        match queue.push(packet(depth + 1, false)) {
            PushOutcome::Flushed(report) => {
                assert_eq!(
                    report,
                    FlushReport {
                        dropped_frames: 2,
                        dropped_patches: 0,
                        admitted: true,
                        anchored: true,
                    }
                );
            }
            other => panic!("满队列应走截断路径，实得 {other:?}"),
        }
        let seqs = queue.lock().iter().map(DecodeJob::seq).collect::<Vec<_>>();
        let expected: Vec<Option<u64>> = (3..=depth + 1).map(Some).collect();
        assert_eq!(seqs, expected, "保留 IDR3 起的链 + 本包");
    }

    /// `[P×N] + IDR` → 只留 IDR（它就是新基准，旧链整体作废）。
    #[test]
    fn queue_flush_on_keyframe_keeps_only_the_keyframe() {
        let depth = u64::try_from(DECODE_QUEUE).unwrap();
        let queue = DecodeQueue::new();
        for seq in 1..=depth {
            queue.push(packet(seq, false));
        }
        match queue.push(packet(depth + 1, true)) {
            PushOutcome::Flushed(report) => {
                assert_eq!(
                    report,
                    FlushReport {
                        dropped_frames: DECODE_QUEUE,
                        dropped_patches: 0,
                        admitted: true,
                        anchored: true,
                    }
                );
            }
            other => panic!("满队列 + 关键帧应走截断路径，实得 {other:?}"),
        }
        let seqs = queue.lock().iter().map(DecodeJob::seq).collect::<Vec<_>>();
        assert_eq!(
            seqs,
            vec![Some(depth + 1)],
            "关键帧永远进得去，且旧链整体作废"
        );
    }

    /// 控制项**永不丢弃**：满队列里 `SelectCodec` 必须活过截断。
    #[test]
    fn queue_flush_never_drops_control_items() {
        let queue = DecodeQueue::new();
        queue.push(DecodeJob::SelectCodec(CodecId::H264));
        for seq in 1..=u64::try_from(DECODE_QUEUE - 1).unwrap() {
            queue.push(packet(seq, false));
        }
        // 没有关键帧 → 载荷清空、控制项保留、本包被拒。
        assert!(matches!(
            queue.push(packet(u64::try_from(DECODE_QUEUE).unwrap() + 1, false)),
            PushOutcome::Flushed(FlushReport {
                admitted: false,
                anchored: false,
                ..
            })
        ));
        assert_eq!(queue.backlog(), 1, "只剩 SelectCodec");
        assert!(matches!(
            queue.lock().front().map(DecodeJob::kind),
            Some(JobKind::Codec)
        ));
    }

    /// 满队列 + 补丁 → **拒绝本批**（补丁是增量的，丢一批会在合成帧上永久缺块，
    /// 只能换一整帧重建）。
    #[test]
    fn queue_rejects_patches_when_full() {
        let queue = DecodeQueue::new();
        for seq in 1..=u64::try_from(DECODE_QUEUE).unwrap() {
            queue.push(packet(seq, false));
        }
        assert!(matches!(queue.push(patch_batch()), PushOutcome::Dropped));
        assert_eq!(queue.backlog(), u32::try_from(DECODE_QUEUE).unwrap());
    }

    /// 空闲间隔：未解码过给 0（哨兵）、正常取整到毫秒、时钟倒退饱和为 0。
    #[test]
    fn idle_ms_handles_sentinel_truncates_and_saturates() {
        // 本会话还没解码过：不能用「进程启动至今」当空闲。
        assert_eq!(idle_ms(10_000_000, 0), 0);
        // 正常：上一帧解码完成于 600 ms 前。
        assert_eq!(idle_ms(10_000_000, 9_400_000), 600);
        // 亚毫秒截断，与日志里其余毫秒读数一致。
        assert_eq!(idle_ms(10_000_000, 9_999_500), 0);
        // 时间倒退（理论上不该发生）：饱和为 0，不出现天文数字。
        assert_eq!(idle_ms(1_000, 2_000), 0);
    }

    /// **闸门的清除点是「IDR 入队」，不是「IDR 解出」**（本次修复的核心不变量）。
    ///
    /// 旧实现要等 IDR 解码成功才放行 P 帧，而真机上 IDR 解码本身可能 445 ms（DXVA 回读
    /// 停顿）：这段时间里到达的 P 帧全被丢 → 每张都造成序号断层 → 再请一张 IDR →
    /// 一次事件换回 3 张 IDR、63 帧连续 `reason=awaiting`。
    ///
    /// 破坏它会怎样：把 `on_keyframe_enqueued` 挪回「解码成功之后」，本用例立刻失败。
    #[test]
    fn chain_gate_opens_when_the_keyframe_is_enqueued_not_decoded() {
        let mut gate = ChainGate::default();
        // 正常：全放行。
        assert!(!gate.should_drop(false));
        assert!(!gate.should_drop(true));
        assert!(!gate.is_broken());
        // 丢了一帧：P 帧被闸门挡下，关键帧仍放行（否则永远恢复不了）。
        gate.on_drop();
        assert!(gate.should_drop(false), "断链后 P 帧必须丢");
        assert!(!gate.should_drop(true), "关键帧永远放行");
        assert!(gate.is_broken(), "is_broken 必须如实反映闸门状态");
        // **IDR 入队**：紧跟着的 P 帧必须放行（它们排在 IDR 后面，可以正常解码）。
        gate.on_keyframe_enqueued();
        assert!(!gate.is_broken());
        assert!(
            !gate.should_drop(false),
            "IDR 一入队，后续 P 帧就必须放行——不能等它解码成功"
        );
    }

    /// 关键帧请求闸门：首个事件立刻发；窗口内的事件只去重不发；窗口过后按 tick 重试；
    /// IDR 解出后清空（下一次断链立刻重发）。
    #[test]
    fn keyframe_gate_sends_now_dedupes_then_retries_until_satisfied() {
        let t0 = Instant::now();
        let mut gate = KeyframeGate::default();
        assert!(!gate.is_waiting());
        assert_eq!(gate.on_tick(t0), None, "没在等就不该有请求");

        // 首个断链事件立刻发一次。
        assert_eq!(
            gate.on_break(0, KeyframeReason::SeqGap, t0),
            Some((0, KeyframeReason::SeqGap))
        );
        assert!(gate.is_waiting());

        // 窗口内的事件只更新目标（按显示器/原因去重），不发第二次。
        let half = t0 + KEYFRAME_REQUEST_INTERVAL / 2;
        assert_eq!(gate.on_break(1, KeyframeReason::QueueOverflow, half), None);
        assert_eq!(gate.on_tick(half), None, "重试必须等满一个窗口");

        // 窗口边界：重试沿用**最新**的目标（去重后的那一条）。
        let due = t0 + KEYFRAME_REQUEST_INTERVAL;
        assert_eq!(
            gate.on_tick(due),
            Some((1, KeyframeReason::QueueOverflow)),
            "只要还在等，就一定有请求在路上"
        );
        // 重试也受同一窗口约束。
        assert_eq!(gate.on_tick(due), None);

        // IDR 解出且参考链已恢复：清空；下一次断链立刻重发（不残留节流状态）。
        gate.satisfied(false);
        assert!(!gate.is_waiting());
        assert_eq!(gate.on_tick(due), None);
        assert_eq!(
            gate.on_break(0, KeyframeReason::DecodeError, due),
            Some((0, KeyframeReason::DecodeError))
        );
    }

    /// **`Satisfied` 只结束等待的前提是参考链确实恢复。**
    ///
    /// 旧实现无条件清 `waiting`：队列截断（`chain.on_drop()`）之后，闸门关闭之前就已取出的
    /// 那张旧 IDR 一旦解码成功，就会把 `waiting` 清掉，而 `ChainGate` 仍关着 ——
    /// `keyframe_tick` 的 `if is_waiting()` 守卫随之停止轮询，P 帧被无限丢弃直到 10 s
    /// 周期 IDR。本机压测复现过 6–11 s 零帧（`reason=awaiting` 连丢、`max gap` 10997 ms）。
    #[test]
    fn satisfied_does_not_clear_waiting_while_chain_broken() {
        let t0 = Instant::now();
        let mut gate = KeyframeGate::default();
        assert!(gate
            .on_break(0, KeyframeReason::QueueOverflow, t0)
            .is_some());
        // 闸门关着时解出的那张 IDR：不是恢复信号。
        gate.satisfied(true);
        assert!(gate.is_waiting(), "链还断着就必须继续等");
        assert!(
            gate.on_tick(t0 + KEYFRAME_REQUEST_INTERVAL).is_some(),
            "必须继续重试——否则只剩 10 s 周期 IDR 兜底"
        );
        // 链真正恢复（新 IDR 已入队 → 随后解码成功）才结束本次等待。
        gate.satisfied(false);
        assert!(!gate.is_waiting(), "链恢复后等待才结束");
        assert_eq!(gate.on_tick(t0 + KEYFRAME_REQUEST_INTERVAL * 4), None);
    }

    /// **重试间隔指数退避**：400 → 800 → 1600 → 2400（封顶），首个断链事件不翻倍。
    ///
    /// 实际发送时刻（相对 t0）：0、+400、+1200、+2800、+5200 ms。固定 400 ms 时 10 s 的
    /// 等待会发 ~25 次、换回多张 IDR；退避后同样的等待只发 4–5 次（见
    /// [`KEYFRAME_REQUEST_MAX_INTERVAL`] 的文档）。
    #[test]
    fn keyframe_retries_back_off_exponentially() {
        let base = KEYFRAME_REQUEST_INTERVAL;
        let t0 = Instant::now();
        let mut gate = KeyframeGate::default();
        let at = |millis: u64| t0 + Duration::from_millis(millis);

        assert!(gate
            .on_break(0, KeyframeReason::QueueOverflow, t0)
            .is_some());
        assert_eq!(gate.interval, base, "首发的间隔仍是基础值");
        // +400：第一次重试（之后间隔 800）。
        assert!(gate.on_tick(at(400)).is_some(), "+400 应重试");
        assert_eq!(gate.interval, base * 2);
        // +800：距上次仅 400 ms，未到 800。
        assert_eq!(gate.on_tick(at(800)), None, "+800 不应发（下次 +1200）");
        // +1200：距上次 800 → 发；间隔 1600。
        assert!(gate.on_tick(at(1200)).is_some(), "+1200 应重试");
        assert_eq!(gate.interval, base * 4);
        // +1600：距上次 400，未到 1600。
        assert_eq!(gate.on_tick(at(1600)), None, "+1600 不应发（下次 +2800）");
        // +2800：距上次 1600 → 发；间隔封顶 2400。
        assert!(gate.on_tick(at(2800)).is_some(), "+2800 应重试");
        assert_eq!(gate.interval, KEYFRAME_REQUEST_MAX_INTERVAL, "间隔封顶");
        // +3600：距上次 800，未到 2400。
        assert_eq!(gate.on_tick(at(3600)), None);
        // +5200：距上次 2400 → 再发，间隔保持封顶值。
        assert!(gate.on_tick(at(5200)).is_some());
        assert_eq!(gate.interval, KEYFRAME_REQUEST_MAX_INTERVAL);
    }

    /// 等待期间的重复 `on_break` **不得**重置退避（事件簇会连续报告断链，重置会让退避失效）；
    /// 只有参考链恢复后的下一次断链才回到基础间隔。
    #[test]
    fn new_break_resets_backoff_only_when_not_waiting() {
        let base = KEYFRAME_REQUEST_INTERVAL;
        let t0 = Instant::now();
        let mut gate = KeyframeGate::default();
        assert!(gate.on_break(0, KeyframeReason::SeqGap, t0).is_some());
        assert!(gate.on_tick(t0 + base).is_some(), "第一次重试");
        assert_eq!(gate.interval, base * 2);
        // 仍在等待：重复断链事件不重置退避。
        assert_eq!(
            gate.on_break(0, KeyframeReason::QueueOverflow, t0 + base + base / 2),
            None
        );
        assert_eq!(gate.interval, base * 2, "等待中的 on_break 不得重置退避");
        // 参考链恢复：间隔回到基础值，下一次断链立刻发。
        gate.satisfied(false);
        assert_eq!(gate.interval, base);
        let later = t0 + Duration::from_secs(10);
        assert!(gate.on_break(0, KeyframeReason::SeqGap, later).is_some());
        assert_eq!(gate.interval, base);
    }

    /// 序号语义：**关键帧永远不算断层**（它本身就是新参考链的起点）。
    ///
    /// 旧实现不区分，于是每次丢包之后到达的 IDR 都被判成断层 → 销毁解码器 + 再请求一张
    /// IDR；这是「一次事件换回 3 张 IDR」的另一半来源。
    #[test]
    fn seq_gap_ignores_keyframes_and_first_packet() {
        // 首个包（没有期望值）不算断层。
        assert!(!seq_is_gap(None, 7, false));
        // 连续的两个 P 帧：没有断层。
        assert!(!seq_is_gap(Some(3), 3, false));
        // 跳号：真断层。
        assert!(seq_is_gap(Some(3), 5, false));
        // 跳号但来的是关键帧：正常（主循环丢过一批 P 帧之后 IDR 必然跳号）。
        assert!(!seq_is_gap(Some(3), 5, true));
    }

    /// **解码器不因丢包而重建**：丢了几帧之后来一张 IDR，解码器实例应原样继续用。
    ///
    /// 破坏它会怎样：每次丢帧都销毁解码器 + 重新 `configure`，恢复更慢，且真机上每条重建
    /// 路径都伴随一次多余的 IDR 请求。
    #[tokio::test]
    async fn keyframe_after_intentional_drops_resumes_without_rebuilding_decoder() {
        let mut harness = DecodeHarness::spawn();
        harness.prime(8, 8).await;
        assert_eq!(harness.created.load(Ordering::SeqCst), 1);

        // 主循环有意丢掉了 seq 2..=5（那些包根本不会到这里），然后补一张 IDR seq=6。
        harness.queue.push(packet(6, true));
        tokio::time::timeout(WAIT, async {
            loop {
                if harness.sink.frames() >= 2 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("IDR 应正常解出");

        assert_eq!(
            harness.created.load(Ordering::SeqCst),
            1,
            "参考链断掉不该重建解码器：喂一张 IDR 就够"
        );
        assert_no_break(&mut harness.notices);
    }

    /// 首次可用时自动请求一次；**静音后绝不因为对端回报 `enabled:false` 又自动打开**。
    ///
    /// 真机回归：`audio_requested` 同时兼任「用户意图」与「已请求过」，静音把它置 false，
    /// 被控端停采后回报 `enabled:false` 立刻命中自动请求条件，静音在一个来回后自行撤销，
    /// 工具条图标闪一下就回到扬声器。
    #[test]
    fn audio_auto_request_is_one_shot_and_never_undoes_mute() {
        let full = RemoteMode::Control;

        // 会话开始（偏好开）：可用但还没发流 → 自动请求。
        assert!(should_auto_request_audio(true, false, true, false, full));
        // 已经请求过（无论结果如何）→ 不再重发。静音后 desired=false 且 sent=true。
        assert!(!should_auto_request_audio(true, false, true, true, full));
        // 用户点了静音 → 意图为 false，绝不能自动开回来。
        assert!(!should_auto_request_audio(true, false, false, true, full));
        assert!(!should_auto_request_audio(true, false, false, false, full));
        // 已经在转发 → 不需要请求。
        assert!(!should_auto_request_audio(true, true, true, false, full));
        // 对端不可用 → 不请求（置灰按钮不会发命令）。
        assert!(!should_auto_request_audio(false, false, true, false, full));
        // 仅文件传输不采集声音。
        assert!(!should_auto_request_audio(
            true,
            false,
            true,
            false,
            RemoteMode::FileTransfer
        ));
    }

    // ── 画面冻结分级自愈（方案 W7-2）──────────────────────────────────

    /// 分级自愈（纯状态机）：3 s 第 1 级请求 → 6 s 第 2 级重置 → 9 s 再请求 → 10 s 第 3 级收尾；
    /// 恢复供帧后计数与级别清零，下一次无帧从第 1 级重新起算（不会误升级）。
    #[test]
    fn freeze_watchdog_escalates_three_levels_within_ten_seconds() {
        let t0 = Instant::now();
        let at = |millis: u64| t0 + Duration::from_millis(millis);
        let frame_at = t0;
        let mut watchdog = FreezeWatchdog::default();
        assert_eq!(watchdog.level(), 0);

        // 正常收帧：无帧未满 3 s，看门狗不触发。
        assert_eq!(watchdog.action(at(2_000), frame_at), FreezeAction::None);

        // 第 1 级：无帧满 3 s → 请求关键帧；此后同一 3 s 窗口内限频。
        assert_eq!(
            watchdog.action(at(3_000), frame_at),
            FreezeAction::RequestKeyframe
        );
        assert_eq!(watchdog.on_request(at(3_000)), 1);
        assert_eq!(watchdog.level(), 1);
        assert_eq!(watchdog.action(at(4_000), frame_at), FreezeAction::None);
        assert_eq!(watchdog.action(at(5_999), frame_at), FreezeAction::None);

        // 第 2 级：上一次请求整窗口没换回任何帧（6 s）→ 重置解码链路；同一轮只重置一次。
        assert_eq!(
            watchdog.action(at(6_000), frame_at),
            FreezeAction::ResetDecode
        );
        assert_eq!(watchdog.on_decode_reset(at(6_000)), 2);
        assert_eq!(watchdog.level(), 2);
        assert_eq!(watchdog.action(at(7_000), frame_at), FreezeAction::None);
        assert_eq!(watchdog.action(at(8_999), frame_at), FreezeAction::None);

        // 第 2 级之后仍无帧：按窗口继续请求关键帧（不再重复重置）。
        assert_eq!(
            watchdog.action(at(9_000), frame_at),
            FreezeAction::RequestKeyframe
        );
        assert_eq!(watchdog.on_request(at(9_000)), 3);

        // 第 3 级：总无帧满 10 s → 结束会话（即便这一拍本来不欠新请求）。
        assert_eq!(
            watchdog.action(at(10_000), frame_at),
            FreezeAction::EndSession
        );
        assert_eq!(
            watchdog.action(at(11_500), frame_at),
            FreezeAction::EndSession
        );

        // 恢复供帧：计数与级别清零，下一次无帧从 3 s 的第 1 级重新起算。
        watchdog.on_frame();
        assert_eq!(watchdog.level(), 0);
        assert_eq!(watchdog.stall_requests, 0);
        let resumed = at(20_000);
        assert_eq!(watchdog.action(at(21_000), resumed), FreezeAction::None);
        assert_eq!(
            watchdog.action(at(23_000), resumed),
            FreezeAction::RequestKeyframe
        );
        assert_eq!(watchdog.on_request(at(23_000)), 1);
    }

    /// 第 2 级重置前必须丢弃积压：清掉旧 P 帧/补丁，但控制项（`SelectCodec` / `Reset`）保留。
    #[test]
    fn clear_pending_drops_backlog_but_keeps_control_items() {
        let queue = DecodeQueue::new();
        queue.push(DecodeJob::SelectCodec(CodecId::H264));
        queue.push(DecodeJob::Reset);
        for seq in 1..=5 {
            queue.push(packet(seq, false));
        }
        queue.push(patch_batch());
        assert_eq!(queue.clear_pending(), 6, "5 帧 + 1 批补丁都应被丢弃");
        assert_eq!(queue.backlog(), 2, "只留控制项");
        let kinds: Vec<JobKind> = queue.lock().iter().map(DecodeJob::kind).collect();
        assert_eq!(kinds, vec![JobKind::Codec, JobKind::Codec]);
    }

    /// 记录创建数与丢弃数的假解码器工厂（第 2 级自愈用例：验证 Reset 真的丢弃/重建实例）。
    #[derive(Debug)]
    struct DropCountingDecoderFactory {
        created: Arc<std::sync::atomic::AtomicUsize>,
        dropped: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl VideoDecoderFactory for DropCountingDecoderFactory {
        fn codec(&self) -> CodecId {
            CodecId::H264
        }

        fn create(&self) -> RemoteResult<Box<dyn VideoDecoderApi>> {
            self.created.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(DropCountingDecoder {
                dropped: Arc::clone(&self.dropped),
            }))
        }
    }

    /// 丢弃时递增计数、固定解出一帧 2×2 的假解码器。
    struct DropCountingDecoder {
        dropped: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Drop for DropCountingDecoder {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl VideoDecoderApi for DropCountingDecoder {
        fn decode(
            &mut self,
            _data: &[u8],
        ) -> RemoteResult<Option<crate::video::DecodedVideoFrame>> {
            Ok(Some(crate::video::DecodedVideoFrame {
                width: 2,
                height: 2,
                rgba: vec![0_u8; 2 * 2 * 4],
                nv12: None,
            }))
        }
    }

    /// 等假解码器累计解出 `expected` 帧（真时钟短轮询，与既有解码用例同款）。
    async fn wait_decoded_frames(sink: &CountingSink, expected: usize) {
        let ok = tokio::time::timeout(WAIT, async {
            for _ in 0..200 {
                if sink.frames.load(Ordering::SeqCst) >= expected {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            false
        })
        .await
        .expect("解码任务应及时出帧");
        assert!(ok, "应累计解出 {expected} 帧");
    }

    /// 等原子计数达到 `expected`（真时钟短轮询，只用于非暂停时钟的用例）。
    async fn wait_for_counter(counter: &std::sync::atomic::AtomicUsize, expected: usize) {
        let ok = tokio::time::timeout(WAIT, async {
            for _ in 0..200 {
                if counter.load(Ordering::SeqCst) >= expected {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            false
        })
        .await
        .expect("计数应在限定时间内达到期望值");
        assert!(ok, "计数应达到 {expected}");
    }

    /// 第 2 级重置的解码任务侧：`DecodeJob::Reset` 必须丢弃解码器实例并清参考链/序号状态；
    /// 之后到达的 P 帧被挡下，下一张关键帧才重建新实例（与解码失败同一条恢复路径）。
    #[tokio::test]
    async fn reset_job_drops_decoder_and_waits_for_next_keyframe() {
        let queue = Arc::new(DecodeQueue::new());
        let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<DecodeNotice>();
        let sink = Arc::new(CountingSink::default());
        let cancel = CancellationToken::new();
        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory: Arc<dyn VideoDecoderFactory> = Arc::new(DropCountingDecoderFactory {
            created: Arc::clone(&created),
            dropped: Arc::clone(&dropped),
        });
        let task = tokio::spawn(decode_loop(
            Arc::clone(&queue),
            notice_tx,
            sink.clone(),
            cancel.clone(),
            Arc::new(DecodeShared::new()),
            Some(factory),
            None,
            SessionStatsReporter::noop(),
        ));

        queue.push(DecodeJob::SelectCodec(CodecId::H264));
        queue.push(packet(1, true));
        wait_decoded_frames(&sink, 1).await;
        assert_eq!(created.load(Ordering::SeqCst), 1);
        assert_eq!(dropped.load(Ordering::SeqCst), 0);

        // 第 2 级重置：旧实例被丢弃，解码任务回到「等关键帧」。
        queue.push(DecodeJob::Reset);
        wait_for_counter(&dropped, 1).await;
        assert_eq!(
            created.load(Ordering::SeqCst),
            1,
            "Reset 不应立刻新建解码器"
        );

        // 重置后先到的 P 帧不能解码（没有参考帧），也不重建实例。
        queue.push(packet(2, false));
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            sink.frames.load(Ordering::SeqCst),
            1,
            "重置后的 P 帧必须被丢弃"
        );
        assert_eq!(created.load(Ordering::SeqCst), 1);

        // 下一张关键帧：按需重建并配置新实例。
        queue.push(packet(3, true));
        wait_decoded_frames(&sink, 2).await;
        assert_eq!(
            created.load(Ordering::SeqCst),
            2,
            "关键帧到达后才重建解码器"
        );
        assert_eq!(dropped.load(Ordering::SeqCst), 1);

        cancel.cancel();
        let _ = tokio::time::timeout(WAIT, task).await;
    }

    /// 无帧看门狗用例里测试任务投递给被控端替身的命令。
    enum WatchdogPeerCmd {
        /// 发一个视频包（H.264、2×2，载荷无所谓——解码器是假的）。
        Packet { seq: u64, keyframe: bool },
    }

    /// 无帧看门狗用例的被控端替身：持续应答心跳（否则 4 s 的 `LIVENESS_TIMEOUT` 会先结束会话），
    /// 把收到的每个 `RequestKeyframe` 的（虚拟）时刻送进 `requests`，并按命令投递视频包。
    fn spawn_watchdog_peer(
        mut reader: PeerRead,
        mut writer: PeerWrite,
        mut cmd_rx: mpsc::UnboundedReceiver<WatchdogPeerCmd>,
        requests: mpsc::UnboundedSender<Instant>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut cmd_open = true;
            loop {
                tokio::select! {
                    frame = reader.next() => match frame {
                        Some(Ok(frame)) => match frame.message {
                            SessionMessage::Heartbeat { .. } => {
                                let ack = SessionFrame::control(SessionMessage::HeartbeatAck {
                                    t2_us: 1,
                                    t3_us: 2,
                                });
                                if writer.send(ack).await.is_err() {
                                    break;
                                }
                            }
                            SessionMessage::RequestKeyframe { .. } => {
                                if requests.send(Instant::now()).is_err() {
                                    break;
                                }
                            }
                            _ => {}
                        },
                        _ => break,
                    },
                    cmd = cmd_rx.recv(), if cmd_open => match cmd {
                        Some(WatchdogPeerCmd::Packet { seq, keyframe }) => {
                            let msg = SessionMessage::VideoPacket {
                                display: 0,
                                seq,
                                codec: CodecId::H264,
                                flags: if keyframe { VIDEO_FLAG_KEYFRAME } else { 0 },
                                width: 2,
                                height: 2,
                                data: vec![1, 2, 3],
                                capture_ts_us: 0,
                            };
                            if writer.send(SessionFrame::screen(msg)).await.is_err() {
                                break;
                            }
                        }
                        None => cmd_open = false,
                    },
                }
            }
        })
    }

    /// 正常收帧期间看门狗完全安静：每秒一帧的持续供帧（间隔 1 s ≪ 3 s）不触发任何关键帧请求。
    #[tokio::test(start_paused = true)]
    async fn frames_keep_arriving_never_trigger_watchdog() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
        let (peer_reader, peer_writer) =
            controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;
        let (peer_cmd_tx, peer_cmd_rx) = mpsc::unbounded_channel();
        let (req_tx, mut req_rx) = mpsc::unbounded_channel();
        let peer = spawn_watchdog_peer(peer_reader, peer_writer, peer_cmd_rx, req_tx);

        let factory: Arc<dyn VideoDecoderFactory> = Arc::new(DropCountingDecoderFactory {
            created: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            dropped: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        });
        let sink = Arc::new(FakeSink::default());
        let (_cmd_tx, cmd_rx) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_controller(
            Box::new(a),
            ControllerConfig {
                h264_decoder_factory: Some(factory),
                ..config("sess-1", "TOK")
            },
            plan,
            cmd_rx,
            transfer_hub().0,
            sink,
            cancel.clone(),
        ));

        // 首帧是关键帧（新解码器必须从关键帧起步），此后每秒一帧 P，持续 8 s。
        peer_cmd_tx
            .send(WatchdogPeerCmd::Packet {
                seq: 1,
                keyframe: true,
            })
            .expect("投递首帧");
        for seq in 2..=9 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            peer_cmd_tx
                .send(WatchdogPeerCmd::Packet {
                    seq,
                    keyframe: false,
                })
                .expect("投递 P 帧");
        }

        assert!(
            req_rx.try_recv().is_err(),
            "持续收帧期间不该请求关键帧（看门狗不应触发）"
        );
        assert!(!task.is_finished(), "收帧期间会话必须仍在运行");

        cancel.cancel();
        let _ = tokio::time::timeout(WAIT, task).await;
        peer.abort();
    }

    /// 无帧 3 s 发一次关键帧请求；对端补一帧后计数与级别清零，不会继续请求或升级；
    /// 再次静止时仍从第 1 级（3 s 只请求关键帧，不重置解码器）重新起算。
    #[tokio::test(start_paused = true)]
    async fn stall_requests_once_then_recovers_without_escalation() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
        let (peer_reader, peer_writer) =
            controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;
        let (peer_cmd_tx, peer_cmd_rx) = mpsc::unbounded_channel();
        let (req_tx, mut req_rx) = mpsc::unbounded_channel();
        let peer = spawn_watchdog_peer(peer_reader, peer_writer, peer_cmd_rx, req_tx);

        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory: Arc<dyn VideoDecoderFactory> = Arc::new(DropCountingDecoderFactory {
            created: Arc::clone(&created),
            dropped: Arc::clone(&dropped),
        });
        let sink = Arc::new(FakeSink::default());
        let (_cmd_tx, cmd_rx) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_controller(
            Box::new(a),
            ControllerConfig {
                h264_decoder_factory: Some(factory),
                ..config("sess-1", "TOK")
            },
            plan,
            cmd_rx,
            transfer_hub().0,
            sink,
            cancel.clone(),
        ));
        let started = Instant::now();

        // 首帧关键帧：看门狗从此刻起算。
        peer_cmd_tx
            .send(WatchdogPeerCmd::Packet {
                seq: 1,
                keyframe: true,
            })
            .expect("投递首帧");

        // 3 s 无帧 → 第 1 级只请求一次关键帧（不动解码器）。
        let first = tokio::time::timeout(NO_FRAME_TIMEOUT + Duration::from_secs(2), req_rx.recv())
            .await
            .expect("3 s 无帧后应请求关键帧")
            .expect("关键帧请求通道不应关闭");
        let first_after = first.saturating_duration_since(started);
        assert!(
            first_after >= NO_FRAME_TIMEOUT && first_after < NO_FRAME_TIMEOUT + QOS_INTERVAL,
            "首次请求应在 3~4 s 之间，实得 {first_after:?}"
        );
        assert_eq!(created.load(Ordering::SeqCst), 1);
        assert_eq!(dropped.load(Ordering::SeqCst), 0, "第 1 级不得重置解码器");

        // 对端回应请求补一张关键帧，随后每秒一帧 P 持续 4 s：计数清零，不再请求也不升级。
        peer_cmd_tx
            .send(WatchdogPeerCmd::Packet {
                seq: 2,
                keyframe: true,
            })
            .expect("投递恢复关键帧");
        for seq in 3..=6 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            peer_cmd_tx
                .send(WatchdogPeerCmd::Packet {
                    seq,
                    keyframe: false,
                })
                .expect("投递 P 帧");
        }
        let last_frame_sent = Instant::now();
        assert!(req_rx.try_recv().is_err(), "恢复供帧后不该再请求关键帧");
        assert!(!task.is_finished(), "恢复供帧后会话必须继续");

        // 再次停止供帧：仍从第 1 级（3 s 后首次请求）重新起算，而不是立刻升级重置解码器。
        let second = tokio::time::timeout(NO_FRAME_TIMEOUT + Duration::from_secs(2), req_rx.recv())
            .await
            .expect("再次 3 s 无帧应请求关键帧")
            .expect("关键帧请求通道不应关闭");
        let second_after = second.saturating_duration_since(last_frame_sent);
        assert!(
            second_after >= NO_FRAME_TIMEOUT && second_after < NO_FRAME_TIMEOUT + QOS_INTERVAL,
            "恢复后的下一轮无帧仍应在 3~4 s 才首次请求，实得 {second_after:?}"
        );
        // 给第 2 级（若被误触发）足够时间执行：解码器不应被丢弃/重建，会话也不该结束。
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            0,
            "恢复供帧后计数清零，不得误升级到第 2 级"
        );
        assert_eq!(created.load(Ordering::SeqCst), 1, "解码器应保持原实例");
        assert!(!task.is_finished());

        cancel.cancel();
        let _ = tokio::time::timeout(WAIT, task).await;
        peer.abort();
    }

    /// 方案 W7-2 第 2/3 级：请求关键帧后持续无帧 → 约 6 s 重置解码链路（旧解码器实例被丢弃）
    /// 并立即再请求一次关键帧 → 10 s 仍无帧则以 `deliberate: false` 收尾交给上层自动重连；
    /// 请求总数受退避与 10 s 上界约束（不是无限刷请求）。
    #[tokio::test(start_paused = true)]
    async fn persistent_stall_resets_decoder_then_ends_session_for_reconnect() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
        let (peer_reader, peer_writer) =
            controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;
        let (peer_cmd_tx, peer_cmd_rx) = mpsc::unbounded_channel();
        let (req_tx, mut req_rx) = mpsc::unbounded_channel();
        let peer = spawn_watchdog_peer(peer_reader, peer_writer, peer_cmd_rx, req_tx);

        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory: Arc<dyn VideoDecoderFactory> = Arc::new(DropCountingDecoderFactory {
            created: Arc::clone(&created),
            dropped: Arc::clone(&dropped),
        });
        let sink = Arc::new(FakeSink::default());
        let (_cmd_tx, cmd_rx) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_controller(
            Box::new(a),
            ControllerConfig {
                h264_decoder_factory: Some(factory),
                ..config("sess-1", "TOK")
            },
            plan,
            cmd_rx,
            transfer_hub().0,
            sink.clone(),
            cancel.clone(),
        ));
        let started = Instant::now();

        // 先供一张关键帧让解码器实例建起来（之后才能观察第 2 级把它丢弃），随后彻底停供。
        peer_cmd_tx
            .send(WatchdogPeerCmd::Packet {
                seq: 1,
                keyframe: true,
            })
            .expect("投递首帧");

        let end = tokio::time::timeout(FREEZE_ABORT_TIMEOUT + Duration::from_secs(3), task)
            .await
            .expect("持续无帧应在第 3 级阈值附近结束会话，而不是无限重复请求")
            .expect("任务不应 panic")
            .expect("冻结自愈失败属于正常收尾（不是 IO 错误）");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= FREEZE_ABORT_TIMEOUT
                && elapsed < FREEZE_ABORT_TIMEOUT + Duration::from_secs(2),
            "第 3 级应在总无帧约 {FREEZE_ABORT_TIMEOUT:?} 时触发，实得 {elapsed:?}"
        );
        assert_eq!(end.reason, FREEZE_ABORT_REASON);
        assert!(
            !end.deliberate,
            "冻结自愈失败必须 deliberate:false 才会触发自动重连"
        );
        assert_eq!(
            sink.closed.lock().unwrap().as_deref(),
            Some(FREEZE_ABORT_REASON),
            "on_closed 也应收到同一原因"
        );

        // 第 2 级已生效：旧解码器实例被丢弃（新关键帧未到，不会提前重建）。
        assert_eq!(
            created.load(Ordering::SeqCst),
            1,
            "只在首帧关键帧创建过一次解码器"
        );
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            1,
            "第 2 级必须丢弃旧解码器实例"
        );

        // 请求序列：第 1 次在 ~3 s，第 2 次（第 2 级重置后的立即请求）在 ~6 s；总数有界。
        let mut requests = Vec::new();
        while let Ok(at) = req_rx.try_recv() {
            requests.push(at.saturating_duration_since(started));
        }
        assert!(
            requests.len() >= 2,
            "至少应有第 1 级请求与第 2 级重置后的立即请求，实得 {requests:?}"
        );
        assert!(
            requests.len() <= 10,
            "请求总数必须有界（不是无限刷请求），实得 {} 次：{requests:?}",
            requests.len()
        );
        let first = requests[0];
        assert!(
            first >= NO_FRAME_TIMEOUT && first < NO_FRAME_TIMEOUT + QOS_INTERVAL,
            "第 1 级应在 3~4 s 触发，实得 {first:?}"
        );
        let reset_at = requests[1];
        let expected_reset = NO_FRAME_TIMEOUT * FREEZE_RESET_AFTER_REQUESTS;
        assert!(
            reset_at >= expected_reset && reset_at < expected_reset + QOS_INTERVAL,
            "第 2 级（第 {FREEZE_RESET_AFTER_REQUESTS} 次请求同拍重置并立即再请求）应在约 {expected_reset:?} 触发，实得 {reset_at:?}"
        );

        peer.abort();
    }

    // ───────────────── v14：传输层带宽估计采样与上报字段 ─────────────────

    /// 采样时间戳防护：`capture_ts_us == 0` 跳过且不建基准；两时钟起点相差数天仍正常
    /// （只依赖差值）；单次相对漂移超 600 s 只跳过该包并把基准挪过去（下一包恢复）。
    #[test]
    fn bandwidth_sample_guard_handles_independent_clocks_and_drift() {
        let mut last = None;
        assert_eq!(bandwidth_sample(0, 1_000_000, &mut last), None);
        assert_eq!(last, None, "0 时间戳不得成为基准");

        let peer_base: u64 = 1_000_000_000_000; // 对端进程已跑 ~11.6 天
        let local_base: u64 = 10_000; // 本端进程刚启动
        assert_eq!(
            bandwidth_sample(peer_base, local_base, &mut last),
            Some((1_000_000_000_000, 10_000)),
            "两端时钟起点相差数天不影响采样（趋势线只看差值）"
        );

        // 正常下一包：对端 +10 ms、本端 +12 ms（排队 +2 ms）。
        let second_send = peer_base + 10_000;
        let second_recv = local_base + 12_000;
        assert_eq!(
            bandwidth_sample(second_send, second_recv, &mut last),
            Some((1_000_000_010_000, 22_000))
        );

        // 异常：本端间隔比对端间隔多 600.002 s（时钟重置/单位错位）→ 跳过本包，基准已挪过去。
        let drifted_send = peer_base + 20_000;
        let drifted_recv = local_base + 602_022_000;
        assert_eq!(
            bandwidth_sample(drifted_send, drifted_recv, &mut last),
            None
        );
        assert_eq!(
            last,
            Some((1_000_000_020_000, 602_032_000)),
            "异常样本仍要推进基准，否则后续正常样本会被同一跳变一直拒绝"
        );

        // 下一包恢复正常间隔 → 重新采信。
        assert_eq!(
            bandwidth_sample(drifted_send + 10_000, drifted_recv + 10_000, &mut last),
            Some((1_000_000_030_000, 602_042_000))
        );
    }

    /// 上报字段映射：状态三值对应线上常量，`trend × 1000` 四舍五入并钳在 ±1000；
    /// 无样本（默认快照）映射为全零。
    #[test]
    fn feedback_bandwidth_fields_map_state_and_clamp_trend() {
        assert_eq!(
            feedback_bandwidth_fields(&BandwidthEstimate::default()),
            (0, 0, QOS_TREND_NORMAL, 0)
        );
        let over = feedback_bandwidth_fields(&BandwidthEstimate {
            kbps: 8_000,
            trend: 0.123_45,
            state: TrendState::Overuse,
            loss_permille: 37,
        });
        assert_eq!(over, (8_000, 123, QOS_TREND_OVERUSE, 37));
        let under = feedback_bandwidth_fields(&BandwidthEstimate {
            kbps: 12_000,
            trend: -0.5,
            state: TrendState::Underuse,
            loss_permille: 0,
        });
        assert_eq!(under, (12_000, -500, QOS_TREND_UNDERUSE, 0));
        // 越界 trend（bw.rs 不会产生，防御性钳制）：钳在 ±1000。
        let clamp_hi = feedback_bandwidth_fields(&BandwidthEstimate {
            kbps: 1,
            trend: 9.0,
            state: TrendState::Overuse,
            loss_permille: 0,
        });
        assert_eq!(clamp_hi.1, 1_000);
        let clamp_lo = feedback_bandwidth_fields(&BandwidthEstimate {
            kbps: 1,
            trend: -9.0,
            state: TrendState::Underuse,
            loss_permille: 0,
        });
        assert_eq!(clamp_lo.1, -1_000);
    }

    /// 可靠层快照增量 → 丢包率样本：重传段计入丢失、新发段+重传段计入总量；
    /// 首个窗口（`None` 由调用方给 (0,0)）、零增量与字段回退都不能 panic 或产生负值。
    #[test]
    fn loss_sample_from_reliable_snapshot_delta() {
        let base = ReliableSnapshot {
            sent_segments: 100,
            retransmitted_segments: 4,
            ..ReliableSnapshot::default()
        };
        // 一个 RTT 窗口内新发 100 段、重传 8 段 → 丢包率样本 8 / 108。
        let next = ReliableSnapshot {
            sent_segments: 200,
            retransmitted_segments: 12,
            ..base
        };
        assert_eq!(loss_sample(base, next), (8, 108));
        // 无流量（两份快照相同）：total=0，调用方喂 on_loss 后丢包率归零。
        assert_eq!(loss_sample(next, next), (0, 0));
        // 只有重传没有新数据（窗口内纯恢复）：仍能反映丢包，且 lost ≤ total。
        let retx_only = ReliableSnapshot {
            sent_segments: 200,
            retransmitted_segments: 14,
            ..next
        };
        assert_eq!(loss_sample(next, retx_only), (2, 2));
        // 字段「倒退」（Relaxed 独立读取或切换后第一份）不能 panic。
        let regressed = ReliableSnapshot {
            sent_segments: 50,
            retransmitted_segments: 1,
            ..base
        };
        assert_eq!(loss_sample(next, regressed), (0, 0));
    }

    // ───────────────── 常驻解码线程 rt-decode（P1-4） ─────────────────

    /// 记录每次 `decode` 所在线程（`ThreadId` + 线程名）的假解码器工厂。
    ///
    /// `panic_at` 为 `Some(n)` 时第 n 次（全局计数、0 起算）`decode` 调用 panic，模拟平台解码器。
    #[derive(Debug)]
    struct DecodeThreadProbeFactory {
        records: Arc<Mutex<Vec<(std::thread::ThreadId, Option<String>)>>>,
        decode_calls: Arc<std::sync::atomic::AtomicUsize>,
        panic_at: Option<usize>,
        created: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl VideoDecoderFactory for DecodeThreadProbeFactory {
        fn codec(&self) -> CodecId {
            CodecId::H264
        }

        fn create(&self) -> RemoteResult<Box<dyn VideoDecoderApi>> {
            self.created.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(DecodeThreadProbeDecoder {
                records: Arc::clone(&self.records),
                decode_calls: Arc::clone(&self.decode_calls),
                panic_at: self.panic_at,
            }))
        }
    }

    /// 记录调用线程、可按需 panic 的假解码器。
    struct DecodeThreadProbeDecoder {
        records: Arc<Mutex<Vec<(std::thread::ThreadId, Option<String>)>>>,
        decode_calls: Arc<std::sync::atomic::AtomicUsize>,
        panic_at: Option<usize>,
    }

    impl VideoDecoderApi for DecodeThreadProbeDecoder {
        fn decode(
            &mut self,
            _data: &[u8],
        ) -> RemoteResult<Option<crate::video::DecodedVideoFrame>> {
            let call = self.decode_calls.fetch_add(1, Ordering::SeqCst);
            self.records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((
                    std::thread::current().id(),
                    std::thread::current().name().map(str::to_owned),
                ));
            assert!(
                self.panic_at != Some(call),
                "模拟平台解码器在 rt-decode 线程内 panic（第 {call} 次 decode）"
            );
            Ok(Some(crate::video::DecodedVideoFrame {
                width: 2,
                height: 2,
                rgba: vec![0_u8; 2 * 2 * 4],
                nv12: None,
            }))
        }
    }

    /// 多帧解码始终落在同一条具名 `rt-decode` 常驻 OS 线程上，绝不在 tokio/测试线程执行。
    #[tokio::test]
    async fn decode_runs_on_one_dedicated_rt_decode_thread_across_frames() {
        let sink = Arc::new(SeqSink::default());
        let records = Arc::new(Mutex::new(Vec::new()));
        let decode_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory: Arc<dyn VideoDecoderFactory> = Arc::new(DecodeThreadProbeFactory {
            records: Arc::clone(&records),
            decode_calls: Arc::clone(&decode_calls),
            panic_at: None,
            created: Arc::clone(&created),
        });
        let (queue, _notices, _shared, cancel, task) =
            spawn_decode_loop(Arc::clone(&sink), factory);
        let caller_thread = std::thread::current().id();

        queue.push(DecodeJob::SelectCodec(CodecId::H264));
        queue.push(packet(1, true));
        for seq in 2..=5_u64 {
            queue.push(packet(seq, false));
        }
        // 关闭队列：解码任务把 5 帧全部解完后自行退出（确定性等待，无需轮询呈现节流）。
        queue.close();
        tokio::time::timeout(WAIT, task)
            .await
            .expect("解码任务应及时排空并退出")
            .expect("解码任务不应 panic");
        cancel.cancel();

        assert_eq!(decode_calls.load(Ordering::SeqCst), 5);
        assert_eq!(
            created.load(Ordering::SeqCst),
            1,
            "多帧复用同一个解码器实例（不因线程归属变化而重建）"
        );
        let records = records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(records.len(), 5, "每次 decode 都应记录到调用线程");
        let decode_thread = records[0].0;
        for (id, name) in &records {
            assert_eq!(*id, decode_thread, "多帧 decode 必须在同一条常驻线程上");
            assert_eq!(name.as_deref(), Some("rt-decode"));
            assert_ne!(*id, caller_thread, "解码不得在 tokio/测试线程上执行");
        }
    }

    /// `decode` 在线程内 panic：`catch_unwind` 兜住并回传失败，走既有「解码失败重建」路径
    /// （解码器丢弃、上报断链等下一张关键帧）；线程保持存活，重建后仍在这条 `rt-decode` 线程解码。
    #[tokio::test]
    async fn decode_panic_rebuilds_decoder_and_keeps_rt_decode_thread() {
        let sink = Arc::new(SeqSink::default());
        let records = Arc::new(Mutex::new(Vec::new()));
        let decode_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory: Arc<dyn VideoDecoderFactory> = Arc::new(DecodeThreadProbeFactory {
            records: Arc::clone(&records),
            decode_calls: Arc::clone(&decode_calls),
            panic_at: Some(0),
            created: Arc::clone(&created),
        });
        let (queue, mut notices, _shared, cancel, task) =
            spawn_decode_loop(Arc::clone(&sink), factory);

        queue.push(DecodeJob::SelectCodec(CodecId::H264));
        queue.push(packet(1, true));
        let broken = tokio::time::timeout(WAIT, async {
            loop {
                match notices.recv().await {
                    Some(DecodeNotice::Broken { display, reason }) => return (display, reason),
                    Some(DecodeNotice::Satisfied) => {}
                    None => panic!("通知通道不应关闭"),
                }
            }
        })
        .await
        .expect("panic 应经解码失败路径上报断链");
        assert_eq!(broken, (0, KeyframeReason::DecodeError));
        assert_eq!(
            created.load(Ordering::SeqCst),
            1,
            "panic 后不立刻重建实例，等下一张关键帧"
        );
        assert!(sink.presented().is_empty(), "panic 的帧不得上屏");

        // 下一张关键帧：重建解码器并正常解码（线程仍是 panic 前那一条）。
        queue.push(packet(2, true));
        let ok = tokio::time::timeout(WAIT, async {
            loop {
                if !sink.presented().is_empty() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("关键帧应重建解码器并出帧");
        assert!(ok);
        assert_eq!(sink.presented(), vec![2], "恢复后只呈现新关键帧");
        assert_eq!(
            created.load(Ordering::SeqCst),
            2,
            "关键帧到达后才重建解码器实例"
        );
        let records = records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(records.len(), 2, "一次 panic 调用 + 一次成功调用");
        assert_eq!(
            records[0].0, records[1].0,
            "panic 后 rt-decode 线程必须存活并继续接单"
        );
        assert_eq!(records[0].1.as_deref(), Some("rt-decode"));
        assert_eq!(records[1].1.as_deref(), Some("rt-decode"));

        cancel.cancel();
        let _ = tokio::time::timeout(WAIT, task).await;
    }

    /// 常驻解码线程的收尾与通道断开恢复：`shutdown` 能 join 回收空闲的 `rt-decode` 线程；
    /// 投递端断开后再次 `submit` 会自动重建新线程并成功解码（不会卡在已死的通道上）。
    #[tokio::test]
    async fn decode_worker_shutdown_joins_idle_thread_and_resubmits_after_disconnect() {
        let records = Arc::new(Mutex::new(Vec::new()));
        let decode_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory = DecodeThreadProbeFactory {
            records: Arc::clone(&records),
            decode_calls: Arc::clone(&decode_calls),
            panic_at: None,
            created: Arc::clone(&created),
        };

        // ① 首次投递按需起线程；单次调用成功后 shutdown 应能 join 回收（空闲线程立即退出）。
        let mut worker = DecodeWorker::new();
        let rx = worker
            .submit(factory.create().expect("应能创建解码器"), vec![1, 2, 3])
            .expect("应能投递到 rt-decode");
        match rx.await.expect("应收到回执") {
            DecodeReply::Done {
                decoder, result, ..
            } => {
                assert!(result.is_ok(), "正常 decode 应成功");
                drop(decoder);
            }
            DecodeReply::Failed(err) => panic!("不应失败：{err}"),
        }
        assert!(
            worker.shutdown(),
            "会话收尾应能 join 回收空闲的 rt-decode 线程"
        );

        // ② 模拟投递通道断开（线程随之退出）：再次投递必须自动重建新线程并成功解码。
        let mut detached = DecodeWorker::new();
        let rx = detached
            .submit(factory.create().expect("应能创建解码器"), vec![4, 5, 6])
            .expect("应能投递到 rt-decode");
        match rx.await.expect("应收到回执") {
            DecodeReply::Done { result, .. } => assert!(result.is_ok()),
            DecodeReply::Failed(err) => panic!("不应失败：{err}"),
        }
        detached.tx = None; // 丢弃投递端 = 关闭通道，旧线程退出
        let rx = detached
            .submit(factory.create().expect("应能创建解码器"), vec![7, 8, 9])
            .expect("通道断开后应自动重建线程");
        match rx.await.expect("应收到回执") {
            DecodeReply::Done { result, .. } => assert!(result.is_ok()),
            DecodeReply::Failed(err) => panic!("重建后的线程不应失败：{err}"),
        }
        assert!(detached.shutdown(), "重建的线程同样应被 join 回收");

        let records = records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(records.len(), 3);
        for (_, name) in &records {
            assert_eq!(name.as_deref(), Some("rt-decode"));
        }
        assert_ne!(
            records[1].0, records[2].0,
            "通道断开重建后应是一条新的常驻线程（旧线程已退出）"
        );
    }
}
