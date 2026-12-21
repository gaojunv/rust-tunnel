//! 控制器侧带宽/QoS 采样：带宽估计字段映射、到达样本、丢包率与可靠层增量。

use super::{Duration, Instant, ReliableSnapshot};
use crate::bw::{BandwidthEstimate, BandwidthEstimator, TrendState};
use crate::session::{QOS_TREND_NORMAL, QOS_TREND_OVERUSE, QOS_TREND_UNDERUSE};
use crate::stats::TransportStats;
use tracing::debug;

/// 传输层带宽估计样本允许的**相对**时钟漂移上限（微秒，600 s）。
///
/// `capture_ts_us`（被控端进程内单调时钟）与本端 [`now_us`]（本端进程内单调时钟）是**两个
/// 独立时钟**、起点不同，绝对值之差没有意义（两端进程寿命可差几小时到几天），所以这里只看
/// 相邻样本的**间隔差** `(本端间隔 − 对端间隔)`。超过它说明对端时钟被重置、时间戳单位错位
/// 或包本身异常：跳过该样本（不喂估计器），但仍把基准挪到该样本——否则后续每个正常样本都会
/// 带着同一个跳变被一直拒绝（估计器停摆 600 s）。
pub(super) const BW_SAMPLE_MAX_DRIFT_US: i64 = 600_000_000;

/// 把传输层 [`BandwidthEstimate`] 映射成 `QosFeedback` 的四个扩展字段
/// `(bw_kbps, trend_permille, trend_state, loss_permille)`。
///
/// `trend` 在 [`crate::bw`] 里已钳在 `[-1, 1]`，这里再乘 1000 四舍五入并钳一次，保证落在
/// `i16` 内；状态编码见 [`QOS_TREND_NORMAL`] / [`QOS_TREND_OVERUSE`] / [`QOS_TREND_UNDERUSE`]。
/// 估计器尚无样本时 `estimate()` 恒为全零 → 四个字段全零（线上「无估计」哨兵）。
#[must_use]
pub(super) fn feedback_bandwidth_fields(est: &BandwidthEstimate) -> (u32, i16, u8, u16) {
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
pub(super) fn bandwidth_sample(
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
pub(super) fn feed_bandwidth_sample(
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
pub(super) fn loss_sample(prev: ReliableSnapshot, now: ReliableSnapshot) -> (u32, u32) {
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

pub(super) fn transport_delta(prev: ReliableSnapshot, now: ReliableSnapshot) -> TransportStats {
    let delta = |now: u64, prev: u64| u32::try_from(now.saturating_sub(prev)).unwrap_or(u32::MAX);
    TransportStats {
        rto: delta(now.rto_timeouts, prev.rto_timeouts),
        fast_retransmit: delta(now.fast_retransmits, prev.fast_retransmits),
        out_of_order: delta(now.out_of_order_segments, prev.out_of_order_segments),
        duplicate: delta(now.duplicate_segments, prev.duplicate_segments),
        out_of_window: delta(now.out_of_window_drops, prev.out_of_window_drops),
    }
}

/// 控制器主循环的 QoS/带宽采样状态（原先散落在主循环里的 ~18 个窗口变量）。
///
/// 收拢成结构体后，视频包/补丁到达处理与每秒 QoS 反馈可以按 `&mut QosSampler` 整体传递，
/// 不必逐项传引用；字段语义与原主循环局部变量逐一对应。
pub(super) struct QosSampler {
    /// 传输层带宽估计（W1-4；v14 起随每条 `QosFeedback` 上报被控端）：对每个收到的画面包
    /// （视频包 / 补丁批）喂 `(被控端 capture_ts_us, 本端到达 now_us)`。
    pub(super) bw_estimator: BandwidthEstimator,
    /// 上一个被检视样本的时间戳对（做相对时钟漂移防护）。
    pub(super) bw_last_sample: Option<(i64, i64)>,
    /// 只在带宽估计趋势状态变化时打日志。
    pub(super) bw_last_state: TrendState,
    /// QoS 窗口内收到的画面字节数（算收码率）。
    pub(super) recv_bytes: u64,
    /// 累计收到的画面字节数（**不随 1 s 统计窗口清零**）：给每一条 `QosFeedback` 算收码率。
    pub(super) recv_bytes_total: u64,
    /// 上一条 `QosFeedback` 发出时刻。
    ///
    /// 被控端的 `sent_kbps` 窗口是「上一条反馈 → 本条反馈」（见 controlled.rs 的
    /// `advance_meter`）。控制器这边的 `recv_kbps` 必须用**同一个窗口**才能比较，否则
    /// 即时反馈（150 ms 间隔）与 1 s 节拍的窗口口径不同，投递率/排空判据都会算错。
    pub(super) feedback_sent_at: Instant,
    /// 上一条 `QosFeedback` 发出时的 `recv_bytes_total`。
    pub(super) feedback_recv_bytes: u64,
    /// 上一条积压触发的即时 `QosFeedback` 时刻（限频用）。
    pub(super) last_urgent_feedback: Option<Instant>,
    /// 本窗口收到的视频包数。
    pub(super) window_packets: u32,
    /// 本窗口丢弃的视频包数（含等待 IDR 时主动丢掉的 P 帧与队列满）。
    pub(super) window_dropped: u32,
    /// 等待关键帧期间丢弃的 P 帧数（只进延迟诊断日志，不进 `SessionStats`）。
    pub(super) window_drop_awaiting: u32,
    /// 队列满丢弃的视频帧数（只进延迟诊断日志，`flushed` 是它的子集）。
    pub(super) window_drop_queue_full: u32,
    /// 队列满时被**截断丢掉**的旧帧数（按参考链截断，见 [`flush_keep`]）。
    pub(super) window_flushed: u32,
    /// 当前 QoS 统计窗口起始时刻。
    pub(super) qos_window_start: Instant,
    /// 上一个视频包的到达时刻（帧到达抖动 A5）。
    pub(super) last_packet_at: Option<Instant>,
    /// 再上一个视频包到达间隔（帧到达抖动 A5）。
    pub(super) prev_packet_interval: Option<Duration>,
    /// 本窗口的到达间隔抖动累加（微秒）。
    pub(super) jitter_sum_us: u64,
    /// 本窗口的抖动样本数。
    pub(super) jitter_samples: u32,
    /// 最近一次可信 RTT（毫秒）：填进 `QosFeedback`。无样本时为 0（闭环此时按「未知」处理，
    /// 不会误判为健康——`0 < fast_threshold` 但队列非空时仍可能判拥塞）。
    pub(super) last_rtt_ms: Option<u32>,
}

impl QosSampler {
    /// 新建一份干净采样状态（与原主循环局部变量初始化一一对应）。
    pub(super) fn new() -> Self {
        Self {
            bw_estimator: BandwidthEstimator::new(),
            bw_last_sample: None,
            bw_last_state: TrendState::Normal,
            recv_bytes: 0,
            recv_bytes_total: 0,
            feedback_sent_at: Instant::now(),
            feedback_recv_bytes: 0,
            last_urgent_feedback: None,
            window_packets: 0,
            window_dropped: 0,
            window_drop_awaiting: 0,
            window_drop_queue_full: 0,
            window_flushed: 0,
            qos_window_start: Instant::now(),
            last_packet_at: None,
            prev_packet_interval: None,
            jitter_sum_us: 0,
            jitter_samples: 0,
            last_rtt_ms: None,
        }
    }
}
