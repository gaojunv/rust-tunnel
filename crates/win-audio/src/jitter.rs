//! Windows 远程音频播放侧的**抖动缓冲**：把网络侧收到的 Opus 帧按序号重排、
//! 按固定 20 ms 节拍交给解码器，并在丢包 / 欠载时给出明确信号。
//!
//! 这里只有纯逻辑：不碰 WASAPI、不碰 Opus、不依赖任何外部 crate。时间由调用方
//! 传入（生产里是 `Instant::now()`，单测里是显式推进的时间点），因此整个模块
//! 可以在任意平台单测。
//!
//! # 设计要点
//!
//! - **自适应延迟**：起播先缓冲 `target_ms`；欠载一次上调一档（封顶 `max_ms`），
//!   连续 8 秒无欠载再回落一档（不低于 `min_ms`）。同时按到达间隔抖动 EWMA 估计
//!   目标缓冲 `clamp(2 × jitter + 20 ms, min_ms, max_ms)`，与欠载/回落维护的基础值
//!   取较大者——弱网自动加深缓冲避免反复欠载，好网抖动归零后回落到基础值不增延迟。
//! - **重排有界**：缓冲最多 `max_depth` 帧，溢出时从最旧序号开始删到
//!   `target_ms / 20` 帧——重排窗口不能无界增长。
//! - **丢包不等于卡顿**：中间序号缺失时 [`Pull::Missing`] 让调用方做 Opus PLC
//!   （丢包隐藏），播放时间轴照常前进；[`JitterBuffer::pull_fec`] 额外给出紧邻的
//!   下一包，供调用方优先用 Opus in-band FEC 恢复缺失帧、失败再回退 PLC。
//! - **时间戳感知节奏（A/V 同步）**：包携带采集时间戳（微秒，非 0）时，首包把
//!   「采集时钟 → 本地播放时刻」映射锚定在 `到达时刻 + 生效 target`，之后每帧的
//!   播放时刻由映射直接给出——连续帧的播放间隔严格等于其采集时间戳间隔（20 ms），
//!   到达抖动不会变成播放抖动，也不会累积漂移。到达时计划播放时刻已过去超过
//!   [`LATE_DROP_MS`] 的包丢弃并计入 `late_dropped`（由后续 PLC 抹平）。两端单调时钟
//!   存在微小频差，故用到达余量的 EWMA 做带死区的缓慢漂移校正（只把偏晚的映射按
//!   每包至多 [`SLEW_STEP_US`] 提前），延迟有界。时间戳为 0（旧端 / 缺失）时完全退化
//!   为旧的到达节奏路径。
//! - **长时间无数据即重新起播**：距上次 `push` 超过 500 ms 时清空旧帧、重置
//!   `next_seq` 与起播时刻，避免一恢复就把积压的陈旧帧一股脑吐出来。

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// 一帧 20 ms（与 `crate::format::FRAME_MS` 一致）。
pub const FRAME_MS: u32 = 20;

/// 距上次 `push` 超过这个间隔就视为「重新开始」。
const RESET_GAP: Duration = Duration::from_millis(500);

/// 超过这个间隔没有新包，就**停止播放时间轴**（不再累计欠载）。
///
/// 这解决两个真实场景：① 控制端在两次会话之间空闲，播放线程仍在跑；② 对端停止采集后
/// 永远不再发包。没有它，`underruns` 会以 50/s 的速度一直涨（真机上报到过 2000+），
/// 把「这一次会话到底有没有收到音频」完全淹没。重新收到包时 `push` 会重新起播。
const IDLE_STOP: Duration = Duration::from_secs(1);

/// 无欠载持续这么久，`target` 回落一档。
const RELAX_WINDOW: Duration = Duration::from_millis(8_000);

/// 抖动感知目标：`2 × jitter + 20 ms`。
const JITTER_TARGET_FACTOR: u32 = 2;
/// 抖动感知目标的固定项（毫秒）。
const JITTER_TARGET_BASE_MS: u32 = 20;
/// 到达间隔抖动 EWMA 的平滑系数分母（1/16，与 RFC 3550 的抖动估计同量级）。
const JITTER_EWMA_DIVISOR: i128 = 16;
/// 抖动固定点精度：内部以 1/256 µs 保存，避免小抖动被整数除法截断为 0。
const JITTER_FP_SCALE: u64 = 256;
/// 单个抖动样本的上限（微秒，200 ms）：序号跳变等异常不把 EWMA 一次性打满。
const JITTER_SAMPLE_CAP_US: u64 = 200_000;

/// 默认起播缓冲（毫秒）。
const DEFAULT_TARGET_MS: u32 = 80;
/// 默认缓冲下限（毫秒）。
const DEFAULT_MIN_MS: u32 = 60;
/// 默认缓冲上限（毫秒）。
const DEFAULT_MAX_MS: u32 = 120;
/// 默认最大缓冲深度（帧，25 × 20 ms = 500 ms）。
const DEFAULT_MAX_DEPTH: usize = 25;

/// 时间戳感知（A/V 同步）路径的默认基线目标延迟（毫秒）：**50 ms**。
///
/// 取值依据：视频链路（采集/编码 → 传输 → 解码 → 呈现）端到端典型在数十毫秒，
/// 音频在「采集/编码 → 传输 → 解码」之后额外缓冲 50 ms 与视频 e2e 大致对齐；
/// 同时 50 ms 足以吸收常见的到达抖动（±15–20 ms）而不触发欠载。欠载时仍沿用原有
/// 自适应机制每档 +20 ms（封顶 `max_ms`），连续 8 秒健康播放再逐档回落到该基线。
const DEFAULT_SYNC_BASE_MS: u32 = 50;

/// 迟到阈值：时间戳感知路径下，包到达时其计划播放时刻已过去超过一帧（20 ms）
/// 即视为迟到，丢弃并计入 `late_dropped`——由后续 PLC 抹平，不追赶、不破坏节奏。
const LATE_DROP_MS: u32 = 20;

/// 漂移校正高水位：到达余量（计划播放时刻 − 到达时刻）的 EWMA 超过
/// `生效 target + 该值` 才缓慢提前映射（缩短延迟）。死区保证到达抖动不会调制播放间隔。
const SLACK_HIGH_WATER_MS: u32 = 25;

/// 漂移校正每包最多移动映射的步长（微秒）：200 µs / 20 ms = 1% 速率微调。
/// 例：映射偏晚 15 ms 时约 1.5 秒收敛，期间每包间隔只缩短 1%，听感无感。
const SLEW_STEP_US: i64 = 200;

/// 漂移校正前先累计的余量样本数：避开起播头几包（首包本身可能带到达抖动）。
const SLACK_WARMUP_SAMPLES: u32 = 32;

/// [`JitterBuffer::pull`] 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pull {
    /// 取到一帧编码数据，交给 Opus 解码。
    Packet(Vec<u8>),
    /// 该序号缺失（发送侧队列满丢包）：调用方应做 Opus PLC。
    Missing,
    /// 还没到播放时刻，或缓冲为空（刚起播 / 长时间无数据）。
    Idle,
}

