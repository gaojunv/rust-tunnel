//! 控制器参考链闸门、关键帧请求节流与无帧冻结分级自愈。

use super::{CancellationToken, Duration, Instant, RemoteResult};
use crate::outbound::OutboundQueues;
use crate::session::{SessionFrame, SessionMessage};
use crate::stats::{KeyframeReason, SessionStats, SessionStatsReporter};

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
pub(super) const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(400);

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
pub(super) const KEYFRAME_REQUEST_MAX_INTERVAL: Duration = Duration::from_millis(2400);

/// 「长时间无帧」的判据（超过它即请求关键帧并告警）。
///
/// 静止桌面**合法地**不产帧（被控端按「无变化」去重后完全不喂编码器），所以这不是错误检测，而是
/// **卡死检测**：对端采集/编码挂住、或中继半死时，画面会永久冻结且毫无报错。取 3s——足够区分
/// 「静止」与「卡死」，代价是被控端在静止桌面上每 3s 补一个 IDR（1080p 静止帧只有几十字节到
/// 几 KB，取决于编码器与码率控制模式，可忽略）。请求本身也按同一窗口限频，避免刷屏。
pub(super) const NO_FRAME_TIMEOUT: Duration = Duration::from_secs(3);

/// 画面冻结分级自愈（方案 W7-2）第 2 级的阈值：本轮冻结里第几次关键帧请求触发「重置解码链路」。
///
/// 语义是「上一次请求也没换回任何帧」。静止桌面**合法地**可能 3 s 不产新帧，但被控端每
/// 66 ms 有保活 P 帧（`controlled.rs` 的 `UNCHANGED_RESEND_INTERVAL`），即便这些保活帧全丢，
/// 一次 `RequestKeyframe` 也会在 [`NO_FRAME_TIMEOUT`] 窗口内换回一张 IDR；因此只有连续 **2**
/// 次请求（第 1 次在 3 s，第 2 次在 6 s）都拿不到任何帧才算异常——此时才升级为「重置本地解码
/// 链路并再请一张关键帧」。`1` 表示永不升级；`2` 表示第 2 次请求同拍进入第 2 级。
pub(super) const FREEZE_RESET_AFTER_REQUESTS: u32 = 2;

/// 画面冻结分级自愈第 3 级的阈值：自最近一次收到画面帧起超过它仍无帧 → 结束会话交给上层重连。
///
/// 时间线（正常/静止桌面都不会走到这里）：3 s 第 1 次请求关键帧 → 6 s 第 2 次请求同拍
/// 重置解码链路（丢弃解码器 / 参考链 / 积压）并立即再请一次 IDR → 留 ~4 s 给新解码实例与
/// 对端重新编码恢复；10 s 仍无任何画面帧（连保活 P 帧都没有）即判定本端自愈手段已用尽，以
/// `deliberate: false` 收尾，由 `client-gui` 的自动重连
/// （`crates/client-gui/src/remote/reconnect.rs`：`deliberate == false` 才会重连）重建整条会话。
/// 必须大于 `FREEZE_RESET_AFTER_REQUESTS × NO_FRAME_TIMEOUT`（= 6 s），留出一整个恢复观测窗口。
pub(super) const FREEZE_ABORT_TIMEOUT: Duration = Duration::from_secs(10);

/// 第 3 级收尾时写进 `SessionEnd::reason` 与 `Bye` 的中文原因（单测也按它断言）。
pub(super) const FREEZE_ABORT_REASON: &str =
    "长时间无画面帧且自愈失败（对端采集/编码或解码链路无响应）";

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
pub(super) struct ChainGate {
    broken: bool,
}

impl ChainGate {
    /// 成功入队一张关键帧：IDR 之后的 P 帧可以正常解码，闸门打开。
    pub(super) fn on_keyframe_enqueued(&mut self) {
        self.broken = false;
    }

