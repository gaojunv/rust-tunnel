//! NV12 上屏（GPU 渲染回调）的帧节奏埋点与合并统计。
//!
//! # 量的是什么
//!
//! - **到达**：[`note_arrival`] 在 `GuiFrameSink::on_frame`（NV12 全帧）与 `on_patch`（成功
//!   应用的补丁批）里调用——此刻解码已完成、画面已进共享合成帧，引擎侧随后 `request_repaint_of`
//!   唤醒会话视口。
//! - **上屏**：[`record_paint`] 在 [`super::nv12_renderer::Nv12Callback`] 的 `paint` 真正录制
//!   绘制命令时调用——此刻 wgpu 即将把这一帧交给交换链。
//!
//! 两者之差即 `present_ms`：**解码完成 → 下一次 wgpu 回调提交**，覆盖 egui 重绘调度、
//! UI 线程 `upload()`、`prepare` 的脏区上传与纹理拷贝，而不再混入解码耗时。
//! `remote::latency` 的 `Stage::Present` 量的是「到达 → UI 线程 `upload()`」，两者互补。
//!
//! # 合并 / 跳过
//!
//! egui 每次重绘都会把共享合成帧的最新内容画出来；两次 `paint` 之间如果到达了多帧，中间帧
//! 从未单独上屏（被最新帧覆盖）。[`PresentStats::record_paint_at`] 用到达序号去重：
//! - 只对「有未上屏的新帧」的那次 `paint` 采样一次，静止时的重复重绘不产生样本；
//! - 采样耗时取**最新一帧**的到达时刻（覆盖最久的中间帧不计入延迟分布）；
//! - 中间被覆盖的帧数计入 `coalesced`，可在 [`snapshot`] 或周期日志里对照 `arrivals`。
//!
//! # 开销与日志
//!
//! 热路径只有几次原子读写（无锁、无分配）；日志只在延迟诊断开启（`latency::enabled()`）时
//! 每 ≥1 秒汇总一行（`target: "latency"`，`present_gpu ...`），绝不每帧刷屏。
//! 不会影响任何调度/丢帧决策，纯观测。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

/// 一次 `paint` 回调采样到的上屏延迟与合并信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentSample {
    /// 最新一帧到达 → 本次 GPU `paint` 回调的耗时（微秒）。
    pub present_us: u64,
    /// 上一次采样以来被本次渲染直接覆盖掉、从未单独上屏的中间帧数。
    pub coalesced: u64,
}

/// 进程内上屏统计快照（读取接口；不重置累计值）。
///
/// `arrivals` / `pending` 目前只供单测与调试读取，统计面板展示的是 `presents` / 耗时 / `coalesced`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(
    dead_code,
    reason = "arrivals/pending 是进程内诊断字段：单测断言与后续排障读取，不参与 UI 展示"
)]
pub struct PresentSnapshot {
    /// NV12 画面到达次数（全帧 + 成功应用的补丁批）。
    pub arrivals: u64,
    /// 已由 GPU 回调上屏并采样的次数（每次有新帧到达后的首次 `paint`）。
    pub presents: u64,
    /// 被合并/跳过的中间帧累计数。
    pub coalesced: u64,
    /// 已到达但尚未被任何一次 `paint` 采样的帧数（最新未上屏的一批）。
    pub pending: u64,
    /// 最近一次采样耗时（微秒）。
    pub last_present_us: u64,
    /// 累计最大采样耗时（微秒）。
    pub max_present_us: u64,
    /// 累计平均采样耗时（微秒；无样本时为 0）。
    pub avg_present_us: u64,
}

/// 一个 ≥1 秒统计窗口内的上屏摘要（[`PresentStats::take_window`] 返回）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentWindowSummary {
    /// 窗口内采样的帧数（有新帧到达并上屏的次数）。
    pub frames: u64,
    /// 窗口内被合并/跳过的中间帧数。
    pub coalesced: u64,
    /// 窗口内平均上屏耗时（微秒）。
    pub avg_us: u64,
    /// 窗口内最大上屏耗时（微秒）。
    pub max_us: u64,
}