/// [`JitterBuffer::pull_fec`] 的结果：与 [`Pull`] 相同，但缺失帧会附带可用于
/// Opus in-band FEC 的下一包数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullFec {
    /// 取到一帧编码数据，交给 Opus 正常解码（`decode_fec = 0`）。
    Packet(Vec<u8>),
    /// 该序号缺失。
    ///
    /// `fec` 是**紧邻的下一包**（`seq == 缺失序号 + 1` 且已到达）的编码数据：
    /// Opus 的 in-band FEC（LBRR）只冗余前一帧，所以仅紧邻下一包能恢复本帧，
    /// 调用方应以 `decode_fec = 1` 解码它；它**不会被消费**，下一拍照常按
    /// [`PullFec::Packet`] 取出正常解码。`None`（下一包未到 / 也丢了 / 间隔更大）
    /// 时调用方回退 Opus PLC。
    Missing {
        /// 可用于恢复本缺失帧的紧邻下一包数据。
        fec: Option<Vec<u8>>,
    },
    /// 还没到播放时刻，或缓冲为空（刚起播 / 长时间无数据）。
    Idle,
}

/// [`JitterBuffer::push`] 的结果（统计用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Push {
    /// 已进入缓冲。
    Stored,
    /// 序号已过期（小于下一次要播的序号），丢弃。
    Late,
    /// 缓冲溢出，已按策略丢掉最旧的若干帧。
    Trimmed,
}

/// 抖动缓冲配置。默认 target 80 ms / min 60 / max 120，最大深度 25 帧（500 ms）；
/// 时间戳感知路径的基线延迟由 [`Self::sync_base_ms`] 单独给出（默认 50 ms）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitterConfig {
    /// 起播缓冲深度（毫秒），随欠载 / 健康播放自适应调整（时间戳为 0 的旧路径）。
    pub target_ms: u32,
    /// 自适应延迟的下限（毫秒，旧路径）。
    pub min_ms: u32,
    /// 自适应延迟的上限（毫秒，两条路径共用）。
    pub max_ms: u32,
    /// 缓冲内最多保留的帧数（重排窗口的硬上限）。
    pub max_depth: usize,
    /// 时间戳感知（A/V 同步）路径的基线目标延迟（毫秒）：起播延迟与回落下限。
    /// 仅当流携带非零采集时间戳时生效；旧端（时间戳为 0）仍用 `target_ms` / `min_ms`。
    pub sync_base_ms: u32,
}

impl Default for JitterConfig {
    fn default() -> Self {
        Self {
            target_ms: DEFAULT_TARGET_MS,
            min_ms: DEFAULT_MIN_MS,
            max_ms: DEFAULT_MAX_MS,
            max_depth: DEFAULT_MAX_DEPTH,
            sync_base_ms: DEFAULT_SYNC_BASE_MS,
        }
    }
}

/// 缓冲里的一帧：编码数据 + 采集时间戳。
#[derive(Debug)]
struct Packet {
    /// 不透明编码数据（Opus 包）。
    data: Vec<u8>,
    /// 采集时间戳（被控端单调时钟，微秒）；`0` = 未携带 / 旧端。
    capture_ts_us: u64,
}

/// 在 `Instant` 上加减有符号微秒（饱和，不 panic）。
fn add_signed_us(at: Instant, delta_us: i64) -> Instant {
    let magnitude = Duration::from_micros(delta_us.unsigned_abs());
    if delta_us >= 0 {
        at.checked_add(magnitude).unwrap_or(at)
    } else {
        at.checked_sub(magnitude).unwrap_or(at)
    }
}

/// `a − b` 的有符号微秒差（`a` 早于 `b` 时为负，极端值饱和）。
fn signed_instant_diff(a: Instant, b: Instant) -> i64 {
    if a >= b {
        i64::try_from(a.saturating_duration_since(b).as_micros()).unwrap_or(i64::MAX)
    } else {
        i64::try_from(b.saturating_duration_since(a).as_micros())
            .unwrap_or(i64::MAX)
            .saturating_neg()
    }
}

/// 时间戳差 `a − b`（微秒）转有符号，极端值饱和。
fn signed_us_diff(a: u64, b: u64) -> i64 {
    if a >= b {
        i64::try_from(a - b).unwrap_or(i64::MAX)
    } else {
        i64::try_from(b - a).unwrap_or(i64::MAX).saturating_neg()
    }
}

/// 「采集时钟 → 本地播放时钟」的映射（纯逻辑，可无设备单测）。
///
/// `play_at(ts) = anchor_local + (ts − anchor_ts_us)`：首包锚定后，连续包的播放时刻
/// 间隔严格等于其采集时间戳间隔，到达抖动不会进入播放节奏。两端单调时钟存在微小
/// 频差（长时间会话会累积），因此另用到达余量（`due − arrival`）的 EWMA 做带死区的
/// 缓慢校正：只有余量持续高于 `target + SLACK_HIGH_WATER_MS`（映射偏晚、延迟在累积）
/// 时，才按每包至多 [`SLEW_STEP_US`] 把锚点提前，把延迟收敛回有界范围。
#[derive(Debug, Clone, Copy)]
struct CaptureTimeline {
    /// 锚点采集时间戳（微秒）。
    anchor_ts_us: u64,
    /// 该采集时间戳对应的本地播放时刻。
    anchor_local: Instant,
    /// 到达余量（`due − arrival`，微秒）的 EWMA；正 = 包早于计划到达。
    slack_ema_us: i64,
    /// 已累计的余量样本数（达到 [`SLACK_WARMUP_SAMPLES`] 前不做漂移校正）。
    slack_samples: u32,
}

impl CaptureTimeline {
    /// 以 `(capture_ts_us → local_play_at)` 为锚点建立映射。
    fn new(capture_ts_us: u64, local_play_at: Instant, target_ms: u32) -> Self {
        Self {
            anchor_ts_us: capture_ts_us,
            anchor_local: local_play_at,
            slack_ema_us: i64::from(target_ms).saturating_mul(1_000),
            slack_samples: 0,
        }
    }

    /// 采集时间戳 `capture_ts_us` 对应的本地播放时刻。
    fn play_at(&self, capture_ts_us: u64) -> Instant {
        add_signed_us(
            self.anchor_local,
            signed_us_diff(capture_ts_us, self.anchor_ts_us),
        )
    }

    /// 记录一个包到达时的余量（`due − now`，微秒），必要时缓慢提前锚点。
    fn observe_arrival(&mut self, due: Instant, now: Instant, target_ms: u32) {
        let slack_us = signed_instant_diff(due, now);
        // 1/16 指数滑动平均：与到达抖动估计同量级，平滑掉单包抖动。
        self.slack_ema_us += (slack_us - self.slack_ema_us) / 16;
        self.slack_samples = self.slack_samples.saturating_add(1);
        if self.slack_samples < SLACK_WARMUP_SAMPLES {
            return;
        }
        let high_water_us =
            i64::from(target_ms.saturating_add(SLACK_HIGH_WATER_MS)).saturating_mul(1_000);
        if self.slack_ema_us > high_water_us {
            // 包持续比计划早到很多：映射偏晚，按步长把锚点提前（缩短延迟）。
            let step = (self.slack_ema_us - high_water_us).min(SLEW_STEP_US);
            self.anchor_local = add_signed_us(self.anchor_local, -step);
            // 同步扣掉已校正的余量，避免下一包重复计同一段误差。
            self.slack_ema_us -= step;
        }
    }
}

