//! 延迟梯度带宽估计（W1-4，GCC Trendline 简化版）。
//!
//! 本模块是**纯逻辑状态机**：不读系统时钟、不依赖平台，所有时间口径都来自调用方传入的
//! 微秒时间戳，因此在单测与 paused-time 运行时（如 tokio `start_paused`）下都是确定性的。
//!
//! # 两个组件
//!
//! - [`TrendlineEstimator`]：对最近 [`TREND_WINDOW_SAMPLES`]（20）个包样本做最小二乘拟合，
//!   得到「排队时延随时间的变化率」——延迟梯度 `trend ∈ [-1, 1]`——以及带滞回的
//!   [`TrendState`]（[`TrendState::Normal`] / [`TrendState::Overuse`] /
//!   [`TrendState::Underuse`]）。
//!
//!   拟合量取**延迟增量对到达时间**的斜率：每个被接受的相邻包样本贡献
//!   `delay_delta = (recv_delta - send_delta)`（µs），窗口内累积成「相对窗口起点的排队时延」，
//!   再对到达时间做最小二乘。斜率本身无量纲（µs/µs）：
//!   - 稳态（到达间隔 = 发送间隔）→ 排队时延不变 → `trend ≈ 0`；
//!   - 队列开始累积（到达间隔 > 发送间隔）→ `trend > 0`，越过
//!     [`OVERUSE_TREND_THRESHOLD`]（0.1 ≈ 排队时延每秒涨 100 ms）判
//!     [`TrendState::Overuse`]；
//!   - 队列排空（到达间隔 < 发送间隔）→ `trend < 0`，低于 [`UNDERUSE_TREND_THRESHOLD`]
//!     判 [`TrendState::Underuse`]。
//!
//!   相比「到达间隔 vs 发送间隔」的直接回归，这个口径在**等间隔发送**（发送间隔方差为 0）
//!   时不会退化，且数值上只累积窗口内的相对量（驱逐旧点时重新居中），长时间运行不漂移。
//!
//! - [`BandwidthEstimator`]：把趋势线与「最近 [`THROUGHPUT_WINDOW_US`]（500 ms）窗口的
//!   确认吞吐（到达字节 / 到达时间）」合成带宽估计 [`BandwidthEstimate`]：
//!   - 过载（[`TrendState::Overuse`]）：进入过载**立刻**乘性降一次，之后每
//!     [`ADJUST_INTERVAL_US`]（100 ms）再 ×[`OVERUSE_DECREASE_FACTOR`]（0.85）；
//!   - 正常/排空：每 100 ms 加性升 ×[`NORMAL_INCREASE_FACTOR`]（1.08），且不超过实测吞吐的
//!     [`NORMAL_MEASURED_HEADROOM`]（1.15 倍）——排空后回升不过冲；
//!   - 丢包（[`BandwidthEstimator::on_loss`]）：丢包率超过 10%（100‰）时把估计值钳到实测
//!     吞吐以内，并暂停加性上升，直到丢包回落。
//!
//! # 乱序 / 回绕 / 空闲防护
//!
//! - **乱序包**（发送或到达时间不前进）：忽略该样本，不更新基准、不进窗口；
//! - **时钟回绕或重置**（时间戳差溢出 `i64`，或单次倒退超过
//!   [`CLOCK_REWIND_RESET_US`]）：清空窗口、以该包为新原点继续估计（[`BandwidthEstimator`]
//!   保留已收敛的带宽值——时钟问题不代表链路容量变化）；
//! - **空闲/暂停后的第一包**（发送间隔超过 [`MAX_SEND_GAP_US`]）：只挪动基准、不贡献延迟
//!   增量，避免把暂停时长当成排队；
//! - 单个样本的延迟增量钳在 ±[`MAX_SAMPLE_DELAY_DELTA_US`]，防止异常停顿把回归斜率拉爆。

use std::collections::VecDeque;

/// 趋势线滑动窗口的样本数（约 20 个）。
///
/// 20 个样本在 10 ms 包间隔下覆盖 200 ms 历史：既足够平滑单包抖动，又能让「队列开始累积」
/// 在 3–5 个新样本内把拟合斜率抬过过载阈值。
pub const TREND_WINDOW_SAMPLES: usize = 20;

/// 判定 [`TrendState::Overuse`] 的延迟梯度阈值（µs 延迟 / µs 时间）。
///
/// `0.1` 表示排队时延正以「时间流速」的 10% 增长，即约 100 ms/s。
pub const OVERUSE_TREND_THRESHOLD: f32 = 0.1;

/// 判定 [`TrendState::Underuse`] 的延迟梯度阈值（负值：排队在缩短）。
pub const UNDERUSE_TREND_THRESHOLD: f32 = -0.1;

/// 退出过载/排空的滞回阈值：进入后要等 `trend` 回落到 `|trend| <= 它` 才回
/// [`TrendState::Normal`]。
const TREND_EXIT_THRESHOLD: f32 = 0.05;

/// 窗口内少于这么多点时不回归（`trend` 恒为 0、状态 [`TrendState::Normal`]）。
const MIN_TREND_SAMPLES: usize = 4;

/// 相邻两包的发送间隔超过它视为「空闲/暂停后的第一包」：只更新基准、不进窗口。
const MAX_SEND_GAP_US: i64 = 1_000_000;

/// 时间戳单次后退超过它视为时钟重置/回绕（而不是乱序包），重置追踪状态。
const CLOCK_REWIND_RESET_US: i64 = 1_000_000;

/// 单个样本的延迟增量上限（微秒）。
const MAX_SAMPLE_DELAY_DELTA_US: i64 = 5_000_000;

/// 线性回归分母（`Σ(t - t̄)²`）低于它认为时间轴退化（所有到达时间相同），斜率记 0。
const MIN_REGRESSION_DENOMINATOR: f64 = 1.0;