/// 上屏埋点的累计/滑窗计数器（全部为原子量，无锁）。
///
/// 测试可直接构造独立实例并用注入的单调时间戳（纳秒）驱动，不依赖真实时钟。
#[derive(Debug)]
pub struct PresentStats {
    /// 画面到达次数（同时用作到达序号，最新序号 = 该值）。
    arrivals: AtomicU64,
    /// 最新一帧的到达时刻（单调时钟纳秒）。
    arrival_ns: AtomicU64,
    /// 已经被一次 `paint` 采样走的到达序号。
    recorded_seq: AtomicU64,
    /// 已采样上屏次数。
    presents: AtomicU64,
    /// 被合并/跳过的中间帧累计数。
    coalesced: AtomicU64,
    /// 最近一次采样耗时（微秒）。
    last_us: AtomicU64,
    /// 累计最大采样耗时（微秒）。
    max_us: AtomicU64,
    /// 累计采样耗时之和（微秒）。
    sum_us: AtomicU64,
    /// 当前统计窗口内的采样帧数。
    window_frames: AtomicU64,
    /// 当前统计窗口内的合并帧数。
    window_coalesced: AtomicU64,
    /// 当前统计窗口内的耗时之和（微秒）。
    window_sum_us: AtomicU64,
    /// 当前统计窗口内的最大耗时（微秒）。
    window_max_us: AtomicU64,
    /// 上一个汇总窗口的起点时刻（纳秒；`0` = 还没开过窗口）。
    last_log_ns: AtomicU64,
}

impl PresentStats {
    /// 全零初始状态。
    #[must_use]
    pub const fn new() -> Self {
        Self {
            arrivals: AtomicU64::new(0),
            arrival_ns: AtomicU64::new(0),
            recorded_seq: AtomicU64::new(0),
            presents: AtomicU64::new(0),
            coalesced: AtomicU64::new(0),
            last_us: AtomicU64::new(0),
            max_us: AtomicU64::new(0),
            sum_us: AtomicU64::new(0),
            window_frames: AtomicU64::new(0),
            window_coalesced: AtomicU64::new(0),
            window_sum_us: AtomicU64::new(0),
            window_max_us: AtomicU64::new(0),
            last_log_ns: AtomicU64::new(0),
        }
    }

    /// 记一次 NV12 画面到达（`now_ns` 为单调时钟纳秒）。
    ///
    /// 先写到达时刻再推进序号（`Release`）：采样侧只要看到新序号，就一定能读到对应的到达时刻。
    pub fn note_arrival_at(&self, now_ns: u64) {
        self.arrival_ns.store(now_ns, Ordering::Release);
        self.arrivals.fetch_add(1, Ordering::Release);
    }