/// 按序号重排、按固定节拍（或采集时间戳）出帧的抖动缓冲。
#[derive(Debug)]
pub struct JitterBuffer {
    config: JitterConfig,
    /// 已到达但还没播出的帧，按序号排序；键恒 ≥ `next_seq`。
    packets: BTreeMap<u64, Packet>,
    /// 下一次要播的序号。
    next_seq: u64,
    /// 下一次允许出帧的时刻；`None` 表示尚未起播。
    play_at: Option<Instant>,
    /// 最近一次 `push` 的时刻，用于识别「长时间无数据后重新开始」。
    last_push_at: Option<Instant>,
    /// 最近一次欠载（或起播）的时刻，用作 target 回落窗口的起点。
    last_underrun_at: Option<Instant>,
    /// 欠载上调 / 无欠载回落维护的**基础**起播缓冲（毫秒）；生效目标还要与
    /// [`Self::jitter_target_ms`] 取较大者。
    target_ms: u32,
    /// 当前流是否走时间戳感知节奏（起播时由首包采集时间戳是否非 0 决定）。
    sync_mode: bool,
    /// 采集时钟 → 本地播放时刻映射；`None` 表示尚未锚定（起播/欠载后等下一帧）。
    timeline: Option<CaptureTimeline>,
    /// 到达间隔抖动的 EWMA（固定点：1/256 µs）。
    jitter_fp: u64,
    /// 最近一次参与抖动估计的（序号, 到达时刻）。
    last_arrival: Option<(u64, Instant)>,
    underruns: u64,
    late_dropped: u64,
    overflow_dropped: u64,
}

impl JitterBuffer {
    /// 按配置创建一个空缓冲（尚未起播）。
    #[must_use]
    pub fn new(config: JitterConfig) -> Self {
        Self {
            config,
            packets: BTreeMap::new(),
            next_seq: 0,
            play_at: None,
            last_push_at: None,
            last_underrun_at: None,
            target_ms: config.target_ms,
            sync_mode: false,
            timeline: None,
            jitter_fp: 0,
            last_arrival: None,
            underruns: 0,
            late_dropped: 0,
            overflow_dropped: 0,
        }
    }

    /// 收到一帧（不携带采集时间戳，走旧的到达节奏路径）。
    ///
    /// 首次 `push` 时起播时刻 = `now + target`；若距上次 `push` 超过 500 ms
    /// （重新开始），清空旧帧并把起播时刻与 `next_seq` 重置为当前 `seq`。
    ///
    /// 重复序号（缓冲里已有同一 `seq`）**按已存处理、不覆盖**：返回
    /// [`Push::Stored`]，保留先到的那份数据（重复包通常是重传，先到的不会更差）。
    pub fn push(&mut self, seq: u64, data: Vec<u8>, now: Instant) -> Push {
        self.push_ts(seq, 0, data, now)
    }

    /// 同 [`Self::push`]，显式表达「带到达时刻的投递」：同时更新到达间隔抖动
    /// EWMA（`|实际到达间隔 − 序号差 × 20 ms|` 的 1/16 指数滑动平均），供
    /// [`Self::jitter_target_ms`] 调整目标缓冲。
    pub fn push_at(&mut self, seq: u64, data: Vec<u8>, now: Instant) -> Push {
        self.push_ts(seq, 0, data, now)
    }

    /// 收到一帧并携带采集时间戳（被控端单调时钟，微秒；`0` = 缺失 / 旧端）。
    ///
    /// 时间戳感知路径（当前流首包时间戳非 0）：
    /// - 首包（以及欠载/断流重同步后的首包）把映射锚定在 `now + 生效 target`；
    /// - 之后每帧的计划播放时刻由映射给出，连续帧间隔 = 采集时间戳间隔；
    /// - 到达时计划播放时刻已过去超过 [`LATE_DROP_MS`] 的包直接丢弃并计入
    ///   `late_dropped`（由后续 PLC 抹平），不追赶、不破坏节奏；
    /// - 流内个别 `capture_ts_us == 0` 的帧按上一帧 + 20 ms 兜底。
    ///
    /// 时间戳为 0 的流完全走旧的到达节奏路径，行为与 [`Self::push`] 一致。
    pub fn push_ts(&mut self, seq: u64, capture_ts_us: u64, data: Vec<u8>, now: Instant) -> Push {
        let restart = match self.last_push_at {
            Some(last) => now.saturating_duration_since(last) > RESET_GAP,
            None => true,
        };
        if restart {
            self.restart(seq, now, capture_ts_us);
        }
        self.last_push_at = Some(now);

        if seq < self.next_seq {
            self.late_dropped = self.late_dropped.saturating_add(1);
            return Push::Late;
        }
        if self.packets.contains_key(&seq) {
            // 重复包：不覆盖已存内容，见 `push` 文档。
            return Push::Stored;
        }

        if self.sync_mode && capture_ts_us > 0 {
            let target_ms = self.effective_target_ms();
            match self.timeline {
                None => {
                    // 首包 / 欠载或断流后的首包：锚定映射，使其在 `now + 生效 target` 播放。
                    let local = now + self.target_duration();
                    self.play_at = Some(local);
                    self.timeline = Some(CaptureTimeline::new(capture_ts_us, local, target_ms));
                }
                Some(timeline) => {
                    let due = timeline.play_at(capture_ts_us);
                    let late_limit = Duration::from_millis(u64::from(LATE_DROP_MS));
                    if due.checked_add(late_limit).is_some_and(|limit| now > limit) {
                        self.late_dropped = self.late_dropped.saturating_add(1);
                        return Push::Late;
                    }
                    if let Some(timeline) = self.timeline.as_mut() {
                        timeline.observe_arrival(due, now, target_ms);
                    }
                }
            }
        }

        self.update_jitter(seq, now);
        self.packets.insert(
            seq,
            Packet {
                data,
                capture_ts_us,
            },
        );
        if self.packets.len() > self.config.max_depth {
            self.trim_to_target();
            return Push::Trimmed;
        }
        Push::Stored
    }

    /// 播放侧每 20 ms 调用一次。
    ///
    /// - 未起播 / `now < play_at` → [`Pull::Idle`]；
    /// - 缓冲里有 `next_seq` → [`Pull::Packet`]，`next_seq + 1`、`play_at += 20 ms`；
    /// - `next_seq` 缺失但缓冲里有更大的序号 → [`Pull::Missing`]（PLC），同样推进；
    /// - 缓冲为空且 `now >= play_at` → [`Pull::Idle`]，累计 underrun 并把 `target`
    ///   上调 20 ms（封顶 `max_ms`），起播时刻重设为 `now + target`。
    ///
    /// 另外，若距上次欠载（或起播）已满 8 秒，本拍把 `target` 回落 20 ms
    /// （不低于 `min_ms`），并把窗口起点重置为 `now`——即每 8 秒最多回落一档。
    /// 从未欠载时窗口从起播时刻开始算，所以健康播放 8 秒后也会渐进回落。
    ///
    /// 兼容口径：丢失帧不携带 FEC 信息，恒定映射自 [`Self::pull_fec`]。
    pub fn pull(&mut self, now: Instant) -> Pull {
        match self.pull_fec(now) {
            PullFec::Packet(data) => Pull::Packet(data),
            PullFec::Missing { .. } => Pull::Missing,
            PullFec::Idle => Pull::Idle,
        }
    }