/// 延迟趋势分类（带滞回）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrendState {
    /// 排队时延平稳（`trend` 未越过阈值）。
    #[default]
    Normal,
    /// 排队正在形成/加深（`trend > ` [`OVERUSE_TREND_THRESHOLD`]）。
    Overuse,
    /// 排队正在排空（`trend < ` [`UNDERUSE_TREND_THRESHOLD`]）。
    Underuse,
}

/// 窗口内的一个样本点：相对窗口起点的到达时间与累积排队时延（微秒）。
#[derive(Debug, Clone, Copy)]
struct DelayPoint {
    /// 相对窗口起点的到达时间（微秒）。
    time_us: i64,
    /// 相对窗口起点的累积排队时延（微秒）。
    delay_us: i64,
}

/// 延迟梯度估计器（GCC Trendline 简化版）。
///
/// 输入按到达顺序的包样本 `(send_ts_us, recv_ts_us)`（微秒时间戳，必须来自同一单调时钟；
/// 乱序/回绕见模块文档的防护规则），用滑动窗口最小二乘拟合延迟梯度。
///
/// ```
/// use rust_tunnel_remote::bw::{TrendState, TrendlineEstimator};
///
/// let mut trendline = TrendlineEstimator::new();
/// let mut send_us = 0_i64;
/// let mut recv_us = 0_i64;
/// for _ in 0..25 {
///     trendline.on_sample(send_us, recv_us);
///     send_us += 10_000;
///     recv_us += 10_000;
/// }
/// assert_eq!(trendline.state(), TrendState::Normal);
/// ```
#[derive(Debug, Clone)]
pub struct TrendlineEstimator {
    /// 滑动窗口（按到达顺序）。
    window: VecDeque<DelayPoint>,
    /// 上一个被接受样本的发送时间戳（微秒）。
    last_send_us: Option<i64>,
    /// 上一个被接受样本的到达时间戳（微秒）。
    last_recv_us: Option<i64>,
    /// 最近一次回归得到的延迟梯度，钳在 `[-1, 1]`。
    trend: f32,
    /// 带滞回的趋势状态。
    state: TrendState,
}

impl Default for TrendlineEstimator {
    fn default() -> Self {
        Self::new()
    }
}

impl TrendlineEstimator {
    /// 构造一个空估计器（状态 [`TrendState::Normal`]、`trend = 0`）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            window: VecDeque::with_capacity(TREND_WINDOW_SAMPLES),
            last_send_us: None,
            last_recv_us: None,
            trend: 0.0,
            state: TrendState::Normal,
        }
    }

    /// 喂入一个按到达顺序的包样本（发送时间戳、到达时间戳，单位微秒）。
    ///
    /// - 首个样本只建立基准；
    /// - 乱序/重复样本（发送或到达时间不前进）被忽略；
    /// - 时间戳差溢出 `i64` 或单次倒退超过 [`CLOCK_REWIND_RESET_US`] 视为回绕/时钟重置：
    ///   清空窗口并以本样本为新原点；
    /// - 发送间隔超过 [`MAX_SEND_GAP_US`] 视为空闲/暂停后的第一包：只挪基准、不进窗口。
    pub fn on_sample(&mut self, send_ts_us: i64, recv_ts_us: i64) {
        let Some((last_send, last_recv)) = self.last_send_us.zip(self.last_recv_us) else {
            self.reset_to(send_ts_us, recv_ts_us);
            return;
        };
        let (Some(send_delta), Some(recv_delta)) = (
            send_ts_us.checked_sub(last_send),
            recv_ts_us.checked_sub(last_recv),
        ) else {
            // 时间戳回绕（差溢出 i64）：清窗口，以本包为新纪元。
            self.reset_to(send_ts_us, recv_ts_us);
            return;
        };
        if send_delta <= 0 || recv_delta <= 0 {
            // 大幅倒退 = 时钟重置/回绕；小幅倒退 = 乱序包（忽略，不动基准）。
            if send_delta < -CLOCK_REWIND_RESET_US || recv_delta < -CLOCK_REWIND_RESET_US {
                self.reset_to(send_ts_us, recv_ts_us);
            }
            return;
        }
        self.last_send_us = Some(send_ts_us);
        self.last_recv_us = Some(recv_ts_us);
        if send_delta > MAX_SEND_GAP_US {
            // 空闲/暂停后的第一包：间隔不代表发送节奏，只把基准挪到本包。
            return;
        }

        let delay_delta = recv_delta
            .saturating_sub(send_delta)
            .clamp(-MAX_SAMPLE_DELAY_DELTA_US, MAX_SAMPLE_DELAY_DELTA_US);
        let (time_us, delay_us) = match self.window.back() {
            Some(last) => (
                last.time_us.saturating_add(recv_delta),
                last.delay_us.saturating_add(delay_delta),
            ),
            // 窗口起点作为相位基准：第一对只定原点，不贡献延迟增量。
            None => (0, 0),
        };
        self.window.push_back(DelayPoint { time_us, delay_us });
        while self.window.len() > TREND_WINDOW_SAMPLES {
            self.window.pop_front();
        }
        // 驱逐旧点后重新居中：只保留窗口内的相对量，长时间运行数值不漂移。
        if let Some(front) = self.window.front().copied() {
            for point in &mut self.window {
                point.time_us = point.time_us.saturating_sub(front.time_us);
                point.delay_us = point.delay_us.saturating_sub(front.delay_us);
            }
        }
        self.recompute();
    }

    /// 当前延迟梯度（`[-1, 1]`；正值 = 排队增长）。尚无足够样本时为 `0.0`。
    #[must_use]
    pub fn trend(&self) -> f32 {
        self.trend
    }

    /// 当前趋势状态（带滞回，见 [`TrendState`]）。
    #[must_use]
    pub fn state(&self) -> TrendState {
        self.state
    }

    /// 清空窗口、时间基准与状态（回到初始 `Normal` / `trend = 0`）。
    pub fn reset(&mut self) {
        self.window.clear();
        self.last_send_us = None;
        self.last_recv_us = None;
        self.trend = 0.0;
        self.state = TrendState::Normal;
    }

    /// 清空追踪并以给定样本为新原点。
    fn reset_to(&mut self, send_ts_us: i64, recv_ts_us: i64) {
        self.reset();
        self.last_send_us = Some(send_ts_us);
        self.last_recv_us = Some(recv_ts_us);
    }

    /// 对当前窗口做最小二乘回归并推进状态机。
    fn recompute(&mut self) {
        let count = self.window.len();
        if count < MIN_TREND_SAMPLES {
            self.update_state(0.0);
            return;
        }
        let count_f = f64::from(u32::try_from(count).unwrap_or(u32::MAX));
        let mut sum_time = 0.0_f64;
        let mut sum_delay = 0.0_f64;
        for point in &self.window {
            sum_time += integer_to_f64(point.time_us);
            sum_delay += integer_to_f64(point.delay_us);
        }
        let mean_time = sum_time / count_f;
        let mean_delay = sum_delay / count_f;
        let mut numerator = 0.0_f64;
        let mut denominator = 0.0_f64;
        for point in &self.window {
            let dt = integer_to_f64(point.time_us) - mean_time;
            let dd = integer_to_f64(point.delay_us) - mean_delay;
            numerator = dt.mul_add(dd, numerator);
            denominator = dt.mul_add(dt, denominator);
        }
        let slope = if denominator > MIN_REGRESSION_DENOMINATOR {
            numerator / denominator
        } else {
            0.0
        };
        self.update_state(trend_to_f32(slope));
    }

    /// 写入新梯度并按滞回阈值更新状态。
    fn update_state(&mut self, raw_trend: f32) {
        self.trend = raw_trend;
        self.state = match self.state {
            TrendState::Normal => {
                if raw_trend > OVERUSE_TREND_THRESHOLD {
                    TrendState::Overuse
                } else if raw_trend < UNDERUSE_TREND_THRESHOLD {
                    TrendState::Underuse
                } else {
                    TrendState::Normal
                }
            }
            TrendState::Overuse => {
                if raw_trend > TREND_EXIT_THRESHOLD {
                    TrendState::Overuse
                } else if raw_trend < UNDERUSE_TREND_THRESHOLD {
                    TrendState::Underuse
                } else {
                    TrendState::Normal
                }
            }
            TrendState::Underuse => {
                if raw_trend < -TREND_EXIT_THRESHOLD {
                    TrendState::Underuse
                } else if raw_trend > OVERUSE_TREND_THRESHOLD {
                    TrendState::Overuse
                } else {
                    TrendState::Normal
                }
            }
        };
    }
}

