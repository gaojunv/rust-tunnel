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

/// 抖动缓冲配置。默认 target 80 ms / min 60 / max 120，最大深度 25 帧（500 ms）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitterConfig {
    /// 起播缓冲深度（毫秒），随欠载 / 健康播放自适应调整。
    pub target_ms: u32,
    /// 自适应延迟的下限（毫秒）。
    pub min_ms: u32,
    /// 自适应延迟的上限（毫秒）。
    pub max_ms: u32,
    /// 缓冲内最多保留的帧数（重排窗口的硬上限）。
    pub max_depth: usize,
}

impl Default for JitterConfig {
    fn default() -> Self {
        Self {
            target_ms: DEFAULT_TARGET_MS,
            min_ms: DEFAULT_MIN_MS,
            max_ms: DEFAULT_MAX_MS,
            max_depth: DEFAULT_MAX_DEPTH,
        }
    }
}

/// 按序号重排、按固定节拍出帧的抖动缓冲。
#[derive(Debug)]
pub struct JitterBuffer {
    config: JitterConfig,
    /// 已到达但还没播出的帧，按序号排序；键恒 ≥ `next_seq`。
    packets: BTreeMap<u64, Vec<u8>>,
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
            jitter_fp: 0,
            last_arrival: None,
            underruns: 0,
            late_dropped: 0,
            overflow_dropped: 0,
        }
    }

    /// 收到一帧。`now` 是本地单调时钟。
    ///
    /// 首次 `push` 时起播时刻 = `now + target`；若距上次 `push` 超过 500 ms
    /// （重新开始），清空旧帧并把起播时刻与 `next_seq` 重置为当前 `seq`。
    ///
    /// 重复序号（缓冲里已有同一 `seq`）**按已存处理、不覆盖**：返回
    /// [`Push::Stored`]，保留先到的那份数据（重复包通常是重传，先到的不会更差）。
    pub fn push(&mut self, seq: u64, data: Vec<u8>, now: Instant) -> Push {
        self.push_at(seq, data, now)
    }

    /// 同 [`Self::push`]，显式表达「带到达时刻的投递」：同时更新到达间隔抖动
    /// EWMA（`|实际到达间隔 − 序号差 × 20 ms|` 的 1/16 指数滑动平均），供
    /// [`Self::jitter_target_ms`] 调整目标缓冲。
    pub fn push_at(&mut self, seq: u64, data: Vec<u8>, now: Instant) -> Push {
        let restart = match self.last_push_at {
            Some(last) => now.saturating_duration_since(last) > RESET_GAP,
            None => true,
        };
        if restart {
            self.restart(seq, now);
        }
        self.last_push_at = Some(now);

        if seq < self.next_seq {
            self.late_dropped = self.late_dropped.saturating_add(1);
            return Push::Late;
        }
        if self.packets.contains_key(&seq) {
            // 重复包：不覆盖已存内容，见方法文档。
            return Push::Stored;
        }

        self.update_jitter(seq, now);
        self.packets.insert(seq, data);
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
            self.packets.clear();
            return PullFec::Idle;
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
                let Some(data) = self.packets.remove(&seq) else {
                    // 刚看到的键不可能在这一刻消失；保守按 Idle 处理，不推进时间轴。
                    return PullFec::Idle;
                };
                self.next_seq = self.next_seq.saturating_add(1);
                self.advance_play_at();
                PullFec::Packet(data)
            }
            Some(seq) => {
                // 队首序号大于 next_seq：中间有丢包。
                // 紧邻下一包（next_seq + 1）才带有本帧的 in-band FEC 冗余；只窥视不消费。
                let fec = if self.next_seq.saturating_add(1) == seq {
                    self.packets.get(&seq).cloned()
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

    /// 抖动感知目标缓冲（毫秒）：`clamp(2 × jitter + 20, min_ms, max_ms)`。
    ///
    /// `jitter` 取 [`Self::jitter_us`] 向上取整到毫秒。
    #[must_use]
    pub fn jitter_target_ms(&self) -> u32 {
        let jitter_ms = u32::try_from(self.jitter_us().div_ceil(1_000)).unwrap_or(u32::MAX);
        jitter_ms
            .saturating_mul(JITTER_TARGET_FACTOR)
            .saturating_add(JITTER_TARGET_BASE_MS)
            .clamp(self.config.min_ms, self.config.max_ms)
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

    /// 重新起播：清掉旧帧、重置序号、抖动估计与起播时刻。
    fn restart(&mut self, seq: u64, now: Instant) {
        self.packets.clear();
        self.next_seq = seq;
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

    /// 出帧后把播放时刻推进一帧。
    fn advance_play_at(&mut self) {
        if let Some(play_at) = self.play_at.as_mut() {
            *play_at += Duration::from_millis(u64::from(FRAME_MS));
        }
    }

    /// 缓冲为空且已到点：记欠载、上调**基础** target、把起播时刻重设到
    /// `now + 生效 target`。
    fn on_underrun(&mut self, now: Instant) -> PullFec {
        self.underruns = self.underruns.saturating_add(1);
        self.target_ms = self
            .target_ms
            .saturating_add(FRAME_MS)
            .min(self.config.max_ms);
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
        self.target_ms = self
            .target_ms
            .saturating_sub(FRAME_MS)
            .max(self.config.min_ms);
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
}