    /// 同 [`Self::pull`]，但缺失帧会附带紧邻下一包用于 Opus in-band FEC 恢复。
    ///
    /// 只有缓冲里恰好存在 `next_seq + 1` 时才给出 `fec = Some(下一包)`：
    /// Opus 的 LBRR 只冗余前一帧，跨包的 FEC 无法恢复更早的缺失帧。
    pub fn pull_fec(&mut self, now: Instant) -> PullFec {
        self.relax_target(now);

        // 超过 `IDLE_STOP` 没有新包：播放时间轴停摆，**不再累计欠载**。
        // 下一次 `push`（间隔必然 > `RESET_GAP`）会重新起播。
        if self.play_at.is_some()
            && self
                .last_push_at
                .is_some_and(|last| now.saturating_duration_since(last) > IDLE_STOP)
        {
            self.play_at = None;
            self.timeline = None;
            self.packets.clear();
            return PullFec::Idle;
        }

        // 时间戳感知路径：队首帧带采集时间戳时，播放时刻直接由映射给出——漂移校正
        // 立刻生效，且连续帧间隔严格等于采集时间戳间隔（缺帧时仍按 20 ms 推进）。
        if self.play_at.is_some() {
            if let Some(timeline) = self.timeline {
                if let Some(ts) = self
                    .packets
                    .get(&self.next_seq)
                    .map(|packet| packet.capture_ts_us)
                    .filter(|ts| *ts > 0)
                {
                    self.play_at = Some(timeline.play_at(ts));
                }
            }
        }

        let Some(play_at) = self.play_at else {
            // 尚未起播：不产生欠载计数。
            return PullFec::Idle;
        };
        if now < play_at {
            return PullFec::Idle;
        }

        // 键恒 ≥ next_seq（push 已挡掉更小的序号），故队首要么正好是 next_seq，
        // 要么就是断层后的更大序号。
        let head = self.packets.keys().next().copied();
        match head {
            Some(seq) if seq == self.next_seq => {
                let Some(packet) = self.packets.remove(&seq) else {
                    // 刚看到的键不可能在这一刻消失；保守按 Idle 处理，不推进时间轴。
                    return PullFec::Idle;
                };
                self.next_seq = self.next_seq.saturating_add(1);
                self.advance_play_at();
                PullFec::Packet(packet.data)
            }
            Some(seq) => {
                // 队首序号大于 next_seq：中间有丢包。
                // 紧邻下一包（next_seq + 1）才带有本帧的 in-band FEC 冗余；只窥视不消费。
                let fec = if self.next_seq.saturating_add(1) == seq {
                    self.packets.get(&seq).map(|packet| packet.data.clone())
                } else {
                    None
                };
                self.next_seq = self.next_seq.saturating_add(1);
                self.advance_play_at();
                PullFec::Missing { fec }
            }
            None => self.on_underrun(now),
        }
    }

    /// 当前缓冲帧数。
    #[must_use]
    pub fn depth(&self) -> usize {
        self.packets.len()
    }

    /// 当前**生效**的 target（毫秒）：欠载/回落基础值与抖动感知目标的较大者。
    #[must_use]
    pub fn target_ms(&self) -> u32 {
        self.effective_target_ms()
    }

    /// 到达间隔抖动 EWMA（微秒，向上取整到整微秒）。
    #[must_use]
    pub fn jitter_us(&self) -> u64 {
        self.jitter_fp.div_ceil(JITTER_FP_SCALE)
    }

    /// 抖动感知目标缓冲（毫秒）：`clamp(2 × jitter + 20, 下限, max_ms)`。
    ///
    /// `jitter` 取 [`Self::jitter_us`] 向上取整到毫秒。下限：旧路径为 `min_ms`，
    /// 时间戳感知路径为 `sync_base_ms`（不把基线拉低到 60 ms 以下）。
    #[must_use]
    pub fn jitter_target_ms(&self) -> u32 {
        let jitter_ms = u32::try_from(self.jitter_us().div_ceil(1_000)).unwrap_or(u32::MAX);
        let floor = if self.sync_mode {
            self.sync_base_ms()
        } else {
            self.config.min_ms
        };
        jitter_ms
            .saturating_mul(JITTER_TARGET_FACTOR)
            .saturating_add(JITTER_TARGET_BASE_MS)
            .clamp(floor.min(self.config.max_ms), self.config.max_ms)
    }

    /// 累计欠载次数（缓冲为空且到点）。
    #[must_use]
    pub fn underruns(&self) -> u64 {
        self.underruns
    }

    /// 累计因序号过期而丢弃的帧数。
    #[must_use]
    pub fn late_dropped(&self) -> u64 {
        self.late_dropped
    }

    /// 累计因缓冲溢出而丢弃的帧数。
    #[must_use]
    pub fn overflow_dropped(&self) -> u64 {
        self.overflow_dropped
    }

    /// 重新起播：清掉旧帧、重置序号、抖动估计、节奏映射与起播时刻。
    ///
    /// `capture_ts_us` 非 0 表示新流走时间戳感知路径；路径切换时把基础 target 复位到
    /// 对应基线（旧路径保持原有自适应 target 不被重启清零的行为）。
    fn restart(&mut self, seq: u64, now: Instant, capture_ts_us: u64) {
        self.packets.clear();
        self.next_seq = seq;
        let was_sync = self.sync_mode;
        let now_sync = capture_ts_us > 0;
        self.sync_mode = now_sync;
        if now_sync != was_sync {
            self.target_ms = if now_sync {
                self.sync_base_ms()
            } else {
                self.config.target_ms
            };
        }
        // 映射在本次 `push` 里由首包重新锚定（此时还不知道首包是否带时间戳）。
        self.timeline = None;
        self.play_at = Some(now + self.target_duration());
        // 起播同时作为「无欠载窗口」的起点。
        self.last_underrun_at = Some(now);
        // 跨会话 / 长时间断流后的到达间隔没有参考意义，抖动估计清零重新累积。
        self.jitter_fp = 0;
        self.last_arrival = Some((seq, now));
    }

    /// 更新到达间隔抖动 EWMA：`|实际间隔 − 序号差 × 20 ms|`，系数 1/16。
    ///
    /// 乱序 / 重复序号不参与估计（以最大已见序号为参照），避免补包把抖动抬高。
    fn update_jitter(&mut self, seq: u64, now: Instant) {
        let Some((last_seq, last_at)) = self.last_arrival else {
            self.last_arrival = Some((seq, now));
            return;
        };
        if seq <= last_seq {
            return;
        }
        let delta_seq = seq - last_seq;
        let expected_us =
            u128::from(delta_seq).saturating_mul(u128::from(FRAME_MS).saturating_mul(1_000));
        let actual_us = now.saturating_duration_since(last_at).as_micros();
        let deviation_us = actual_us.abs_diff(expected_us);
        let sample_us = u64::try_from(deviation_us)
            .unwrap_or(JITTER_SAMPLE_CAP_US)
            .min(JITTER_SAMPLE_CAP_US);
        let sample_fp = i128::from(sample_us.saturating_mul(JITTER_FP_SCALE));
        let current = i128::from(self.jitter_fp);
        let next = current + (sample_fp - current) / JITTER_EWMA_DIVISOR;
        self.jitter_fp = u64::try_from(next.max(0)).unwrap_or(0);
        self.last_arrival = Some((seq, now));
    }

    /// 生效目标缓冲（毫秒）：基础目标与抖动感知目标取较大者。
    fn effective_target_ms(&self) -> u32 {
        self.target_ms.max(self.jitter_target_ms())
    }

    /// 时间戳感知路径的基线目标（毫秒）：不高于 `max_ms`，避免异常配置下超过上限。
    fn sync_base_ms(&self) -> u32 {
        self.config.sync_base_ms.min(self.config.max_ms)
    }

    /// 出帧后把播放时刻推进一帧。
    fn advance_play_at(&mut self) {
        if let Some(play_at) = self.play_at.as_mut() {
            *play_at += Duration::from_millis(u64::from(FRAME_MS));
        }
    }

    /// 缓冲为空且已到点：记欠载、上调**基础** target、把起播时刻重设到
    /// `now + 生效 target`；时间戳感知路径同时丢弃旧映射，等下一帧重新锚定
    /// （延迟有界，不追赶旧时间轴）。
    fn on_underrun(&mut self, now: Instant) -> PullFec {
        self.underruns = self.underruns.saturating_add(1);
        self.target_ms = self
            .target_ms
            .saturating_add(FRAME_MS)
            .min(self.config.max_ms);
        self.timeline = None;
        self.play_at = Some(now + self.target_duration());
        self.last_underrun_at = Some(now);
        PullFec::Idle
    }