/// 带宽估计的快照。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct BandwidthEstimate {
    /// 估计的可交付带宽（kbps）；`0` = 尚无足够样本（调用方应忽略/保持现状）。
    pub kbps: u32,
    /// 当前延迟梯度（`[-1, 1]`，正值 = 排队增长）。
    pub trend: f32,
    /// 当前趋势状态（见 [`TrendState`]）。
    pub state: TrendState,
    /// 最近一次 [`BandwidthEstimator::on_loss`] 上报的丢包率（千分比，1000 = 100%）。
    pub loss_permille: u16,
}

/// 吞吐滑动窗口长度（微秒）：窗口内到达的字节数 / 覆盖的到达时间。
const THROUGHPUT_WINDOW_US: i64 = 500_000;

/// 计算实测吞吐所需的最小窗口跨度（微秒）：样本太稀疏时宁可返回「无样本」。
const MIN_THROUGHPUT_SPAN_US: i64 = 100_000;

/// 估计值调整的最小间隔（微秒，按到达时间计）。
const ADJUST_INTERVAL_US: i64 = 100_000;

/// 过载时每次调整的乘性下降因子（×0.85）。
const OVERUSE_DECREASE_FACTOR: f64 = 0.85;

/// 正常/排空时每次调整的加性上升因子（每 100 ms +8%）。
const NORMAL_INCREASE_FACTOR: f64 = 1.08;

/// 正常/排空时允许高出实测吞吐的余量（1.15 = +15%）：排空后回升不过冲，稳态误差在 ±20% 内。
const NORMAL_MEASURED_HEADROOM: f64 = 1.15;

/// 丢包率上限钳制阈值（千分比）：100‰ = 10%。
const LOSS_CLAMP_PERMILLE: u16 = 100;

/// 估计值下限（kbps）。
const MIN_ESTIMATE_KBPS: u32 = 100;

/// 估计值上限（kbps）。
const MAX_ESTIMATE_KBPS: u32 = 100_000;

/// 吞吐窗口内的一个到达样本。
#[derive(Debug, Clone, Copy)]
struct ReceivedSample {
    /// 到达时间戳（微秒）。
    recv_ts_us: i64,
    /// 包字节数。
    size_bytes: u32,
}