    /// 在 GPU `paint` 回调里采样一次（`now_ns` 为单调时钟纳秒）。
    ///
    /// 仅当「自上次采样以来有新帧到达」时返回样本；否则（静止重绘 / 重复回调）返回 `None`。
    /// 多个回调线程并发时用序号 CAS 去重，只有一方能拿到样本。
    #[must_use]
    pub fn record_paint_at(&self, now_ns: u64) -> Option<PresentSample> {
        // 先读到达时刻再读到达序号：即使中间来了新帧，也只会用到**更早**的时刻（偏保守），
        // 不会把尚未上屏的更新帧的到达时刻算进本次耗时。
        let arrived_ns = self.arrival_ns.load(Ordering::Acquire);
        let arrivals = self.arrivals.load(Ordering::Acquire);
        let recorded = self.recorded_seq.load(Ordering::Relaxed);
        if arrivals <= recorded {
            return None;
        }
        if self
            .recorded_seq
            .compare_exchange(recorded, arrivals, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        let present_us = now_ns.saturating_sub(arrived_ns) / 1000;
        let coalesced = arrivals.saturating_sub(recorded).saturating_sub(1);
        self.presents.fetch_add(1, Ordering::Relaxed);
        self.coalesced.fetch_add(coalesced, Ordering::Relaxed);
        self.last_us.store(present_us, Ordering::Relaxed);
        self.max_us.fetch_max(present_us, Ordering::Relaxed);
        self.sum_us.fetch_add(present_us, Ordering::Relaxed);
        self.window_frames.fetch_add(1, Ordering::Relaxed);
        self.window_coalesced
            .fetch_add(coalesced, Ordering::Relaxed);
        self.window_sum_us.fetch_add(present_us, Ordering::Relaxed);
        self.window_max_us.fetch_max(present_us, Ordering::Relaxed);
        Some(PresentSample {
            present_us,
            coalesced,
        })
    }

    /// 取走一个 ≥1 秒统计窗口的摘要（不足 1 秒或无样本时返回 `None`）。
    ///
    /// 第一次调用只登记窗口起点并清掉热身期累计；之后每满 1 秒取走并清零窗口计数器。
    /// 窗口起点只由调用方（`record_paint` 的日志路径）推进，测试可注入时间戳。
    #[must_use]
    pub fn take_window(&self, now_ns: u64) -> Option<PresentWindowSummary> {
        let last = self.last_log_ns.load(Ordering::Relaxed);
        if last == 0 || now_ns.saturating_sub(last) < 1_000_000_000 {
            if last == 0 {
                // 热身期把窗口计数器清掉（累计值不受影响），避免首条汇总混入开启前的样本。
                let _ = self.window_frames.swap(0, Ordering::Relaxed);
                let _ = self.window_coalesced.swap(0, Ordering::Relaxed);
                let _ = self.window_sum_us.swap(0, Ordering::Relaxed);
                let _ = self.window_max_us.swap(0, Ordering::Relaxed);
                self.last_log_ns
                    .compare_exchange(0, now_ns.max(1), Ordering::Relaxed, Ordering::Relaxed)
                    .ok();
            }
            return None;
        }
        self.last_log_ns.store(now_ns, Ordering::Relaxed);
        let frames = self.window_frames.swap(0, Ordering::Relaxed);
        let coalesced = self.window_coalesced.swap(0, Ordering::Relaxed);
        let sum_us = self.window_sum_us.swap(0, Ordering::Relaxed);
        let max_us = self.window_max_us.swap(0, Ordering::Relaxed);
        if frames == 0 {
            return None;
        }
        Some(PresentWindowSummary {
            frames,
            coalesced,
            avg_us: sum_us / frames,
            max_us,
        })
    }

    /// 读取累计快照（不清零）。
    #[must_use]
    pub fn snapshot(&self) -> PresentSnapshot {
        let arrivals = self.arrivals.load(Ordering::Acquire);
        let recorded = self.recorded_seq.load(Ordering::Relaxed);
        let presents = self.presents.load(Ordering::Relaxed);
        let sum_us = self.sum_us.load(Ordering::Relaxed);
        PresentSnapshot {
            arrivals,
            presents,
            coalesced: self.coalesced.load(Ordering::Relaxed),
            pending: arrivals.saturating_sub(recorded),
            last_present_us: self.last_us.load(Ordering::Relaxed),
            max_present_us: self.max_us.load(Ordering::Relaxed),
            avg_present_us: sum_us.checked_div(presents).unwrap_or(0),
        }
    }

    /// 清零全部累计与窗口计数（会话切换时调用，避免上一条会话的样本混进新会话）。
    pub fn reset(&self) {
        self.arrivals.store(0, Ordering::Relaxed);
        self.arrival_ns.store(0, Ordering::Relaxed);
        self.recorded_seq.store(0, Ordering::Relaxed);
        self.presents.store(0, Ordering::Relaxed);
        self.coalesced.store(0, Ordering::Relaxed);
        self.last_us.store(0, Ordering::Relaxed);
        self.max_us.store(0, Ordering::Relaxed);
        self.sum_us.store(0, Ordering::Relaxed);
        self.window_frames.store(0, Ordering::Relaxed);
        self.window_coalesced.store(0, Ordering::Relaxed);
        self.window_sum_us.store(0, Ordering::Relaxed);
        self.window_max_us.store(0, Ordering::Relaxed);
        self.last_log_ns.store(0, Ordering::Relaxed);
    }
}

impl Default for PresentStats {
    fn default() -> Self {
        Self::new()
    }
}

/// 进程内上屏埋点的时钟原点（首次使用时初始化；全进程单调）。
static EPOCH: OnceLock<Instant> = OnceLock::new();

/// 进程级上屏统计（全局唯一）。
static PRESENT_STATS: PresentStats = PresentStats::new();

/// 当前单调时钟（相对 [`EPOCH`] 的纳秒；溢出时饱和到 `u64::MAX`）。
fn monotonic_ns() -> u64 {
    let epoch = EPOCH.get_or_init(Instant::now);
    u64::try_from(epoch.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// 记一次 NV12 画面到达（见模块文档；在 `GuiFrameSink` 里调用）。
pub fn note_arrival() {
    PRESENT_STATS.note_arrival_at(monotonic_ns());
}

/// 在 GPU `paint` 回调真正录制绘制命令时调用（见模块文档）。
///
/// 有新帧到达才采样；延迟诊断开启时每 ≥1 秒打一行 `present_gpu` 汇总（`target: "latency"`）。
pub fn record_paint() {
    let now_ns = monotonic_ns();
    if PRESENT_STATS.record_paint_at(now_ns).is_none() {
        return;
    }
    if !rust_tunnel_remote::latency::enabled() {
        return;
    }
    if let Some(summary) = PRESENT_STATS.take_window(now_ns) {
        tracing::info!(
            target: "latency",
            "present_gpu frames={} coalesced={} avg_us={} max_us={}",
            summary.frames,
            summary.coalesced,
            summary.avg_us,
            summary.max_us
        );
    }
}

/// 读取进程级上屏统计快照（进程内诊断接口；不清零）。
#[must_use]
pub fn snapshot() -> PresentSnapshot {
    PRESENT_STATS.snapshot()
}

/// 清零进程级上屏统计（会话复位时调用）。
pub fn reset() {
    PRESENT_STATS.reset();
}

#[cfg(test)]
mod tests {
    // 单测豁免：断言失败即 panic 是测试预期行为（本 crate 是 bin，主文件已 allow；这里再收紧一次）。
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    /// 毫秒 → 测试用纳秒时间戳（避免魔法数）。
    fn ms(value: u64) -> u64 {
        value * 1_000_000
    }

    /// 没有新帧到达时，`paint`（静止重绘）不产生样本、不推进任何计数。
    #[test]
    fn static_repaints_do_not_sample() {
        let stats = PresentStats::new();
        assert_eq!(stats.record_paint_at(ms(50)), None);
        let snap = stats.snapshot();
        assert_eq!(snap, PresentSnapshot::default());
    }

    /// 多次到达只上屏一次：耗时取**最新一帧**的到达时刻，中间帧计入 coalesced。
    #[test]
    fn coalesced_frames_use_latest_arrival() {
        let stats = PresentStats::new();
        stats.note_arrival_at(ms(10));
        stats.note_arrival_at(ms(12));
        stats.note_arrival_at(ms(14));
        assert_eq!(
            stats.record_paint_at(ms(19)),
            Some(PresentSample {
                present_us: 5_000,
                coalesced: 2,
            })
        );
        // 没有新到达的再次 paint 不再采样。
        assert_eq!(stats.record_paint_at(ms(25)), None);
        let snap = stats.snapshot();
        assert_eq!(snap.arrivals, 3);
        assert_eq!(snap.presents, 1);
        assert_eq!(snap.coalesced, 2);
        assert_eq!(snap.pending, 0);
        assert_eq!(snap.last_present_us, 5_000);
        assert_eq!(snap.max_present_us, 5_000);
        assert_eq!(snap.avg_present_us, 5_000);
    }

    /// 分批上屏：每批各自计数，pending 跟随最新到达序号。
    #[test]
    fn pending_tracks_unpainted_arrivals() {
        let stats = PresentStats::new();
        stats.note_arrival_at(ms(1));
        assert_eq!(stats.snapshot().pending, 1);
        let first = stats.record_paint_at(ms(4)).unwrap();
        assert_eq!(first.present_us, 3_000);
        assert_eq!(first.coalesced, 0);
        assert_eq!(stats.snapshot().pending, 0);

        stats.note_arrival_at(ms(6));
        stats.note_arrival_at(ms(8));
        assert_eq!(stats.snapshot().pending, 2);
        let second = stats.record_paint_at(ms(11)).unwrap();
        assert_eq!(second.present_us, 3_000);
        assert_eq!(second.coalesced, 1);

        let snap = stats.snapshot();
        assert_eq!(snap.arrivals, 3);
        assert_eq!(snap.presents, 2);
        assert_eq!(snap.coalesced, 1);
        assert_eq!(snap.avg_present_us, 3_000);
        assert_eq!(snap.max_present_us, 3_000);
    }

    /// 平均/最大值按样本累计；时间戳倒退（异常时钟）饱和为 0 而不是回绕成天文数字。
    #[test]
    fn avg_max_and_saturating_clock() {
        let stats = PresentStats::new();
        stats.note_arrival_at(ms(10));
        stats.record_paint_at(ms(12)).unwrap(); // 2ms
        stats.note_arrival_at(ms(20));
        stats.record_paint_at(ms(30)).unwrap(); // 10ms
        stats.note_arrival_at(ms(40));
        stats.record_paint_at(ms(39)).unwrap(); // 时钟倒退 → 0
        let snap = stats.snapshot();
        assert_eq!(snap.presents, 3);
        assert_eq!(snap.avg_present_us, 4_000);
        assert_eq!(snap.max_present_us, 10_000);
        assert_eq!(snap.last_present_us, 0);
    }

    /// 统计窗口：首次调用只热身；满 1 秒取走并清零；无样本的窗口返回 None。
    #[test]
    fn window_summary_rolls_over_each_second() {
        let stats = PresentStats::new();
        // 热身前到达的样本不进第一条汇总。
        stats.note_arrival_at(ms(0));
        stats.record_paint_at(ms(5)).unwrap();
        assert_eq!(stats.take_window(ms(100)), None);

        stats.note_arrival_at(ms(1_100));
        stats.record_paint_at(ms(1_104)).unwrap(); // 4ms
        stats.note_arrival_at(ms(1_200));
        stats.record_paint_at(ms(1_206)).unwrap(); // 6ms
                                                   // 窗口起点 100ms，距满 1 秒还差一点。
        assert_eq!(stats.take_window(ms(1_050)), None);
        let summary = stats.take_window(ms(1_100)).unwrap();
        assert_eq!(
            summary,
            PresentWindowSummary {
                frames: 2,
                coalesced: 0,
                avg_us: 5_000,
                max_us: 6_000,
            }
        );
        // 取走后窗口为空：下一个满 1 秒的检查无样本。
        assert_eq!(stats.take_window(ms(2_200)), None);
        // 新样本只进新窗口。
        stats.note_arrival_at(ms(3_300));
        stats.record_paint_at(ms(3_302)).unwrap();
        let next = stats.take_window(ms(4_300)).unwrap();
        assert_eq!(next.frames, 1);
        assert_eq!(next.avg_us, 2_000);
    }

    /// reset 清空累计与窗口状态。
    #[test]
    fn reset_clears_all_state() {
        let stats = PresentStats::new();
        stats.note_arrival_at(ms(1));
        stats.record_paint_at(ms(3)).unwrap();
        stats.reset();
        assert_eq!(stats.snapshot(), PresentSnapshot::default());
        assert_eq!(stats.take_window(ms(10)), None);
    }
}