    /// 连续 [`RELAX_WINDOW`] 无欠载时把**基础** target 回落一档。
    fn relax_target(&mut self, now: Instant) {
        let Some(last) = self.last_underrun_at else {
            return;
        };
        if now.saturating_duration_since(last) < RELAX_WINDOW {
            return;
        }
        let floor = if self.sync_mode {
            self.sync_base_ms()
        } else {
            self.config.min_ms
        };
        self.target_ms = self
            .target_ms
            .saturating_sub(FRAME_MS)
            .max(floor.min(self.config.max_ms));
        // 重置窗口起点：每 8 秒最多回落一档。
        self.last_underrun_at = Some(now);
    }

    /// 溢出裁剪：从最小序号开始删到 `target_ms / 20` 帧。
    ///
    /// 保留上限取 `min(target_frames, max_depth)`，保证即使在
    /// `target_ms / 20 > max_depth` 的异常配置下也不会「删了却仍超上限」。
    fn trim_to_target(&mut self) {
        let keep = self.target_frames().min(self.config.max_depth);
        while self.packets.len() > keep {
            let Some(&oldest) = self.packets.keys().next() else {
                break;
            };
            self.packets.remove(&oldest);
            self.overflow_dropped = self.overflow_dropped.saturating_add(1);
        }
    }

    /// `生效 target` 对应的帧数。
    fn target_frames(&self) -> usize {
        // u32 → usize 在 32/64 位目标上都无损；失败只可能发生在 16 位目标上。
        usize::try_from(self.effective_target_ms() / FRAME_MS).unwrap_or(usize::MAX)
    }