/// 延迟梯度 + 实测吞吐的带宽估计状态机。
///
/// 每个到达包调用一次 [`Self::on_packet`]，返回当前 [`BandwidthEstimate`]；丢包用
/// [`Self::on_loss`] 注入（按统计周期调用即可）。所有时间口径都来自传入的到达时间戳
/// （微秒），不读系统时钟。
///
/// 调整节拍：内部每 [`ADJUST_INTERVAL_US`]（100 ms 到达时间）最多调整一次估计值；但趋势线
/// **刚进入过载**时立即降一次，保证队列开始累积后 3–5 个样本内就能压低估计。
///
/// ```
/// use rust_tunnel_remote::bw::{BandwidthEstimator, TrendState};
///
/// let mut bw = BandwidthEstimator::new();
/// let mut est = bw.estimate();
/// for i in 0..150_i64 {
///     let send = i * 10_000;
///     // 忽略链路串行化时延的简化样本：每 10 ms 到达 12.5 KB（≈ 10 Mbps）。
///     est = bw.on_packet(send, send + 2_500, 12_500);
/// }
/// assert!((8_000..=12_000).contains(&est.kbps));
/// assert_eq!(est.state, TrendState::Normal);
/// ```
#[derive(Debug, Clone)]
pub struct BandwidthEstimator {
    /// 延迟梯度估计器。
    trendline: TrendlineEstimator,
    /// 最近吞吐窗口的到达样本（按到达顺序）。
    window: VecDeque<ReceivedSample>,
    /// 窗口内字节总数。
    window_bytes: u64,
    /// 上一个被接受样本的到达时间（微秒）。
    last_recv_us: Option<i64>,
    /// 当前带宽估计（kbps）；`0` = 尚未初始化。
    kbps: u32,
    /// 上一次调整估计值的到达时间（微秒）。
    last_adjust_us: Option<i64>,
    /// 上一个包处理后的趋势状态（用于识别「刚进入过载」）。
    last_trend_state: TrendState,
    /// 最近一次 `on_loss` 上报的丢包率（千分比）。
    loss_permille: u16,
}

impl Default for BandwidthEstimator {
    fn default() -> Self {
        Self::new()
    }
}

impl BandwidthEstimator {
    /// 构造一个空估计器（`kbps = 0`、状态 `Normal`、丢包 `0`）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            trendline: TrendlineEstimator::new(),
            window: VecDeque::new(),
            window_bytes: 0,
            last_recv_us: None,
            kbps: 0,
            last_adjust_us: None,
            last_trend_state: TrendState::Normal,
            loss_permille: 0,
        }
    }

    /// 喂入一个到达的包样本（发送时间戳、到达时间戳，单位微秒；包字节数），返回当前估计。
    ///
    /// - 乱序包（到达时间不前进）：忽略并返回上一快照；
    /// - 时钟回绕/大幅倒退（差溢出 `i64` 或倒退超过 [`CLOCK_REWIND_RESET_US`]）：清空窗口与
    ///   趋势线、保留已收敛的 `kbps`，以本包为新纪元；
    /// - 到达间隔超过吞吐窗口的旧样本被自动驱逐；窗口跨度不足
    ///   [`MIN_THROUGHPUT_SPAN_US`] 时实测吞吐视为「无样本」。
    pub fn on_packet(
        &mut self,
        send_ts_us: i64,
        recv_ts_us: i64,
        size_bytes: u32,
    ) -> BandwidthEstimate {
        match self.last_recv_us {
            None => {}
            Some(last) => match recv_ts_us.checked_sub(last) {
                Some(delta) if delta > 0 => {}
                // 小幅倒退 = 乱序包：整包忽略，快照不变。
                Some(delta) if delta >= -CLOCK_REWIND_RESET_US => return self.estimate(),
                // 回绕或大幅倒退：重置追踪窗口（保留 kbps，时钟问题不代表容量变化）。
                _ => self.reset_tracking(),
            },
        }
        self.last_recv_us = Some(recv_ts_us);
        self.trendline.on_sample(send_ts_us, recv_ts_us);

        // 吞吐窗口：按到达时间保留最近 THROUGHPUT_WINDOW_US 的字节。
        self.window.push_back(ReceivedSample {
            recv_ts_us,
            size_bytes,
        });
        self.window_bytes = self.window_bytes.saturating_add(u64::from(size_bytes));
        while let Some(front) = self.window.front().copied() {
            if recv_ts_us.saturating_sub(front.recv_ts_us) > THROUGHPUT_WINDOW_US {
                self.window.pop_front();
                self.window_bytes = self
                    .window_bytes
                    .saturating_sub(u64::from(front.size_bytes));
            } else {
                break;
            }
        }

        // 首次拿到有效吞吐时用它初始化；丢包 > 10% 时钳到实测吞吐以内。
        let measured = self.measured_kbps();
        self.adopt_or_clamp(measured);

        let trend_state = self.trendline.state();
        let entering_overuse =
            trend_state == TrendState::Overuse && self.last_trend_state != TrendState::Overuse;
        let adjust_due = self
            .last_adjust_us
            .is_none_or(|last| recv_ts_us.saturating_sub(last) >= ADJUST_INTERVAL_US);
        if trend_state == TrendState::Overuse {
            // 刚进入过载立刻降一次（3–5 个样本内压低）；持续过载每 100 ms 再 ×0.85。
            if entering_overuse || adjust_due {
                self.apply_overuse();
                self.last_adjust_us = Some(recv_ts_us);
            }
        } else if adjust_due {
            // 正常/排空：每 100 ms +8%，丢包钳制期间暂停上升。
            if self.loss_permille <= LOSS_CLAMP_PERMILLE {
                self.apply_increase(measured);
            }
            self.last_adjust_us = Some(recv_ts_us);
        }
        self.last_trend_state = trend_state;
        self.estimate()
    }

    /// 上报一次丢包统计（`lost` 个丢包 / 共 `total` 个包），更新 [`BandwidthEstimate::loss_permille`]。
    ///
    /// 丢包率超过 10%（100‰）时立即把估计值钳到当前实测吞吐以内，并在丢包回落前暂停加性
    /// 上升；`total == 0` 视为无样本（丢包率清零）。
    pub fn on_loss(&mut self, lost: u32, total: u32) {
        self.loss_permille = if total == 0 {
            0
        } else {
            let raw = u64::from(lost).saturating_mul(1000) / u64::from(total);
            u16::try_from(raw.min(1000)).unwrap_or(1000)
        };
        let measured = self.measured_kbps();
        self.adopt_or_clamp(measured);
    }

    /// 当前估计快照（不喂新样本）。
    #[must_use]
    pub fn estimate(&self) -> BandwidthEstimate {
        BandwidthEstimate {
            kbps: self.kbps,
            trend: self.trendline.trend(),
            state: self.trendline.state(),
            loss_permille: self.loss_permille,
        }
    }

    /// 最近吞吐窗口的实测吞吐（kbps）；窗口跨度不足 [`MIN_THROUGHPUT_SPAN_US`] 或无字节时
    /// 返回 `None`。
    ///
    /// 口径：窗口内到达的字节数 / 这些包真实覆盖的时间。`N` 个包的时间戳只给出 `N-1` 段
    /// 间隔，首尾两个包各按「半个平均间隔」折算，故展开后的跨度取 `span × N / (N-1)`——
    /// 等间隔到达时 `N × 包长 / (N × 间隔) = 包长 / 间隔` 精确等于发送速率，没有
    /// `+1/N` 的边缘高估（短窗口下旧口径会高估 5–9%，再乘上升余量就把稳态推出 ±20%）。
    #[must_use]
    pub fn measured_kbps(&self) -> Option<u32> {
        let count = self.window.len();
        if count < 2 || self.window_bytes == 0 {
            return None;
        }
        let front = self.window.front()?;
        let back = self.window.back()?;
        let span_us = back.recv_ts_us.checked_sub(front.recv_ts_us)?;
        if span_us < MIN_THROUGHPUT_SPAN_US {
            return None;
        }
        let span = u64::try_from(span_us).ok()?;
        let count = u64::try_from(count).ok()?;
        let intervals = count.checked_sub(1)?;
        // bytes × 8 bit × 1_000_000 µs/s / 1000 bit/kbit = bytes × 8000 / span_us；
        // 再按首尾半间隔折算：×(N-1)/N。
        let numerator = self
            .window_bytes
            .saturating_mul(8_000)
            .saturating_mul(intervals);
        let denominator = span.saturating_mul(count).max(1);
        let kbps = numerator / denominator;
        u32::try_from(kbps.min(u64::from(u32::MAX))).ok()
    }

    /// 清空全部状态（窗口、趋势线、估计值、丢包），回到构造时的样子。
    pub fn reset(&mut self) {
        self.trendline.reset();
        self.window.clear();
        self.window_bytes = 0;
        self.last_recv_us = None;
        self.kbps = 0;
        self.last_adjust_us = None;
        self.last_trend_state = TrendState::Normal;
        self.loss_permille = 0;
    }

    /// 只重置追踪窗口（时钟回绕/大幅倒退时用）：保留已收敛的 `kbps`。
    fn reset_tracking(&mut self) {
        self.trendline.reset();
        self.window.clear();
        self.window_bytes = 0;
        self.last_adjust_us = None;
        self.last_trend_state = TrendState::Normal;
    }

    /// 首次有效吞吐时初始化估计值；丢包 > 10% 时把估计钳到实测吞吐以内。
    fn adopt_or_clamp(&mut self, measured: Option<u32>) {
        let Some(tp) = measured else {
            return;
        };
        let clamped = tp.clamp(MIN_ESTIMATE_KBPS, MAX_ESTIMATE_KBPS);
        let adopt = self.kbps == 0;
        let clamp_for_loss = self.loss_permille > LOSS_CLAMP_PERMILLE && self.kbps > clamped;
        if adopt || clamp_for_loss {
            self.kbps = clamped;
        }
    }

    /// 过载：乘性下降一次（×0.85）。
    fn apply_overuse(&mut self) {
        if self.kbps == 0 {
            return;
        }
        let reduced = round_to_u32(f64::from(self.kbps) * OVERUSE_DECREASE_FACTOR);
        self.kbps = reduced.clamp(MIN_ESTIMATE_KBPS, MAX_ESTIMATE_KBPS);
    }

    /// 正常/排空：加性上升一次（×1.08），且不超过实测吞吐 × 1.15（防过冲）。
    fn apply_increase(&mut self, measured: Option<u32>) {
        let Some(tp) = measured else {
            return;
        };
        if self.kbps == 0 {
            return;
        }
        let cap = round_to_u32(f64::from(tp) * NORMAL_MEASURED_HEADROOM)
            .clamp(MIN_ESTIMATE_KBPS, MAX_ESTIMATE_KBPS);
        if self.kbps >= cap {
            return;
        }
        let raised = round_to_u32(f64::from(self.kbps) * NORMAL_INCREASE_FACTOR);
        self.kbps = raised.clamp(MIN_ESTIMATE_KBPS, MAX_ESTIMATE_KBPS).min(cap);
    }
}