    /// 有意丢了一帧（或解码侧报告断链）：在下一张关键帧入队前，P 帧一律不放行。
    pub(super) fn on_drop(&mut self) {
        self.broken = true;
    }

    /// 本包是否应被闸门挡下。关键帧永远放行。
    #[must_use]
    pub(super) fn should_drop(self, keyframe: bool) -> bool {
        self.broken && !keyframe
    }

    /// 参考链是否仍处于断开状态（P 帧继续被丢弃）。
    ///
    /// [`KeyframeGate::satisfied`] 用它区分「IDR 解出来了」与「参考链真的恢复了」：
    /// 只有后者才允许结束关键帧等待，否则重试节拍会停摆（见该函数的文档）。
    #[must_use]
    pub(super) fn is_broken(self) -> bool {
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
pub(super) struct KeyframeGate {
    /// 是否在等 IDR（一次「等待事件」）。
    waiting: bool,
    /// 本次等待的最近一次请求目标；重试沿用同一目标，不重复上报。
    desired: Option<(u32, KeyframeReason)>,
    /// 上一次真正发出的时刻。
    last_sent: Option<Instant>,
    /// 当前重试间隔（每次重试成功后翻倍，封顶 [`KEYFRAME_REQUEST_MAX_INTERVAL`]）。
    pub(super) interval: Duration,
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
    pub(super) fn on_break(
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
    pub(super) fn on_tick(&mut self, now: Instant) -> Option<(u32, KeyframeReason)> {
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
    pub(super) fn satisfied(&mut self, chain_broken: bool) {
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
    pub(super) fn on_reset(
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
    pub(super) fn is_waiting(&self) -> bool {
        self.waiting
    }

    fn due(&self, now: Instant) -> bool {
        self.last_sent
            .is_none_or(|sent| now.saturating_duration_since(sent) >= self.interval)
    }
}

/// 无帧看门狗在某一拍上的动作（[`FreezeWatchdog::action`] 的输出）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FreezeAction {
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
pub(super) struct FreezeWatchdog {
    /// 自最近一次收到画面帧以来看门狗已发出的关键帧请求数（收到帧即归 0）。
    pub(super) stall_requests: u32,
    /// 本轮冻结是否已经做过第 2 级「重置解码链路」。
    decode_reset_done: bool,
    /// 最近一次看门狗请求的时刻（[`NO_FRAME_TIMEOUT`] 窗口限频，避免静止桌面刷屏）。
    last_request_at: Option<Instant>,
}

impl FreezeWatchdog {
    /// 收到任何画面帧（视频包 / 补丁）：本轮冻结清零，下次无帧从第 1 级重新起算。
    ///
    /// `last_request_at` 不清也无妨：下次无帧满 [`NO_FRAME_TIMEOUT`] 时它必然也已过期。
    pub(super) fn on_frame(&mut self) {
        self.stall_requests = 0;
        self.decode_reset_done = false;
    }

    /// 当前升级级别（0 = 健康、1 = 已请求关键帧、2 = 已重置解码链路），供日志/断言使用。
    pub(super) fn level(&self) -> u8 {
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
    pub(super) fn action(&self, now: Instant, last_frame_at: Instant) -> FreezeAction {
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
    pub(super) fn on_request(&mut self, now: Instant) -> u32 {
        self.stall_requests = self.stall_requests.saturating_add(1);
        self.last_request_at = Some(now);
        self.stall_requests
    }

    /// 记一次第 2 级重置（其中包含一次立即请求）：返回累计请求数。
    pub(super) fn on_decode_reset(&mut self, now: Instant) -> u32 {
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
pub(super) fn seq_is_gap(expected: Option<u64>, seq: u64, keyframe: bool) -> bool {
    !keyframe && expected.is_some_and(|expected| seq != expected)
}

/// 发一条 `RequestKeyframe` 并上报原因。
pub(super) async fn dispatch_keyframe_request(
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