    /// 当前生效 target 对应的 [`Duration`]。
    fn target_duration(&self) -> Duration {
        Duration::from_millis(u64::from(self.effective_target_ms()))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    /// 用序号本身作为载荷，避免测试里出现无意义的常量数据。
    fn packet(seq: u64) -> Vec<u8> {
        seq.to_le_bytes().to_vec()
    }

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    /// 大容量缓冲：只为观察抖动 / 目标缓冲的演化，不因默认 25 帧上限触发溢出裁剪。
    fn roomy_buffer() -> JitterBuffer {
        JitterBuffer::new(JitterConfig {
            max_depth: 512,
            ..JitterConfig::default()
        })
    }

    #[test]
    fn sequential_frames_play_in_order_after_target_delay() {
        let base = Instant::now();
        let mut jb = JitterBuffer::new(JitterConfig::default());
        for seq in 1..=4 {
            assert_eq!(jb.push(seq, packet(seq), base), Push::Stored);
        }
        assert_eq!(jb.depth(), 4);

        // 起播延迟 = target（默认 80 ms）。
        assert_eq!(jb.pull(at(base, 79)), Pull::Idle);
        assert_eq!(jb.pull(at(base, 80)), Pull::Packet(packet(1)));
        assert_eq!(jb.pull(at(base, 100)), Pull::Packet(packet(2)));
        assert_eq!(jb.pull(at(base, 120)), Pull::Packet(packet(3)));
        assert_eq!(jb.pull(at(base, 140)), Pull::Packet(packet(4)));

        // 取空且到点 → 欠载。
        assert_eq!(jb.pull(at(base, 160)), Pull::Idle);
        assert_eq!(jb.underruns(), 1);
        assert_eq!(jb.late_dropped(), 0);
    }

    #[test]
    fn out_of_order_frames_are_reordered() {
        let base = Instant::now();
        let mut jb = JitterBuffer::new(JitterConfig::default());
        assert_eq!(jb.push(1, packet(1), base), Push::Stored);
        assert_eq!(jb.push(3, packet(3), base), Push::Stored);
        assert_eq!(jb.push(2, packet(2), base), Push::Stored);

        assert_eq!(jb.pull(at(base, 80)), Pull::Packet(packet(1)));
        assert_eq!(jb.pull(at(base, 100)), Pull::Packet(packet(2)));
        assert_eq!(jb.pull(at(base, 120)), Pull::Packet(packet(3)));
    }

    #[test]
    fn late_sequence_is_dropped_and_not_buffered() {
        let base = Instant::now();
        let mut jb = JitterBuffer::new(JitterConfig::default());
        assert_eq!(jb.push(1, packet(1), base), Push::Stored);
        assert_eq!(jb.pull(at(base, 80)), Pull::Packet(packet(1)));

        // next_seq 已是 2，序号 1 过期。
        assert_eq!(jb.push(1, packet(1), at(base, 80)), Push::Late);
        assert_eq!(jb.depth(), 0);
        assert_eq!(jb.late_dropped(), 1);
    }

    #[test]
    fn duplicate_sequence_keeps_first_copy() {
        let base = Instant::now();
        let mut jb = JitterBuffer::new(JitterConfig::default());
        assert_eq!(jb.push(1, vec![0xAA], base), Push::Stored);
        assert_eq!(jb.push(1, vec![0xBB], base), Push::Stored);
        assert_eq!(jb.depth(), 1);
        assert_eq!(jb.pull(at(base, 80)), Pull::Packet(vec![0xAA]));
    }

    #[test]
    fn sequence_gap_reports_missing_then_continues() {
        let base = Instant::now();
        let mut jb = JitterBuffer::new(JitterConfig::default());
        assert_eq!(jb.push(1, packet(1), base), Push::Stored);
        assert_eq!(jb.push(3, packet(3), base), Push::Stored);

        assert_eq!(jb.pull(at(base, 80)), Pull::Packet(packet(1)));
        // 2 缺失 → PLC，时间轴继续走。
        assert_eq!(jb.pull(at(base, 100)), Pull::Missing);
        // Missing 之后不能再连续报 Missing：有 3 就取 3。
        assert_eq!(jb.pull(at(base, 120)), Pull::Packet(packet(3)));
        // 取空且到点才是欠载。
        assert_eq!(jb.pull(at(base, 140)), Pull::Idle);
        assert_eq!(jb.underruns(), 1);
    }

    #[test]
    fn wider_gap_reports_one_missing_per_lost_frame_then_idle() {
        let base = Instant::now();
        let mut jb = JitterBuffer::new(JitterConfig::default());
        assert_eq!(jb.push(1, packet(1), base), Push::Stored);
        assert_eq!(jb.push(4, packet(4), base), Push::Stored);

        assert_eq!(jb.pull(at(base, 80)), Pull::Packet(packet(1)));
        // 2、3 各丢一帧 → 各报一次 Missing（PLC），时间轴连续前进。
        assert_eq!(jb.pull(at(base, 100)), Pull::Missing);
        assert_eq!(jb.pull(at(base, 120)), Pull::Missing);
        assert_eq!(jb.pull(at(base, 140)), Pull::Packet(packet(4)));
        // 取空且到点 → Idle（不是 Missing），并欠载一次。
        assert_eq!(jb.pull(at(base, 160)), Pull::Idle);
        assert_eq!(jb.underruns(), 1);
        // 欠载后起播时刻被重设到 now + target(100) = 260，否则不会再次欠载。
        assert_eq!(jb.pull(at(base, 200)), Pull::Idle);
        assert_eq!(jb.underruns(), 1);
        assert_eq!(jb.pull(at(base, 260)), Pull::Idle);
        assert_eq!(jb.underruns(), 2);
    }

    #[test]
    fn underrun_raises_target_and_caps_at_max() {
        let base = Instant::now();
        let mut jb = JitterBuffer::new(JitterConfig::default());
        assert_eq!(jb.push(1, packet(1), base), Push::Stored);

        // 取掉唯一的帧，播放时刻推进到 100。
        assert_eq!(jb.pull(at(base, 80)), Pull::Packet(packet(1)));
        assert_eq!(jb.target_ms(), 80);

        // 空且到点 → 欠载，target 80 → 100，起播时刻重设为 now + 100。
        assert_eq!(jb.pull(at(base, 100)), Pull::Idle);
        assert_eq!(jb.underruns(), 1);
        assert_eq!(jb.target_ms(), 100);

        // 未到重设后的时刻 → Idle，不产生欠载。
        assert_eq!(jb.pull(at(base, 199)), Pull::Idle);
        assert_eq!(jb.underruns(), 1);

        // 再次欠载 → 120（上限）。
        assert_eq!(jb.pull(at(base, 200)), Pull::Idle);
        assert_eq!(jb.underruns(), 2);
        assert_eq!(jb.target_ms(), 120);

        // 已封顶，继续欠载只计数。
        assert_eq!(jb.pull(at(base, 320)), Pull::Idle);
        assert_eq!(jb.underruns(), 3);
        assert_eq!(jb.target_ms(), 120);
    }

    #[test]
    fn overflow_trims_to_target_frames() {
        let base = Instant::now();
        let mut jb = JitterBuffer::new(JitterConfig::default());
        let mut saw_trim = false;

        for seq in 1..=30 {
            match jb.push(seq, packet(seq), base) {
                Push::Stored => {}
                Push::Trimmed => {
                    saw_trim = true;
                    // target 80 ms → 4 帧。
                    assert!(jb.depth() <= 4, "depth={}", jb.depth());
                }
                Push::Late => panic!("顺序 push 不应迟到"),
            }
        }

        assert!(saw_trim);
        assert_eq!(jb.overflow_dropped(), 22);
        assert!(jb.depth() <= JitterConfig::default().max_depth);
    }

    #[test]
    fn long_silence_restarts_playout_without_stale_frames() {
        let base = Instant::now();
        let mut jb = JitterBuffer::new(JitterConfig::default());
        assert_eq!(jb.push(1, packet(1), base), Push::Stored);

        // 1 秒后才来下一帧：超过 500 ms → 重新起播，旧的 seq 1 被清空。
        assert_eq!(jb.push(5, packet(5), at(base, 1_000)), Push::Stored);
        assert_eq!(jb.depth(), 1);

        // 新起播时刻 = 1000 + target(80) = 1080。
        assert_eq!(jb.pull(at(base, 1_000)), Pull::Idle);
        assert_eq!(jb.pull(at(base, 1_079)), Pull::Idle);
        assert_eq!(jb.pull(at(base, 1_080)), Pull::Packet(packet(5)));
        assert_eq!(jb.underruns(), 0);
    }

    #[test]
    fn target_relaxes_after_eight_seconds_without_underruns() {
        let base = Instant::now();
        let mut jb = JitterBuffer::new(JitterConfig::default());
        let mut seq = 0_u64;
        let mut t_ms = 0_u64;

        // 每 20 ms 一帧、同时 pull：缓冲始终非空，因此不会产生欠载。
        while t_ms <= 9_000 {
            seq = seq.saturating_add(1);
            assert_eq!(jb.push(seq, packet(seq), at(base, t_ms)), Push::Stored);
            let _ = jb.pull(at(base, t_ms));

            if t_ms == 7_980 {
                assert_eq!(jb.target_ms(), 80, "8 秒前不应回落");
            }
            if t_ms == 8_000 {
                assert_eq!(jb.target_ms(), 60, "满 8 秒回落一档");
            }
            t_ms += 20;
        }

        assert_eq!(jb.target_ms(), 60);
        assert_eq!(jb.underruns(), 0);
        assert_eq!(jb.late_dropped(), 0);
        assert_eq!(jb.overflow_dropped(), 0);
    }

    #[test]
    fn pull_before_first_push_is_idle_without_underrun() {
        let base = Instant::now();
        let mut jb = JitterBuffer::new(JitterConfig::default());
        assert_eq!(jb.pull(base), Pull::Idle);
        assert_eq!(jb.pull(at(base, 10_000)), Pull::Idle);
        assert_eq!(jb.underruns(), 0);
        assert_eq!(jb.target_ms(), 80);
    }

    /// 超过 1 秒没有新包后，欠载计数必须停止增长（真机上报到 2000+ 的根因）。
    #[test]
    fn idle_longer_than_one_second_stops_counting_underruns() {
        let mut jb = JitterBuffer::new(JitterConfig::default());
        let base = Instant::now();
        assert_eq!(jb.push(1, vec![7], base), Push::Stored);
        assert_eq!(jb.pull(at(base, 80)), Pull::Packet(vec![7]));
        // 缓冲空了、但仍在 1 秒窗口内：继续累计欠载。
        assert_eq!(jb.pull(at(base, 100)), Pull::Idle);
        let counted = jb.underruns();
        assert!(counted >= 1, "活跃流中的空缓冲应计欠载");
        // 1 秒后仍在拉：不再增长。
        for step in 0..100_u64 {
            let _ = jb.pull(at(base, 1_200 + step * 20));
        }
        assert_eq!(
            jb.underruns(),
            counted,
            "空闲超过 1 秒后不得继续累计欠载（跨会话/对端停发会把计数刷爆）"
        );
    }

    #[test]
    fn missing_frame_exposes_immediately_next_packet_for_fec() {
        let base = Instant::now();
        let mut jb = JitterBuffer::new(JitterConfig::default());
        assert_eq!(jb.push(1, packet(1), base), Push::Stored);
        assert_eq!(jb.push(3, packet(3), base), Push::Stored);

        assert_eq!(jb.pull_fec(at(base, 80)), PullFec::Packet(packet(1)));
        // 2 缺失，紧邻下一包 3 已到达：携带 3 供 in-band FEC 恢复 2。
        assert_eq!(
            jb.pull_fec(at(base, 100)),
            PullFec::Missing {
                fec: Some(packet(3))
            }
        );
        // 3 没有被窥视消费，下一拍正常取出。
        assert_eq!(jb.pull_fec(at(base, 120)), PullFec::Packet(packet(3)));
        // 兼容接口 pull 仍然只报 Missing（不带数据）。
        assert_eq!(jb.pull(at(base, 140)), Pull::Idle);
        assert_eq!(jb.underruns(), 1);
    }

    #[test]
    fn consecutive_missing_frames_fall_back_to_plc_then_use_fec() {
        let base = Instant::now();
        let mut jb = JitterBuffer::new(JitterConfig::default());
        assert_eq!(jb.push(1, packet(1), base), Push::Stored);
        assert_eq!(jb.push(4, packet(4), base), Push::Stored);

        assert_eq!(jb.pull_fec(at(base, 80)), PullFec::Packet(packet(1)));
        // 2、3 都丢了：仅有 4。in-band FEC 只冗余前一帧，所以 2 无法用 4 恢复 → PLC。
        assert_eq!(jb.pull_fec(at(base, 100)), PullFec::Missing { fec: None });
        // 3 是 4 的前一帧 → 用 4 的 FEC 恢复。
        assert_eq!(
            jb.pull_fec(at(base, 120)),
            PullFec::Missing {
                fec: Some(packet(4))
            }
        );
        assert_eq!(jb.pull_fec(at(base, 140)), PullFec::Packet(packet(4)));
        // 兼容接口与 pull_fec 行为一致（只丢 FEC 载荷）。
        assert_eq!(jb.pull(at(base, 160)), Pull::Idle);
    }

    #[test]
    fn missing_frame_at_buffer_tail_has_no_fec() {
        let base = Instant::now();
        let mut jb = JitterBuffer::new(JitterConfig::default());
        assert_eq!(jb.push(1, packet(1), base), Push::Stored);
        assert_eq!(jb.pull_fec(at(base, 80)), PullFec::Packet(packet(1)));
        // next_seq=2 缺失且缓冲为空 → 欠载 Idle（不是 Missing），不会误报 FEC。
        assert_eq!(jb.pull_fec(at(base, 100)), PullFec::Idle);
        assert_eq!(jb.underruns(), 1);
    }

    #[test]
    fn high_jitter_raises_target_and_low_jitter_decays_back() {
        let base = Instant::now();
        let mut jb = roomy_buffer();
        assert_eq!(jb.jitter_target_ms(), 60, "零抖动的下限");

        // 每 60 ms 到一帧 → 相对 20 ms 节拍偏差 40 ms；EWMA 收敛到 ~40 ms，
        // 抖动目标 = 2 × 40 + 20 = 100 ms，高于默认基础值 80 ms。
        for seq in 1..=120_u64 {
            assert_eq!(
                jb.push_at(seq, packet(seq), at(base, (seq - 1) * 60)),
                Push::Stored
            );
        }
        let jitter = jb.jitter_us();
        assert!(
            (39_000..=40_000).contains(&jitter),
            "EWMA 应接近 40 ms，实际 {jitter} us"
        );
        assert_eq!(jb.target_ms(), 100);

        // 恢复 20 ms 节拍：EWMA 按 1/16 衰减，抖动目标回落，不抬高基础目标 80。
        for seq in 121..=260_u64 {
            let t_ms = 7_140 + (seq - 120) * 20;
            assert_eq!(jb.push_at(seq, packet(seq), at(base, t_ms)), Push::Stored);
        }
        assert!(jb.jitter_us() < 1_000, "jitter_us={}", jb.jitter_us());
        assert_eq!(jb.jitter_target_ms(), 60);
        assert_eq!(jb.target_ms(), 80);
    }

    #[test]
    fn extreme_jitter_target_is_capped_at_max_ms() {
        let base = Instant::now();
        let mut jb = roomy_buffer();
        // 每 200 ms 到一帧 → 偏差 180 ms，抖动目标远超上限，封顶 120 ms。
        for seq in 1..=120_u64 {
            assert_eq!(
                jb.push_at(seq, packet(seq), at(base, (seq - 1) * 200)),
                Push::Stored
            );
        }
        assert!(jb.jitter_us() > 150_000, "jitter_us={}", jb.jitter_us());
        assert_eq!(jb.jitter_target_ms(), 120);
        assert_eq!(jb.target_ms(), 120);
    }

    #[test]
    fn jitter_target_and_underrun_hysteresis_take_the_larger_value() {
        let base = Instant::now();
        let mut jb = roomy_buffer();
        // 30 帧每 60 ms 到达：EWMA 约 33.8 ms → 抖动目标约 88 ms > 基础值 80 ms。
        for seq in 1..=30_u64 {
            assert_eq!(
                jb.push_at(seq, packet(seq), at(base, (seq - 1) * 60)),
                Push::Stored
            );
        }
        let jitter_target = jb.jitter_target_ms();
        assert!(
            (80..=100).contains(&jitter_target),
            "jitter_target={jitter_target}"
        );
        assert_eq!(jb.target_ms(), jitter_target);

        // 紧贴最后一次 push 的 1 秒窗口内把 30 帧取空（避免触发空闲停播）。
        let mut now = at(base, 1_760);
        for seq in 1..=30_u64 {
            assert_eq!(jb.pull_fec(now), PullFec::Packet(packet(seq)));
            now += Duration::from_millis(20);
        }
        // 缓冲空且到点 → 欠载：基础目标 80→100，生效目标取较大者 100。
        assert_eq!(jb.pull_fec(now), PullFec::Idle);
        assert_eq!(jb.underruns(), 1);
        assert_eq!(jb.target_ms(), 100);
        assert!(
            jb.jitter_target_ms() < 100,
            "此处抖动目标应低于基础目标，验证取较大者"
        );
    }

    #[test]
    fn long_gap_restart_resets_jitter_estimate() {
        let base = Instant::now();
        let mut jb = roomy_buffer();
        for seq in 1..=120_u64 {
            assert_eq!(
                jb.push_at(seq, packet(seq), at(base, (seq - 1) * 60)),
                Push::Stored
            );
        }
        assert!(jb.target_ms() > 80);

        // 空闲 > 500 ms 后重新起播：抖动估计清零，目标回到基础值 80。
        assert_eq!(jb.push_at(200, packet(200), at(base, 20_000)), Push::Stored);
        assert_eq!(jb.jitter_us(), 0);
        assert_eq!(jb.jitter_target_ms(), 60);
        assert_eq!(jb.target_ms(), 80);
    }

    // ── 时间戳感知节奏（A/V 同步）────────────────────────────────────

    /// 采集时间戳起点（微秒）：取非 0 的较大值，确认映射只看时间戳差值。
    const TS_BASE_US: u64 = 5_000_000;

    /// `ms` 毫秒对应的采集时间戳（微秒）。
    fn ts_ms(ms: u64) -> u64 {
        TS_BASE_US + ms * 1_000
    }

    /// 从载荷还原测试用的序号（[`packet`] 把序号写进了载荷）。
    fn seq_of(data: &[u8]) -> u64 {
        let mut bytes = [0_u8; 8];
        bytes.copy_from_slice(data);
        u64::from_le_bytes(bytes)
    }

    /// 恒定 20 ms 采集间隔 + ±15 ms 到达抖动（含乱序）：
    /// 播放时刻必须严格按采集时间戳间隔推进（20 ms），不随到达抖动漂移。
    #[test]
    fn timestamped_packets_keep_20ms_playout_interval_under_arrival_jitter() {
        let base = Instant::now();
        let mut jb = roomy_buffer();
        let jitter_ms: [i64; 8] = [0, 12, -15, 10, -12, 14, -8, 6];
        let count = 40_u64;

        // 生成（到达时刻, 帧下标）并按到达顺序投递（相邻帧会乱序）。
        let mut arrivals: Vec<(i64, u64)> = (0..count)
            .map(|i| {
                let jitter = jitter_ms[usize::try_from(i % 8).unwrap()];
                let arrival = i64::try_from(i * 20).unwrap() + jitter;
                (arrival, i)
            })
            .collect();
        arrivals.sort_unstable();
        for (arrival_ms, i) in arrivals {
            assert!(arrival_ms >= 0, "到达时刻不应为负");
            let seq = i + 1;
            let now = at(base, u64::try_from(arrival_ms).unwrap());
            assert_eq!(
                jb.push_ts(seq, ts_ms(i * 20), packet(seq), now),
                Push::Stored,
                "seq={seq}"
            );
        }

        // 按 1 ms 网格拉取，记录每帧实际播出的本地时刻。
        let mut played: Vec<(u64, u64)> = Vec::new();
        let mut t_ms = 0_u64;
        while played.len() < usize::try_from(count).unwrap() && t_ms < 3_000 {
            match jb.pull_fec(at(base, t_ms)) {
                PullFec::Packet(data) => played.push((seq_of(&data), t_ms)),
                PullFec::Missing { .. } => panic!("不应出现缺帧（t={t_ms} ms）"),
                PullFec::Idle => {}
            }
            t_ms += 1;
        }

        assert_eq!(
            played.len(),
            usize::try_from(count).unwrap(),
            "所有帧都应播出"
        );
        for (index, &(seq, _)) in played.iter().enumerate() {
            assert_eq!(seq, index as u64 + 1, "必须按序号顺序播放");
        }
        // 首帧在首包到达 + 基线 50 ms 播放。
        assert_eq!(played[0].1, u64::from(DEFAULT_SYNC_BASE_MS));
        // 相邻帧间隔严格等于采集时间戳间隔 20 ms：无到达抖动、无累积漂移。
        for pair in played.windows(2) {
            assert_eq!(pair[1].1 - pair[0].1, 20, "播放间隔必须稳定为 20 ms");
        }
        assert_eq!(jb.underruns(), 0);
        assert_eq!(jb.late_dropped(), 0);
        assert!(jb.target_ms() >= DEFAULT_SYNC_BASE_MS);
    }

    /// 采集时间戳为 0（旧端 / 缺失）：完全退化为旧的到达节奏路径（80 ms 起播、20 ms 一拍）。
    #[test]
    fn zero_timestamp_uses_legacy_arrival_pacing() {
        let base = Instant::now();
        let mut jb = JitterBuffer::new(JitterConfig::default());
        for seq in 1..=4 {
            assert_eq!(jb.push_ts(seq, 0, packet(seq), base), Push::Stored);
        }
        assert_eq!(jb.pull_fec(at(base, 79)), PullFec::Idle);
        assert_eq!(jb.pull_fec(at(base, 80)), PullFec::Packet(packet(1)));
        assert_eq!(jb.pull_fec(at(base, 100)), PullFec::Packet(packet(2)));
        assert_eq!(jb.pull_fec(at(base, 120)), PullFec::Packet(packet(3)));
        assert_eq!(jb.pull_fec(at(base, 140)), PullFec::Packet(packet(4)));
        assert_eq!(jb.target_ms(), 80);
        assert_eq!(jb.underruns(), 0);
    }

    /// 迟到超过阈值的包被丢弃并计数，不影响后续帧的 20 ms 节奏。
    #[test]
    fn late_timestamped_packet_is_dropped_and_counted_without_breaking_rhythm() {
        let base = Instant::now();
        let mut jb = roomy_buffer();
        for i in 0..4_u64 {
            let seq = i + 1;
            assert_eq!(
                jb.push_ts(seq, ts_ms(i * 20), packet(seq), at(base, i * 20)),
                Push::Stored
            );
        }
        // 序号 5 带着早已过期的采集时间戳到达：计划播放时刻在 200 ms 前，远超阈值 → 丢弃。
        assert_eq!(
            jb.push_ts(5, ts_ms(0).saturating_sub(200_000), packet(5), at(base, 70)),
            Push::Late
        );
        assert_eq!(jb.late_dropped(), 1);
        assert_eq!(jb.depth(), 4);

        // 同一序号随后带着正确时间戳到达：正常入队，节奏不受前面迟到包影响。
        assert_eq!(
            jb.push_ts(5, ts_ms(80), packet(5), at(base, 75)),
            Push::Stored
        );
        assert_eq!(jb.depth(), 5);

        for i in 0..5_u64 {
            let due = u64::from(DEFAULT_SYNC_BASE_MS) + i * 20;
            assert_eq!(jb.pull_fec(at(base, due - 1)), PullFec::Idle, "i={i}");
            assert_eq!(jb.pull_fec(at(base, due)), PullFec::Packet(packet(i + 1)));
        }
        assert_eq!(jb.late_dropped(), 1);
        assert_eq!(jb.underruns(), 0);
    }

    /// 欠载后重同步：下一帧在「到达 + 新 target」起播，target 封顶 max_ms，延迟不无限放大。
    #[test]
    fn underrun_resyncs_timestamp_mapping_without_unbounded_latency() {
        let base = Instant::now();
        let mut jb = roomy_buffer();
        let max_ms = JitterConfig::default().max_ms;

        // 首帧锚定在到达 + 基线 50 ms。
        assert_eq!(jb.push_ts(1, ts_ms(0), packet(1), base), Push::Stored);
        assert_eq!(jb.target_ms(), DEFAULT_SYNC_BASE_MS);
        assert_eq!(jb.pull_fec(at(base, 49)), PullFec::Idle);
        assert_eq!(jb.pull_fec(at(base, 50)), PullFec::Packet(packet(1)));

        // 缓冲为空且到点 → 欠载：target 上调一档，映射清空等下一帧重锚。
        assert_eq!(jb.pull_fec(at(base, 70)), PullFec::Idle);
        assert_eq!(jb.underruns(), 1);
        assert_eq!(jb.target_ms(), DEFAULT_SYNC_BASE_MS + 20);

        // 断流一段时间后恢复：新帧在「到达 + 新 target」播放，不立刻播也不沿用旧映射。
        let resume = at(base, 1_000);
        assert_eq!(jb.push_ts(2, ts_ms(1_000), packet(2), resume), Push::Stored);
        let delay = u64::from(jb.target_ms());
        assert_eq!(
            jb.pull_fec(resume + Duration::from_millis(delay - 1)),
            PullFec::Idle
        );
        assert_eq!(
            jb.pull_fec(resume + Duration::from_millis(delay)),
            PullFec::Packet(packet(2))
        );

        // 反复欠载：target 封顶 max_ms，延迟不会无限放大；每轮都能重新起播。
        let mut now = resume + Duration::from_millis(delay + 100);
        for round in 0..8_u32 {
            assert_eq!(jb.pull_fec(now), PullFec::Idle, "round={round}");
            let target = u64::from(jb.target_ms());
            assert!(target <= u64::from(max_ms), "target={target}");
            let seq = 3 + u64::from(round);
            let ts = ts_ms(2_000 + u64::from(round) * 500);
            assert_eq!(jb.push_ts(seq, ts, packet(seq), now), Push::Stored);
            assert_eq!(
                jb.pull_fec(now + Duration::from_millis(target)),
                PullFec::Packet(packet(seq)),
                "round={round}"
            );
            now += Duration::from_millis(target + 40);
        }
        assert!(jb.underruns() >= 8);
        assert_eq!(jb.target_ms(), max_ms);
        assert_eq!(jb.late_dropped(), 0);
    }

    /// 漂移校正：到达余量持续高于高水位（映射偏晚）时锚点按步长缓慢提前，
    /// 延迟收敛到有界范围；映射本身的斜率仍等于采集时间戳间隔。
    #[test]
    fn timeline_slews_earlier_when_arrivals_are_consistently_early() {
        let base = Instant::now();
        let target_ms = DEFAULT_SYNC_BASE_MS;
        // 首包锚在 base + 90 ms；后续帧都在 base + i*20 ms 到达（比映射早 40 ms）。
        let mut timeline = CaptureTimeline::new(ts_ms(0), at(base, 90), target_ms);
        for i in 1..=400_u64 {
            let due = timeline.play_at(ts_ms(i * 20));
            let now = at(base, i * 20);
            timeline.observe_arrival(due, now, target_ms);
        }
        let last_due = timeline.play_at(ts_ms(400 * 20));
        let last_arrival = at(base, 400 * 20);
        let slack = signed_instant_diff(last_due, last_arrival);
        // 余量从 90 ms 收敛到高水位附近（50 + 25 = 75 ms），不会无限提前。
        assert!(
            (70_000..=80_000).contains(&slack),
            "校正后余量应在高水位附近，实际 {slack} us"
        );
        // 映射斜率仍等于采集时间戳间隔：相邻两帧的播放间隔严格 20 ms。
        let a = timeline.play_at(ts_ms(7_980));
        let b = timeline.play_at(ts_ms(8_000));
        assert_eq!(b.saturating_duration_since(a), Duration::from_millis(20));
    }
}