/// 微秒级有界整数 → `f64`（窗口内时间/延迟远小于 2^53，转换无损）。
#[expect(
    clippy::cast_precision_loss,
    reason = "窗口内时间/延迟是微秒级有界整数（远小于 2^53），转 f64 无损"
)]
fn integer_to_f64(value: i64) -> f64 {
    value as f64
}

/// 回归斜率 → 钳在 `[-1, 1]` 的 `f32` 梯度。
#[expect(
    clippy::cast_possible_truncation,
    reason = "斜率已钳制在 [-1, 1]，f64 → f32 的精度损失可忽略"
)]
fn trend_to_f32(slope: f64) -> f32 {
    slope.clamp(-1.0, 1.0) as f32
}

/// 非负 `f64` → 四舍五入的 `u32`。
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "入参已钳在 [0, u32::MAX]，四舍五入后仍落在 u32 内"
)]
fn round_to_u32(value: f64) -> u32 {
    value.clamp(0.0, f64::from(u32::MAX)).round() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用包大小：12 500 字节 = 100 kbit，在 10 ms 包间隔下正好 10 Mbps。
    const PACKET_BYTES: u32 = 12_500;

    /// 简化的 FIFO 瓶颈链路模型：按「包字节 / 容量」串行化，给出到达（排空）时间。
    struct LinkSim {
        capacity_kbps: u32,
        next_free_us: i64,
    }

    impl LinkSim {
        fn new(capacity_kbps: u32) -> Self {
            Self {
                capacity_kbps,
                next_free_us: i64::MIN / 4,
            }
        }

        fn deliver(&mut self, send_ts_us: i64, size_bytes: u32) -> i64 {
            let service_us =
                u64::from(size_bytes).saturating_mul(8_000) / u64::from(self.capacity_kbps.max(1));
            let service_us = i64::try_from(service_us).unwrap_or(i64::MAX);
            let start = send_ts_us.max(self.next_free_us);
            self.next_free_us = start.saturating_add(service_us);
            self.next_free_us
        }
    }

    /// 闭环驱动一个包：发送时刻为 `*send_us`，按当前估计值决定下一个包的发送间隔。
    fn step_packet(
        bw: &mut BandwidthEstimator,
        link: &mut LinkSim,
        send_us: &mut i64,
        pacing_kbps: &mut u32,
    ) -> BandwidthEstimate {
        let recv = link.deliver(*send_us, PACKET_BYTES);
        let latest = bw.on_packet(*send_us, recv, PACKET_BYTES);
        if latest.kbps > 0 {
            *pacing_kbps = latest.kbps;
        }
        let interval =
            u64::from(PACKET_BYTES).saturating_mul(8_000) / u64::from((*pacing_kbps).max(100));
        let interval = i64::try_from(interval.max(1)).unwrap_or(i64::MAX);
        *send_us = send_us.saturating_add(interval);
        latest
    }

    #[test]
    fn trendline_steady_stream_is_normal() {
        let mut trendline = TrendlineEstimator::new();
        for i in 0..40_i64 {
            trendline.on_sample(i * 10_000, 1_000 + i * 10_000);
        }
        assert_eq!(trendline.state(), TrendState::Normal);
        let trend = trendline.trend();
        assert!(trend.abs() < 1e-3, "稳态延迟梯度应为 0，实际 {trend}");
    }

    #[test]
    fn trendline_queue_growth_flags_overuse_within_five_samples() {
        let mut trendline = TrendlineEstimator::new();
        let mut send_us = 0_i64;
        let mut recv_us = 0_i64;
        // 稳态：发送间隔 = 到达间隔（10 ms）。
        for _ in 0..25 {
            trendline.on_sample(send_us, recv_us);
            send_us += 10_000;
            recv_us += 10_000;
        }
        assert_eq!(trendline.state(), TrendState::Normal);

        // 队列开始累积：发送每 2.5 ms 一包，链路仍按 10 ms 排出一包（到达间隔 10 ms）。
        let mut first_overuse = None;
        for step in 1..=5 {
            send_us += 2_500;
            recv_us += 10_000;
            trendline.on_sample(send_us, recv_us);
            if trendline.state() == TrendState::Overuse {
                first_overuse = Some(step);
                break;
            }
        }
        let step = first_overuse.expect("队列增长后 3–5 个样本内应判 Overuse");
        assert!(
            (3..=5).contains(&step),
            "应在 3–5 个样本内判 Overuse，实际第 {step} 个"
        );
        assert!(trendline.trend() > OVERUSE_TREND_THRESHOLD);
    }

    #[test]
    fn trendline_drain_flags_underuse() {
        let mut trendline = TrendlineEstimator::new();
        let mut send_us = 0_i64;
        let mut recv_us = 0_i64;
        // 先让队列持续累积 ~250 ms，判 Overuse。
        for _ in 0..25 {
            trendline.on_sample(send_us, recv_us);
            send_us += 2_500;
            recv_us += 10_000;
        }
        assert_eq!(trendline.state(), TrendState::Overuse);

        // 转入排空：发送放慢到每 20 ms 一包，链路仍按 10 ms 排空 → 到达间隔 10 ms。
        let mut first_underuse = None;
        for step in 1..=20 {
            send_us += 20_000;
            recv_us += 10_000;
            trendline.on_sample(send_us, recv_us);
            if trendline.state() == TrendState::Underuse {
                first_underuse = Some(step);
                break;
            }
        }
        let step = first_underuse.expect("排空后 20 个样本内应判 Underuse");
        assert!(trendline.trend() < UNDERUSE_TREND_THRESHOLD, "step {step}");
    }

    #[test]
    fn trend_state_hysteresis_bands() {
        let mut trendline = TrendlineEstimator::new();
        trendline.update_state(0.12);
        assert_eq!(trendline.state(), TrendState::Overuse);
        trendline.update_state(0.07);
        assert_eq!(trendline.state(), TrendState::Overuse, "滞回带内保持过载");
        trendline.update_state(0.04);
        assert_eq!(trendline.state(), TrendState::Normal);
        trendline.update_state(-0.12);
        assert_eq!(trendline.state(), TrendState::Underuse);
        trendline.update_state(-0.07);
        assert_eq!(trendline.state(), TrendState::Underuse, "滞回带内保持排空");
        trendline.update_state(-0.04);
        assert_eq!(trendline.state(), TrendState::Normal);
        assert!((trendline.trend() - -0.04).abs() < f32::EPSILON);
    }

    #[test]
    fn trendline_ignores_reordered_and_duplicate_samples() {
        let mut trendline = TrendlineEstimator::new();
        for i in 0..25_i64 {
            trendline.on_sample(i * 10_000, 5_000 + i * 10_000);
        }
        assert_eq!(trendline.state(), TrendState::Normal);

        // 发送时间倒退（乱序）：忽略。
        trendline.on_sample(10_000, 300_000);
        // 到达时间倒退：忽略。
        trendline.on_sample(260_000, 5_000);
        // 时间不前进（重复）：忽略。
        trendline.on_sample(240_000, 245_000);
        assert!(trendline.trend().is_finite());
        assert_eq!(trendline.state(), TrendState::Normal);

        // 后续正常队列增长仍能判过载（乱序样本没有污染窗口基准）。
        let mut send_us = 250_000_i64;
        let mut recv_us = 255_000_i64;
        let mut overuse = false;
        for _ in 0..10 {
            send_us += 2_500;
            recv_us += 10_000;
            trendline.on_sample(send_us, recv_us);
            if trendline.state() == TrendState::Overuse {
                overuse = true;
                break;
            }
        }
        assert!(overuse, "乱序样本之后仍应能判 Overuse");
    }

    #[test]
    fn trendline_timestamp_wrap_resets_cleanly() {
        let mut trendline = TrendlineEstimator::new();
        let base = i64::MAX - 400_000;
        let mut send_us = base;
        let mut recv_us = base + 5_000;
        for _ in 0..25 {
            trendline.on_sample(send_us, recv_us);
            send_us += 10_000;
            recv_us += 10_000;
        }
        assert_eq!(trendline.state(), TrendState::Normal);

        // 回绕到负半轴：以新纪元重新累积（到达每样本 +15 ms、发送 +10 ms → 延迟增长）。
        let mut send_us = i64::MIN + 25_000;
        let mut recv_us = i64::MIN + 30_000;
        let mut saw_overuse = false;
        for _ in 0..25 {
            trendline.on_sample(send_us, recv_us);
            assert!(trendline.trend().is_finite());
            assert!((-1.0..=1.0).contains(&trendline.trend()));
            if trendline.state() == TrendState::Overuse {
                saw_overuse = true;
                break;
            }
            send_us += 10_000;
            recv_us += 15_000;
        }
        assert!(saw_overuse, "回绕后应能重新拟合出 Overuse");
    }

    #[test]
    fn bandwidth_estimate_settles_within_20_percent_of_steady_throughput() {
        let mut bw = BandwidthEstimator::new();
        let mut link = LinkSim::new(40_000);
        let mut est = bw.estimate();
        // 发送固定 10 Mbps（每 10 ms 一包 12.5 KB），链路 40 Mbps 无排队。
        for i in 0..150_i64 {
            let send_us = i * 10_000;
            let recv_us = link.deliver(send_us, PACKET_BYTES);
            est = bw.on_packet(send_us, recv_us, PACKET_BYTES);
        }
        let kbps = est.kbps;
        assert!(
            (8_000..=12_000).contains(&kbps),
            "稳态估计应落在实测吞吐 ±20%，实际 {kbps} kbps"
        );
        assert_eq!(est.state, TrendState::Normal);
        assert_eq!(est.loss_permille, 0);
    }

    #[test]
    fn bandwidth_presses_down_within_five_samples_when_queue_builds() {
        let mut bw = BandwidthEstimator::new();
        let mut link = LinkSim::new(40_000);
        let mut send_us = 0_i64;
        let mut est = bw.estimate();
        for _ in 0..100 {
            let recv_us = link.deliver(send_us, PACKET_BYTES);
            est = bw.on_packet(send_us, recv_us, PACKET_BYTES);
            send_us += 10_000;
        }
        let before = est.kbps;
        assert!(before > 0);
        assert_eq!(est.state, TrendState::Normal);

        // 链路容量骤降到 0.5 Mbps：每包串行化 200 ms，而发送仍是每 10 ms 一包。
        link.capacity_kbps = 500;
        let mut pressed_at = None;
        for step in 1..=5 {
            let recv_us = link.deliver(send_us, PACKET_BYTES);
            est = bw.on_packet(send_us, recv_us, PACKET_BYTES);
            send_us += 10_000;
            if est.state == TrendState::Overuse && est.kbps < before {
                pressed_at = Some(step);
                break;
            }
        }
        let step = pressed_at.expect("队列开始增长后 5 个样本内应判 Overuse 并压低估计");
        assert!((1..=5).contains(&step));
        let after = est.kbps;
        assert!(after < before, "过载应压低估计：{before} → {after}");
    }

    #[test]
    fn bandwidth_estimate_converges_across_capacity_steps() {
        let mut bw = BandwidthEstimator::new();
        let mut link = LinkSim::new(40_000);
        let mut send_us = 0_i64;
        let mut pacing_kbps = 40_000_u32;
        let mut est = bw.estimate();

        // 阶段 1：40 Mbps 链路预热 2 s。
        let start = send_us;
        while send_us - start < 2_000_000 {
            est = step_packet(&mut bw, &mut link, &mut send_us, &mut pacing_kbps);
        }
        let kbps = est.kbps;
        assert!(
            (32_000..=48_000).contains(&kbps),
            "40 Mbps 稳态估计越界：{kbps}"
        );

        // 阶段 2：容量阶跃 40 → 10 Mbps，测收敛到 ±20% 的时间。
        link.capacity_kbps = 10_000;
        let phase_start = send_us;
        let mut converged_at = None;
        while send_us - phase_start < 5_000_000 {
            est = step_packet(&mut bw, &mut link, &mut send_us, &mut pacing_kbps);
            if (8_000..=12_000).contains(&est.kbps) {
                converged_at = Some(send_us - phase_start);
                break;
            }
        }
        let t10 = converged_at.expect("40 → 10 Mbps 应在 5 s 内收敛");
        assert!(
            t10 <= 2_000_000,
            "40 → 10 Mbps 收敛耗时 {:.2} s，超过 2 s",
            integer_to_f64(t10) / 1_000_000.0
        );
        assert!(
            est.trend.is_finite() && (-1.0..=1.0).contains(&est.trend),
            "trend 必须有限且有界"
        );

        // 阶段 3：容量阶跃 10 → 20 Mbps。
        link.capacity_kbps = 20_000;
        let phase_start = send_us;
        let mut converged_at = None;
        while send_us - phase_start < 5_000_000 {
            est = step_packet(&mut bw, &mut link, &mut send_us, &mut pacing_kbps);
            if (16_000..=24_000).contains(&est.kbps) {
                converged_at = Some(send_us - phase_start);
                break;
            }
        }
        let t20 = converged_at.expect("10 → 20 Mbps 应在 5 s 内收敛");
        assert!(
            t20 <= 3_000_000,
            "10 → 20 Mbps 收敛耗时 {:.2} s，超过 3 s",
            integer_to_f64(t20) / 1_000_000.0
        );

        // 阶段 4：收敛后 2 s 内保持在 20 Mbps ±20% 内（不振荡越界）。
        let phase_start = send_us;
        while send_us - phase_start < 2_000_000 {
            est = step_packet(&mut bw, &mut link, &mut send_us, &mut pacing_kbps);
            let kbps = est.kbps;
            let state = est.state;
            assert!(
                (15_000..=25_000).contains(&kbps),
                "20 Mbps 稳态估计越界：{kbps} kbps（state {state:?}）"
            );
        }
    }

    #[test]
    fn bandwidth_loss_above_10_percent_caps_estimate() {
        let mut bw = BandwidthEstimator::new();
        let mut link = LinkSim::new(40_000);
        let mut send_us = 0_i64;
        let mut est = bw.estimate();
        for _ in 0..150 {
            let recv_us = link.deliver(send_us, PACKET_BYTES);
            est = bw.on_packet(send_us, recv_us, PACKET_BYTES);
            send_us += 10_000;
        }
        let before = est.kbps;
        assert!(before > 0);

        // 5% 丢包：只记录，不钳制。
        bw.on_loss(50, 1000);
        assert_eq!(bw.estimate().loss_permille, 50);
        assert_eq!(bw.estimate().kbps, before);

        // 15% 丢包：立刻钳到实测吞吐以内（< 稳态估计）。
        bw.on_loss(150, 1000);
        let capped = bw.estimate();
        assert_eq!(capped.loss_permille, 150);
        let capped_kbps = capped.kbps;
        assert!(
            capped_kbps < before,
            "丢包 >10% 应钳低估计：{before} → {capped_kbps}"
        );

        // 丢包未回落期间暂停加性上升：连续喂包估计不涨。
        for _ in 0..40 {
            let recv_us = link.deliver(send_us, PACKET_BYTES);
            est = bw.on_packet(send_us, recv_us, PACKET_BYTES);
            send_us += 10_000;
            assert!(est.kbps <= capped.kbps, "丢包钳制期间不应上升");
        }

        // 丢包清零后恢复上升。
        bw.on_loss(0, 1000);
        assert_eq!(bw.estimate().loss_permille, 0);
        for _ in 0..60 {
            let recv_us = link.deliver(send_us, PACKET_BYTES);
            est = bw.on_packet(send_us, recv_us, PACKET_BYTES);
            send_us += 10_000;
        }
        let recovered = est.kbps;
        assert!(
            recovered > capped_kbps,
            "丢包回落后应恢复上升：{capped_kbps} → {recovered}"
        );
        // total == 0 视为无样本：丢包率清零。
        bw.on_loss(7, 0);
        assert_eq!(bw.estimate().loss_permille, 0);
    }

    #[test]
    fn bandwidth_estimator_handles_reorder_and_timestamp_wrap() {
        let mut bw = BandwidthEstimator::new();
        let mut link = LinkSim::new(40_000);
        let mut send_us = 0_i64;
        let mut est = bw.estimate();
        for _ in 0..30 {
            let recv_us = link.deliver(send_us, PACKET_BYTES);
            est = bw.on_packet(send_us, recv_us, PACKET_BYTES);
            send_us += 10_000;
        }
        assert!(est.kbps > 0);
        // 乱序包（到达时间倒退）：整包忽略，快照不变。
        let stale = bw.on_packet(send_us - 50_000, send_us - 40_000, PACKET_BYTES);
        assert_eq!(stale, est);

        // i64 回绕：时间戳从 MAX 附近跳到 MIN 附近，不 panic、保留估计、重新开始追踪。
        let mut wrapped = BandwidthEstimator::new();
        let mut link = LinkSim::new(40_000);
        link.next_free_us = i64::MIN / 4;
        let mut send_us = i64::MAX - 600_000;
        for _ in 0..30 {
            let recv_us = link.deliver(send_us, PACKET_BYTES);
            wrapped.on_packet(send_us, recv_us, PACKET_BYTES);
            send_us += 10_000;
        }
        assert!(wrapped.estimate().kbps > 0);
        let kept = wrapped.estimate().kbps;
        link.next_free_us = i64::MIN / 4;
        let mut send_us = i64::MIN + 100_000;
        for _ in 0..60 {
            let recv_us = link.deliver(send_us, PACKET_BYTES);
            let snap = wrapped.on_packet(send_us, recv_us, PACKET_BYTES);
            assert!(snap.trend.is_finite());
            assert!((-1.0..=1.0).contains(&snap.trend));
            send_us += 10_000;
        }
        let after = wrapped.estimate();
        assert!(after.kbps > 0, "回绕后应继续生效");
        let after_kbps = after.kbps;
        assert!(
            (kept / 2..=kept.saturating_mul(2).max(kept + 1000)).contains(&after_kbps),
            "回绕只重置追踪、不应抹掉已收敛的估计：{kept} → {after_kbps}"
        );
    }

    #[test]
    fn reset_clears_all_state() {
        let mut bw = BandwidthEstimator::new();
        assert_eq!(bw.estimate(), BandwidthEstimate::default());
        assert_eq!(bw.measured_kbps(), None);

        let mut link = LinkSim::new(40_000);
        let mut send_us = 0_i64;
        for _ in 0..40 {
            let recv_us = link.deliver(send_us, PACKET_BYTES);
            bw.on_packet(send_us, recv_us, PACKET_BYTES);
            send_us += 10_000;
        }
        bw.on_loss(200, 1000);
        assert!(bw.estimate().kbps > 0);

        bw.reset();
        assert_eq!(bw.estimate(), BandwidthEstimate::default());
        assert_eq!(bw.measured_kbps(), None);
    }
}
