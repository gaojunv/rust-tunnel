//! 会话级受损网络矩阵（W7 / Phase 0 的端到端部分）。
//!
//! 与 [`crate::impairment_tests`] 的**可靠层**矩阵互补：这里跑的是控制器 ↔ 被控端的**完整会话**
//! （真实握手 / 加密 / VP9 编解码 / 心跳 / QoS 闭环），只在两端之间插一层可编程字节流整形器。
//! 覆盖 `docs/remote/PERF-OPTIMIZATION-PLAN.md` W7-3 的会话级部分：LAN 基线延迟、带宽受限、
//! 周期性停顿（断流）、网络抖动（RTT 抖动）、高 RTT（单向 200 / 400 ms）、带宽阶跃
//! （4 Mbps → 300 kbps → 4 Mbps；编码档位 2 Mbps）、链路黑洞 1.5 s 后恢复、同一 manager 断线重连，以及
//! 8 s 短长稳 soak（+ `#[ignore]` 的 24 h 轮转长稳入口）。每个场景打印一行汇总（帧数、
//! E2E p50/p95/max、最大帧间隔、长间隔计数），断言阈值留足 CI 调度抖动余量。
//!
//! # 整形器（[`LinkHandle`]）
//!
//! 不引新依赖：在引擎的 `BoxDuplex` 与对端之间放四条内存管道（每方向一进一出），每个方向一对
//! tokio 任务。读任务按 4 KiB 分块读进**有界**队列（8 块；满时对引擎写入施加背压，等价于
//! 瓶颈链路的小缓冲 + TCP 流控），写任务按「到达时刻 + 固定延迟 + 均匀抖动」「链路串行化速率
//! （带宽上限）」「周期性停顿窗口」算出**投递时刻**，`sleep_until` 到点后写入对端。
//!
//! 运行期参数放在 [`LinkControl`]（克隆共享的原子句柄）里：测试脚本可在测量起点后的任意时刻
//! 热更新某方向的带宽上限（[`LinkAction::SetBandwidth`]）或暂停 / 恢复投递（[`LinkAction::SetPaused`]，
//! 暂停即链路黑洞：读入仍进有界队列，队列满后背压堵住引擎写端，恢复后按当时带宽继续投递）。
//!
//! EOF / 错误语义透传：源端 EOF ⇒ 排空已排队块后 `shutdown` 目标写端；目标端写失败 ⇒ 结束
//! 读任务并丢弃队列，对端随后读到 EOF；任何一侧掉线都不会把会话任务永久卡死。
//!
//! # 时间口径
//!
//! 两端在同一进程内，被控端打的 `capture_ts_us` 与控制器侧 [`crate::clock::now_us`] 同源
//! （[`crate::clock`]），因此 E2E = `FrameSink::on_frame` 时刻 − `DecodedFrame::capture_ts_us`，
//! 覆盖「采集完成 → 编码 → 链路延迟/排队 → 解码 → 交给 sink」全链路。所有等待都用真实时钟
//! （tokio 定时器），不用 `start_paused`：虚拟时钟无法表达真实编解码耗时，也无法真实压出
//! 带宽受限下的排队与 QoS 闭环。

use crate::clock::now_us;
use crate::error::{RemoteError, RemoteResult};
use crate::integration_tests::{
    establish_session, fill_rect, solid, OneShotEstablisher, RecordingInput,
};
use crate::manager::{RemoteManager, RemoteManagerConfig};
use crate::screen::{DecodedFrame, DisplayInfo, EncodeOptions, FrameSink, RawFrame, ScreenSource};
use crate::transport::{
    BoxDuplex, EstablishRequest, EstablishedStream, Role, TransportEstablisher, TransportPath,
};
use async_trait::async_trait;
use rust_tunnel_common::protocol::{ControlMessage, RemoteMode, RemoteParams};
use rust_tunnel_common::remote_bridge::RemoteBridge as _;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// 整形器两端内存管道的容量（字节）。刻意不大：真实积压应该落在整形器的有界队列与引擎
/// 自己的发送队列上，而不是被一个巨大的内存管道吃成「假低延迟」。
const PIPE_BUF_BYTES: usize = 32 * 1024;

/// 整形器每块读取的字节数。
const CHUNK_BYTES: usize = 4096;

/// 整形器每方向在途队列的块数上限（8 × 4 KiB = 32 KiB）；满了读任务就停读，对引擎写端施加背压。
const QUEUED_CHUNKS: usize = 8;

/// 被控端画面变化的节拍（≈30 fps：略快于 30 fps 采集节拍，保证每一拍采集都能看到新内容）。
const MOTION_INTERVAL: Duration = Duration::from_millis(30);

/// 等首帧（会话建立 + 首个 IDR）的上限。
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);

/// 抖动与停顿场景里「冻结」的判定阈值（帧间隔）。
const FREEZE_GAP: Duration = Duration::from_millis(500);

// ───────────────────────── 伪随机（xorshift64*） ─────────────────────────

/// xorshift64*：固定种子、可复现；`state` 不得为 0（调用方保证 `| 1`）。
fn next_random(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    *state = x;
    x.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

// ───────────────────────── 字节流整形器 ─────────────────────────

/// 停顿窗口的触发时刻（`OnceLock`）：整形器构造时不启用停顿，测试在测量起点调用 [`Self::arm`]
/// 把它锚定到 `Instant::now()`，这样停顿相位与测量窗口精确对齐（不受会话建立耗时影响）。
#[derive(Clone, Default)]
struct StallClock {
    origin: Arc<OnceLock<Instant>>,
}

impl StallClock {
    /// 锚定停顿起点（幂等：只有第一次调用生效）。
    fn arm(&self) {
        let _ = self.origin.get_or_init(Instant::now);
    }

    /// 已锚定的起点；未 arm 时为 `None`（此时不注入停顿）。
    fn armed(&self) -> Option<Instant> {
        self.origin.get().copied()
    }
}

/// 周期性停顿：从锚点后 `initial_delay` 开始，每 `period` 停 `duration`（期间完全堵住）。
#[derive(Clone)]
struct StallProfile {
    clock: StallClock,
    initial_delay: Duration,
    period: Duration,
    duration: Duration,
}

impl StallProfile {
    /// 把落在停顿窗口内的投递时刻推到该窗口的结束时刻；不在窗口内则原样返回。
    fn delay_past_stall(&self, origin: Instant, at: Instant) -> Instant {
        if at <= origin {
            return at;
        }
        let elapsed = at.saturating_duration_since(origin);
        if elapsed < self.initial_delay {
            return at;
        }
        let after_initial = elapsed.saturating_sub(self.initial_delay);
        let period_ns = self.period.as_nanos().max(1);
        let cycle = after_initial.as_nanos() / period_ns;
        let phase = after_initial.as_nanos() % period_ns;
        if phase >= self.duration.as_nanos() {
            return at;
        }
        let end_ns = self.initial_delay.as_nanos() + cycle * period_ns + self.duration.as_nanos();
        origin + Duration::from_nanos(u64::try_from(end_ns).unwrap_or(u64::MAX))
    }
}

// ───────────────────────── 整形器热更新控制 ─────────────────────────

/// 链路方向：`Forward` = 控制器 → 被控端（输入 / 心跳 / QoS 反馈），
/// `Reverse` = 被控端 → 控制器（视频）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkDir {
    Forward,
    Reverse,
}

impl LinkDir {
    const fn index(self) -> usize {
        match self {
            Self::Forward => 0,
            Self::Reverse => 1,
        }
    }
}

/// 不限速哨兵（`AtomicU64` 存不下 `Option`）。
const UNLIMITED_BPS: u64 = u64::MAX;

/// 暂停投递期间泵的轮询间隔（只影响恢复延迟，不影响正确性）。
const PAUSE_POLL: Duration = Duration::from_millis(5);

/// 单个方向的热更新状态：带宽上限 / 是否暂停投递。
struct LinkDirectionState {
    /// `UNLIMITED_BPS` = 不限速；否则当前带宽上限（bit/s）。
    bandwidth_bps: AtomicU64,
    /// `true` = 暂停投递（链路黑洞）：读任务照常把字节排进有界队列，队列满后由背压堵住
    /// 引擎写端；写任务暂停写出，恢复后继续按当时生效的带宽投递。
    paused: AtomicBool,
}

impl LinkDirectionState {
    fn new(bandwidth_bps: Option<u64>) -> Self {
        Self {
            bandwidth_bps: AtomicU64::new(bandwidth_bps.unwrap_or(UNLIMITED_BPS)),
            paused: AtomicBool::new(false),
        }
    }
}

/// 可克隆的整形器控制句柄：会话运行中由测试脚本热更新带宽上限或暂停 / 恢复投递。
#[derive(Clone)]
struct LinkControl {
    dirs: Arc<[LinkDirectionState; 2]>,
}

impl LinkControl {
    /// 初始带宽取自两条 [`LinkProfile`]；初始不暂停。
    fn new(forward_bps: Option<u64>, reverse_bps: Option<u64>) -> Self {
        Self {
            dirs: Arc::new([
                LinkDirectionState::new(forward_bps),
                LinkDirectionState::new(reverse_bps),
            ]),
        }
    }

    /// 热更新某方向的带宽上限（bit/s）；`None` = 不限速。
    fn set_bandwidth(&self, dir: LinkDir, bits_per_second: Option<u64>) {
        self.dirs[dir.index()]
            .bandwidth_bps
            .store(bits_per_second.unwrap_or(UNLIMITED_BPS), Ordering::Relaxed);
    }

    /// 当前生效的带宽上限；`None` = 不限速。
    fn bandwidth(&self, dir: LinkDir) -> Option<u64> {
        let raw = self.dirs[dir.index()].bandwidth_bps.load(Ordering::Relaxed);
        (raw != UNLIMITED_BPS).then_some(raw)
    }

    /// 暂停 / 恢复某方向的投递。
    fn set_paused(&self, dir: LinkDir, paused: bool) {
        self.dirs[dir.index()]
            .paused
            .store(paused, Ordering::Relaxed);
    }

    /// 当前是否处于暂停投递。
    fn is_paused(&self, dir: LinkDir) -> bool {
        self.dirs[dir.index()].paused.load(Ordering::Relaxed)
    }
}

/// 一个方向上的链路参数（控制器 → 被控端，或被控端 → 控制器）。
#[derive(Clone)]
struct LinkProfile {
    /// 固定单向延迟。
    delay: Duration,
    /// 均匀抖动半幅：每块在 `delay ± jitter` 内偏移（钳到非负）。
    jitter: Duration,
    /// 抖动 PRNG 种子。
    seed: u64,
    /// 单向带宽上限的初始值（bit/s）；`None` = 不限速。运行时以 [`LinkControl`] 为准。
    bandwidth_bps: Option<u64>,
    /// 周期性停顿；`None` = 不停顿。
    stall: Option<StallProfile>,
}

impl LinkProfile {
    /// 纯延迟链路（无抖动 / 不限速 / 不停顿）。
    fn new(delay: Duration) -> Self {
        Self {
            delay,
            jitter: Duration::ZERO,
            seed: 0x9E37_79B9_7F4A_7C15,
            bandwidth_bps: None,
            stall: None,
        }
    }

    /// 加均匀抖动（固定种子，可复现）。
    fn with_jitter(mut self, jitter: Duration, seed: u64) -> Self {
        self.jitter = jitter;
        self.seed = seed | 1;
        self
    }

    /// 加单向带宽上限（bit/s）。
    fn with_bandwidth(mut self, bits_per_second: u64) -> Self {
        self.bandwidth_bps = Some(bits_per_second);
        self
    }

    /// 加周期性停顿。
    fn with_stall(mut self, stall: StallProfile) -> Self {
        self.stall = Some(stall);
        self
    }
}

/// 按「块大小 / 速率」算串行化占用链路的时间（字节 → bit → 秒）。
fn serialization_time(bytes: usize, bits_per_second: u64) -> Duration {
    let bits = u64::try_from(bytes).unwrap_or(u64::MAX).saturating_mul(8);
    let nanos = u128::from(bits).saturating_mul(1_000_000_000) / u128::from(bits_per_second.max(1));
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

/// 一个方向上的整形泵：把 `src` 读出的字节按 `profile` 延迟 / 抖动 / 停顿，
/// 并按 `control` 上当前生效的带宽上限与暂停标志投递到 `dst`。
fn spawn_pump(
    src: DuplexStream,
    dst: DuplexStream,
    profile: LinkProfile,
    dir: LinkDir,
    control: LinkControl,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let (tx, mut rx) = mpsc::channel::<(Instant, Vec<u8>)>(QUEUED_CHUNKS);
        let reader = tokio::spawn(async move {
            let mut src = src;
            let mut buf = vec![0_u8; CHUNK_BYTES];
            loop {
                match src.read(&mut buf).await {
                    // EOF 或读错误：结束读任务（丢弃发送端 ⇒ 写任务排空后关闭目标）。
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let arrived = Instant::now();
                        if tx.send((arrived, buf[..n].to_vec())).await.is_err() {
                            // 写任务已退出（对端断开）。
                            break;
                        }
                    }
                }
            }
        });

        let mut dst = dst;
        let mut rng = profile.seed | 1;
        let delay_us = i64::try_from(profile.delay.as_micros()).unwrap_or(i64::MAX);
        let jitter_us = i64::try_from(profile.jitter.as_micros()).unwrap_or(i64::MAX);
        let mut link_free: Option<Instant> = None;
        let mut last_delivery: Option<Instant> = None;

        while let Some((arrived, chunk)) = rx.recv().await {
            let offset_us = if jitter_us > 0 {
                let span = u64::try_from(jitter_us.saturating_mul(2).saturating_add(1))
                    .unwrap_or(u64::MAX)
                    .max(1);
                let raw = i64::try_from(next_random(&mut rng) % span).unwrap_or(0);
                delay_us.saturating_add(raw - jitter_us).max(0)
            } else {
                delay_us.max(0)
            };
            let ready = arrived + Duration::from_micros(u64::try_from(offset_us).unwrap_or(0));
            let mut delivery = ready;
            if let Some(free) = link_free {
                delivery = delivery.max(free);
            }
            if let Some(last) = last_delivery {
                delivery = delivery.max(last);
            }
            if let Some(stall) = profile.stall.as_ref() {
                if let Some(origin) = stall.clock.armed() {
                    delivery = stall.delay_past_stall(origin, delivery);
                }
            }
            // 等到投递时刻；链路被暂停（黑洞）期间保持阻塞，恢复后继续（投递时刻已过则立刻写出）。
            loop {
                if control.is_paused(dir) {
                    tokio::time::sleep(PAUSE_POLL).await;
                } else if delivery > Instant::now() {
                    tokio::time::sleep_until(delivery).await;
                } else {
                    break;
                }
            }
            if dst.write_all(&chunk).await.is_err() {
                // 对端已关闭读端：丢弃队列并退出，读任务会在 send 失败后自行结束。
                break;
            }
            let delivered = Instant::now();
            last_delivery = Some(delivered);
            // 带宽上限每个块现读（写出之后再算下一块的串行化占用）：热更新从下一块起生效，
            // 暂停期间积压的块在恢复后按当时的生效带宽串行化，不会一次性突发放行。
            link_free = control
                .bandwidth(dir)
                .map(|bps| delivered + serialization_time(chunk.len(), bps));
        }
        let _ = dst.shutdown().await;
        drop(rx);
        reader.abort();
    })
}

/// 把两条单向管道拼成一个双向 `BoxDuplex`（读端 / 写端来自不同管道）。
struct SplitDuplex {
    read: DuplexStream,
    write: DuplexStream,
}

impl AsyncRead for SplitDuplex {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.read).poll_read(cx, buf)
    }
}

impl AsyncWrite for SplitDuplex {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.write).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.write).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.write).poll_shutdown(cx)
    }
}

/// 整形器泵任务的守卫：drop 时 abort 所有泵，避免测试结束后留下后台任务。
struct LinkGuard {
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for LinkGuard {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// 一对经过整形器的会话流：`ctrl` 给控制器引擎，`ctld` 给被控端引擎。
struct LinkHandle {
    ctrl: BoxDuplex,
    ctld: BoxDuplex,
    /// 运行期热更新句柄（测试脚本 clone 后改带宽 / 暂停投递）。
    control: LinkControl,
    guard: LinkGuard,
}

impl LinkHandle {
    /// `forward` 整形「控制器 → 被控端」，`reverse` 整形「被控端 → 控制器」。
    fn new(forward: LinkProfile, reverse: LinkProfile) -> Self {
        let control = LinkControl::new(forward.bandwidth_bps, reverse.bandwidth_bps);
        let (ctrl_out_w, pump_ctrl_in_r) = tokio::io::duplex(PIPE_BUF_BYTES);
        let (pump_ctrl_out_w, ctld_in_r) = tokio::io::duplex(PIPE_BUF_BYTES);
        let (ctld_out_w, pump_ctld_in_r) = tokio::io::duplex(PIPE_BUF_BYTES);
        let (pump_ctld_out_w, ctrl_in_r) = tokio::io::duplex(PIPE_BUF_BYTES);
        let tasks = vec![
            spawn_pump(
                pump_ctrl_in_r,
                pump_ctrl_out_w,
                forward,
                LinkDir::Forward,
                control.clone(),
            ),
            spawn_pump(
                pump_ctld_in_r,
                pump_ctld_out_w,
                reverse,
                LinkDir::Reverse,
                control.clone(),
            ),
        ];
        Self {
            ctrl: Box::new(SplitDuplex {
                read: ctrl_in_r,
                write: ctrl_out_w,
            }),
            ctld: Box::new(SplitDuplex {
                read: ctld_in_r,
                write: ctld_out_w,
            }),
            control,
            guard: LinkGuard { tasks },
        }
    }
}

// ───────────────────────── 测试替身：采集源 / 画面上报 ─────────────────────────

/// 可按测试控制改像素的采集源：支持「小块移动改色」与「整帧伪随机噪声」两种变化模式。
struct MatrixScreen {
    width: u32,
    height: u32,
    frame: Mutex<RawFrame>,
}

impl MatrixScreen {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            frame: Mutex::new(solid(0, width, height, [20, 30, 44, 255])),
        }
    }

    fn frame_mut(&self) -> MutexGuard<'_, RawFrame> {
        self.frame.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 小块变化：移动并改色一个 1/4 × 1/4 的块（模拟光标 / 小控件重绘，码率需求低）。
    fn mutate_block(&self, tick: u32) {
        let mut frame = self.frame_mut();
        let block_w = (self.width / 4).max(8);
        let block_h = (self.height / 4).max(8);
        let x = tick.wrapping_mul(29) % (self.width - block_w + 1);
        let y = tick.wrapping_mul(17) % (self.height - block_h + 1);
        let t = tick.to_le_bytes();
        let color = [
            t[0].wrapping_add(40),
            t[1].wrapping_mul(3).wrapping_add(80),
            t[2] ^ 0x5A,
            255,
        ];
        fill_rect(&mut frame, x, y, block_w, block_h, color);
    }

    /// 整帧噪声变化：每个像素每拍都变（VP9 CBR 会把出码灌到目标码率，用来打满带宽上限）。
    fn mutate_noise(&self, tick: u64) {
        let mut frame = self.frame_mut();
        let mut rng = tick.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xA24B_AED4_963E_E407;
        for px in frame.rgba.as_chunks_mut::<4>().0 {
            let bytes = next_random(&mut rng).to_le_bytes();
            px[0] = bytes[0];
            px[1] = bytes[1];
            px[2] = bytes[2];
            px[3] = 255;
        }
    }
}

impl ScreenSource for MatrixScreen {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![DisplayInfo {
            id: 0,
            width: self.width,
            height: self.height,
            name: "matrix".to_owned(),
            primary: true,
        }]
    }

    fn capture(&self, display: u32) -> RemoteResult<RawFrame> {
        let mut frame = self.frame_mut().clone();
        frame.display = display;
        Ok(frame)
    }
}

/// 控制器收到的每一帧的记录（到达时刻与采集时间戳同用 [`crate::clock::now_us`]）。
#[derive(Debug, Clone)]
struct FrameRecord {
    /// `FrameSink::on_frame` 被调用的时刻（µs，本进程单调时钟）。
    at_us: u64,
    /// E2E 延迟（µs）：`at_us - capture_ts_us`；时间戳缺失或倒挂时为 `None`。
    e2e_us: Option<u64>,
    /// 解码帧携带的对端采集时间戳（µs，被控端单调时钟）。
    capture_ts_us: u64,
    /// 解码帧序号（对端递增）。
    seq: u64,
    width: u32,
    height: u32,
    rgba_bytes: usize,
    has_nv12: bool,
}

/// 记录逐帧到达时刻 / 尺寸 / 采集时间戳的 `FrameSink`。
#[derive(Default)]
struct TimingSink {
    frames: Mutex<Vec<FrameRecord>>,
    closed: Mutex<Option<String>>,
    displays: Mutex<usize>,
}

impl TimingSink {
    fn snapshot(&self) -> Vec<FrameRecord> {
        self.frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn count(&self) -> usize {
        self.frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    fn closed_reason(&self) -> Option<String> {
        self.closed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn display_count(&self) -> usize {
        *self.displays.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl FrameSink for TimingSink {
    fn on_displays(&self, displays: Vec<DisplayInfo>) {
        *self.displays.lock().unwrap_or_else(PoisonError::into_inner) = displays.len();
    }

    fn on_frame(&self, frame: DecodedFrame) {
        let at_us = now_us();
        let e2e_us = if frame.capture_ts_us > 0 && at_us >= frame.capture_ts_us {
            Some(at_us - frame.capture_ts_us)
        } else {
            None
        };
        let record = FrameRecord {
            at_us,
            e2e_us,
            capture_ts_us: frame.capture_ts_us,
            seq: frame.seq,
            width: frame.width,
            height: frame.height,
            rgba_bytes: frame.rgba.len(),
            has_nv12: frame.nv12.is_some(),
        };
        self.frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record);
    }

    fn on_closed(&self, reason: String) {
        *self.closed.lock().unwrap_or_else(PoisonError::into_inner) = Some(reason);
    }
}

// ───────────────────────── 管理器 / 场景驱动 ─────────────────────────

/// 与 `integration_tests::manager` 同构，但编码参数可配（基线 30 fps / 2 Mbps 档位）。
fn matrix_manager(
    establisher: Arc<dyn crate::transport::TransportEstablisher>,
    enabled: bool,
    name: &str,
    encode: EncodeOptions,
) -> Arc<RemoteManager> {
    RemoteManager::new(RemoteManagerConfig {
        server_host: "tunnel.example:8080".to_owned(),
        self_client_name: name.to_owned(),
        platform: "linux".to_owned(),
        displays: 1,
        enabled,
        establisher,
        allow_native_resolution: false,
        encode,
        share_dir: None,
        download_dir: std::env::temp_dir(),
        approval_policy: crate::approval::ApprovalPolicy::Auto,
        h264_encoder_factory: None,
        h264_decoder_factory: None,
        h265_encoder_factory: None,
        h265_decoder_factory: None,
        lazy_decoder_factories: None,
        controller_prefer_h265: true,
        controller_prefer_444: false,
        allow_444: false,
        audio_source: None,
        audio_sink: None,
        audio_enabled: false,
        audio_allowed: Arc::new(AtomicBool::new(true)),
        punch_migration: false,
    })
}

/// 档位：2000 kbps 上限 / 1.0 缩放 / 30 fps。
fn encode_30fps() -> EncodeOptions {
    EncodeOptions {
        target_bitrate_kbps: 2000,
        scale: 1.0,
        max_fps: 30,
    }
}

/// 被控端制造画面变化的方式。
#[derive(Clone, Copy)]
enum MotionMode {
    /// 每拍移动并改色一小块区域。
    Block,
    /// 每拍整帧伪随机噪声（码率需求顶到 CBR 目标）。
    Noise,
    /// 小块变化为主，每 ~1.8 s（60 拍）连续 2 拍整帧重绘（模拟偶发大面积刷新）。
    Mixed,
}

/// 测量起点之后要施加到整形器上的热更新事件（`at` 相对测量起点 `t0`）。
#[derive(Clone, Copy)]
struct LinkEvent {
    at: Duration,
    action: LinkAction,
}

/// 热更新动作：改某方向带宽上限，或暂停 / 恢复某方向投递。
#[derive(Clone, Copy)]
enum LinkAction {
    SetBandwidth { dir: LinkDir, bps: Option<u64> },
    SetPaused { dir: LinkDir, paused: bool },
}

/// 一次会话级场景的配置。
struct RunConfig {
    name: &'static str,
    /// 控制器 → 被控端（输入 / 心跳 / QoS 反馈）的链路。
    forward: LinkProfile,
    /// 被控端 → 控制器（视频）的链路。
    reverse: LinkProfile,
    width: u32,
    height: u32,
    encode: EncodeOptions,
    motion: MotionMode,
    duration: Duration,
    /// 测量起点后按 `at` 依次执行的热更新脚本；空 = 链路参数恒定。
    script: Vec<LinkEvent>,
}

/// 采样到的被控端编码侧读数（来自 `RemoteManager::snapshot`，约每 100 ms 一次）。
#[derive(Debug, Clone, Copy)]
struct EncodeSample {
    kbps: Option<u32>,
    fps: Option<u32>,
    dims: Option<(u32, u32)>,
}

/// 一次场景跑完后的原始观测。
struct RunResult {
    t0_us: u64,
    t1_us: u64,
    records: Vec<FrameRecord>,
    closed: Option<String>,
    /// 测量结束时控制器侧是否仍有活跃会话（未被异常清理）。
    active_at_end: bool,
    displays: usize,
    encode_trace: Vec<EncodeSample>,
}

/// 启动采集源变化任务：按 `mode` 每 [`MOTION_INTERVAL`] 改一次画面；返回停止标志与任务句柄。
fn spawn_motion(screen: Arc<MatrixScreen>, mode: MotionMode) -> (Arc<AtomicBool>, JoinHandle<()>) {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_task = Arc::clone(&stop);
    let task = tokio::spawn(async move {
        let mut tick: u32 = 1;
        while !stop_task.load(Ordering::Relaxed) {
            match mode {
                MotionMode::Block => screen.mutate_block(tick),
                MotionMode::Noise => screen.mutate_noise(u64::from(tick)),
                // 每 60 拍（≈1.8 s）连做 2 拍整帧重绘，其余拍为小块变化。
                MotionMode::Mixed => {
                    if tick % 60 < 2 {
                        screen.mutate_noise(u64::from(tick));
                    } else {
                        screen.mutate_block(tick);
                    }
                }
            }
            tick = tick.wrapping_add(1);
            tokio::time::sleep(MOTION_INTERVAL).await;
        }
    });
    (stop, task)
}

/// 按 `at` 升序把热更新事件施加到整形器；等待锚定到测量起点 `origin`。
fn spawn_link_script(
    control: &LinkControl,
    events: &[LinkEvent],
    origin: Instant,
) -> Option<JoinHandle<()>> {
    if events.is_empty() {
        return None;
    }
    let control = control.clone();
    let mut ordered: Vec<LinkEvent> = events.to_vec();
    ordered.sort_by_key(|event| event.at);
    Some(tokio::spawn(async move {
        for event in ordered {
            let due = origin + event.at;
            if due > Instant::now() {
                tokio::time::sleep_until(due).await;
            }
            match event.action {
                LinkAction::SetBandwidth { dir, bps } => control.set_bandwidth(dir, bps),
                LinkAction::SetPaused { dir, paused } => control.set_paused(dir, paused),
            }
        }
    }))
}

/// 真实跑起一次 controller ↔ controlled 会话，按 `cfg.duration` 持续制造画面变化并观测。
async fn run_session(cfg: &RunConfig) -> RunResult {
    let LinkHandle {
        ctrl: ctrl_stream,
        ctld: ctld_stream,
        control,
        guard: _link_guard,
    } = LinkHandle::new(cfg.forward.clone(), cfg.reverse.clone());
    let ctrl = matrix_manager(
        Arc::new(OneShotEstablisher::new(ctrl_stream, true)),
        false,
        "home-nas",
        cfg.encode,
    );
    let ctld = matrix_manager(
        Arc::new(OneShotEstablisher::new(ctld_stream, false)),
        true,
        "office-pc",
        cfg.encode,
    );
    let sink = Arc::new(TimingSink::default());
    ctrl.install_frame_sink(Arc::clone(&sink) as Arc<dyn FrameSink>);
    let screen = Arc::new(MatrixScreen::new(cfg.width, cfg.height));
    ctld.install_platform(
        Arc::clone(&screen) as Arc<dyn ScreenSource>,
        Arc::new(RecordingInput::default()),
    );
    establish_session(&ctrl, &ctld).await;

    // 等首帧（首帧是关键帧，包含会话建立 + 编码器初始化 + 首个 IDR 的耗时）。
    let wait_started = Instant::now();
    while sink.count() == 0
        && sink.closed_reason().is_none()
        && wait_started.elapsed() < FIRST_FRAME_TIMEOUT
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        sink.count() >= 1,
        "{}: {} s 内未收到首帧（closed={:?}）",
        cfg.name,
        FIRST_FRAME_TIMEOUT.as_secs(),
        sink.closed_reason()
    );

    // 测量起点：此刻锚定停顿相位、热更新脚本与画面变化。
    for profile in [&cfg.forward, &cfg.reverse] {
        if let Some(stall) = profile.stall.as_ref() {
            stall.clock.arm();
        }
    }
    let t0_instant = Instant::now();
    let t0_us = now_us();
    let script = spawn_link_script(&control, &cfg.script, t0_instant);
    let (stop, motion) = spawn_motion(Arc::clone(&screen), cfg.motion);

    let deadline = t0_instant + cfg.duration;
    let mut encode_trace = Vec::new();
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let interval = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(100));
        tokio::time::sleep(interval).await;
        let ui = ctld.snapshot();
        encode_trace.push(EncodeSample {
            kbps: ui.encode_kbps,
            fps: ui.encode_fps,
            dims: ui.encode_dims,
        });
    }
    stop.store(true, Ordering::Relaxed);
    let _ = motion.await;
    if let Some(script) = script {
        script.abort();
    }
    let t1_us = now_us();
    let records: Vec<FrameRecord> = sink
        .snapshot()
        .into_iter()
        .filter(|record| record.at_us >= t0_us && record.at_us <= t1_us)
        .collect();
    let closed = sink.closed_reason();
    let active_at_end = ctrl.snapshot().active.is_some();
    let displays = sink.display_count();
    ctrl.abort_active();
    RunResult {
        t0_us,
        t1_us,
        records,
        closed,
        active_at_end,
        displays,
        encode_trace,
    }
}

// ───────────────────────── 汇总结算 / 打印 ─────────────────────────

/// 一个场景的统计汇总。
struct Summary {
    frames: usize,
    e2e_p50_us: u64,
    e2e_p95_us: u64,
    e2e_max_us: u64,
    max_gap_us: u64,
    long_gaps: usize,
    bad_frames: usize,
    missing_ts: usize,
}

/// 整数百分位（`numerator` = 50 / 95 …），避免浮点 cast。
fn percentile_us(sorted: &[u64], numerator: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let count = sorted.len();
    let rank = (count * numerator).div_ceil(100).max(1);
    sorted[rank.min(count) - 1]
}

/// 一帧的尺寸 / 载荷是否自洽：宽高在原始尺寸内，且要么有 NV12、要么 RGBA 字节数 = 宽 × 高 × 4。
fn frame_is_valid(record: &FrameRecord, max_dims: (u32, u32)) -> bool {
    if record.width == 0
        || record.height == 0
        || record.width > max_dims.0
        || record.height > max_dims.1
    {
        return false;
    }
    if record.has_nv12 {
        return true;
    }
    record
        .width
        .checked_mul(record.height)
        .and_then(|pixels| pixels.checked_mul(4))
        .and_then(|bytes| usize::try_from(bytes).ok())
        .is_some_and(|bytes| bytes == record.rgba_bytes)
}

/// 结算窗口内的帧记录：E2E 分位、首尾含入的帧间隔、无效帧 / 缺时间戳计数。
fn summarize(
    records: &[FrameRecord],
    window: (u64, u64),
    gap_threshold_us: u64,
    max_dims: (u32, u32),
) -> Summary {
    let mut e2e: Vec<u64> = records.iter().filter_map(|record| record.e2e_us).collect();
    e2e.sort_unstable();
    let mut max_gap_us = 0_u64;
    let mut long_gaps = 0_usize;
    let mut prev = window.0;
    for record in records {
        let gap = record.at_us.saturating_sub(prev);
        max_gap_us = max_gap_us.max(gap);
        if gap > gap_threshold_us {
            long_gaps += 1;
        }
        prev = prev.max(record.at_us);
    }
    let tail_gap = window.1.saturating_sub(prev);
    max_gap_us = max_gap_us.max(tail_gap);
    if tail_gap > gap_threshold_us {
        long_gaps += 1;
    }
    let bad_frames = records
        .iter()
        .filter(|record| !frame_is_valid(record, max_dims))
        .count();
    let missing_ts = records
        .iter()
        .filter(|record| record.e2e_us.is_none())
        .count();
    Summary {
        frames: records.len(),
        e2e_p50_us: percentile_us(&e2e, 50),
        e2e_p95_us: percentile_us(&e2e, 95),
        e2e_max_us: e2e.last().copied().unwrap_or(0),
        max_gap_us,
        long_gaps,
        bad_frames,
        missing_ts,
    }
}

/// 微秒 → `"毫秒.微秒后三位"` 文本（整数运算，避免浮点 cast 告警）。
fn ms_text(us: u64) -> String {
    let whole = us / 1000;
    let frac = us % 1000;
    format!("{whole}.{frac:03}")
}

/// 打印一行场景汇总（`--nocapture` 可见）。
fn print_summary(summary: &Summary, name: &str, extra: &str) {
    let p50 = ms_text(summary.e2e_p50_us);
    let p95 = ms_text(summary.e2e_p95_us);
    let max = ms_text(summary.e2e_max_us);
    let gap = ms_text(summary.max_gap_us);
    let frames = summary.frames;
    let long = summary.long_gaps;
    let bad = summary.bad_frames;
    let missing = summary.missing_ts;
    println!(
        "[session-matrix] {name}: frames={frames} e2e_p50={p50}ms e2e_p95={p95}ms e2e_max={max}ms \
         max_gap={gap}ms long_gaps={long} bad_frames={bad} missing_ts={missing} {extra}"
    );
}

/// 窗口 `[start_us, end_us]` 内到达帧的 E2E 样本（升序）。
fn e2e_in_window(records: &[FrameRecord], start_us: u64, end_us: u64) -> Vec<u64> {
    let mut values: Vec<u64> = records
        .iter()
        .filter(|record| record.at_us >= start_us && record.at_us <= end_us)
        .filter_map(|record| record.e2e_us)
        .collect();
    values.sort_unstable();
    values
}

/// 对整段测量窗口做汇总（`gap_threshold_us` 按场景给定）。
fn summarize_result(result: &RunResult, gap_threshold_us: u64, max_dims: (u32, u32)) -> Summary {
    summarize(
        &result.records,
        (result.t0_us, result.t1_us),
        gap_threshold_us,
        max_dims,
    )
}

/// 窗口内第一帧（`at_us >= at_us`）的到达时刻；没有则 `None`。
fn first_frame_at_or_after(records: &[FrameRecord], at_us: u64) -> Option<u64> {
    records
        .iter()
        .find(|record| record.at_us >= at_us)
        .map(|record| record.at_us)
}

/// 编码侧读数里的最小 / 最后一条生效码率（kbps）。
fn kbps_range(trace: &[EncodeSample]) -> (Option<u32>, Option<u32>) {
    let known: Vec<u32> = trace.iter().filter_map(|sample| sample.kbps).collect();
    let min = known.iter().copied().min();
    let last = known.last().copied();
    (min, last)
}

// ───────────────────────── 场景矩阵 ─────────────────────────

/// 场景 1：LAN 基线（单向 1 ms 延迟、无限速）——E2E 低、帧连续、无长冻结。
#[tokio::test]
async fn baseline_lan_latency_stays_low() {
    let cfg = RunConfig {
        name: "baseline_lan",
        forward: LinkProfile::new(Duration::from_millis(1)),
        reverse: LinkProfile::new(Duration::from_millis(1)),
        width: 320,
        height: 240,
        encode: encode_30fps(),
        motion: MotionMode::Block,
        duration: Duration::from_millis(2400),
        script: Vec::new(),
    };
    let result = run_session(&cfg).await;
    let summary = summarize(
        &result.records,
        (result.t0_us, result.t1_us),
        u64::try_from(FREEZE_GAP.as_micros()).unwrap_or(u64::MAX),
        (cfg.width, cfg.height),
    );
    print_summary(&summary, cfg.name, &format!("closed={:?}", result.closed));

    assert!(
        result.closed.is_none(),
        "会话不应被关闭：{:?}",
        result.closed
    );
    assert_eq!(result.displays, 1, "应收到显示器列表");
    assert_eq!(summary.bad_frames, 0, "所有解码帧都应尺寸/载荷自洽");
    assert_eq!(summary.missing_ts, 0, "所有帧都应带 capture_ts_us");
    assert!(
        summary.frames >= 30,
        "2.4 s @30 fps 应收到足够帧，实得 {}",
        summary.frames
    );
    assert!(
        summary.e2e_p50_us < 80_000,
        "LAN 基线 E2E p50 应 < 80 ms，实得 {} ms",
        ms_text(summary.e2e_p50_us)
    );
    assert!(
        summary.e2e_p95_us < 150_000,
        "LAN 基线 E2E p95 应 < 150 ms，实得 {} ms",
        ms_text(summary.e2e_p95_us)
    );
    assert!(
        summary.max_gap_us < 500_000,
        "LAN 基线不应出现 >500 ms 冻结，实得最长帧间隔 {} ms",
        ms_text(summary.max_gap_us)
    );
    assert_eq!(summary.long_gaps, 0, "LAN 基线不应有 >500 ms 的帧间隔");
}

/// 场景 2：抖动（单向 10 ms ± 15 ms）——帧持续到达，E2E p95 有界。
#[tokio::test]
async fn jitter_keeps_frames_flowing_with_bounded_latency() {
    let cfg = RunConfig {
        name: "jitter_10ms_pm15ms",
        forward: LinkProfile::new(Duration::from_millis(10))
            .with_jitter(Duration::from_millis(15), 0x1234_5678),
        reverse: LinkProfile::new(Duration::from_millis(10))
            .with_jitter(Duration::from_millis(15), 0x9E37_79B9),
        width: 320,
        height: 240,
        encode: encode_30fps(),
        motion: MotionMode::Block,
        duration: Duration::from_millis(2400),
        script: Vec::new(),
    };
    let result = run_session(&cfg).await;
    let summary = summarize(
        &result.records,
        (result.t0_us, result.t1_us),
        u64::try_from(FREEZE_GAP.as_micros()).unwrap_or(u64::MAX),
        (cfg.width, cfg.height),
    );
    print_summary(&summary, cfg.name, &format!("closed={:?}", result.closed));

    assert!(
        result.closed.is_none(),
        "会话不应被关闭：{:?}",
        result.closed
    );
    assert_eq!(summary.bad_frames, 0, "所有解码帧都应尺寸/载荷自洽");
    assert_eq!(summary.missing_ts, 0, "所有帧都应带 capture_ts_us");
    assert!(
        summary.frames >= 30,
        "2.4 s @30 fps 在抖动下仍应收到足够帧，实得 {}",
        summary.frames
    );
    assert!(
        summary.e2e_p95_us < 250_000,
        "单向 10±15 ms 抖动下 E2E p95 应 < 250 ms，实得 {} ms",
        ms_text(summary.e2e_p95_us)
    );
    assert!(
        summary.max_gap_us < 500_000,
        "抖动不应造成 >500 ms 冻结，实得最长帧间隔 {} ms",
        ms_text(summary.max_gap_us)
    );
    assert_eq!(summary.long_gaps, 0, "抖动场景不应有 >500 ms 的帧间隔");
}

/// 场景 3：周期性停顿（每 2 s 双向全堵 300 ms）——停顿期间画面停更，恢复后 ≤1 s 内继续出帧，
/// 恢复后的 E2E 回到基线量级；不要求零丢帧。
#[tokio::test]
async fn periodic_stall_resumes_quickly_and_latency_recovers() {
    let clock = StallClock::default();
    let stall = StallProfile {
        clock: clock.clone(),
        initial_delay: Duration::from_millis(1200),
        period: Duration::from_millis(2000),
        duration: Duration::from_millis(300),
    };
    let cfg = RunConfig {
        name: "stall_every_2s_for_300ms",
        forward: LinkProfile::new(Duration::from_millis(1)).with_stall(stall.clone()),
        reverse: LinkProfile::new(Duration::from_millis(1)).with_stall(stall),
        width: 320,
        height: 240,
        encode: encode_30fps(),
        motion: MotionMode::Block,
        duration: Duration::from_millis(3800),
        script: Vec::new(),
    };
    let result = run_session(&cfg).await;
    let summary = summarize(
        &result.records,
        (result.t0_us, result.t1_us),
        u64::try_from(FREEZE_GAP.as_micros()).unwrap_or(u64::MAX),
        (cfg.width, cfg.height),
    );

    // 第一次停顿窗口：[t0 + 1.2 s, t0 + 1.5 s)；第二次在 [t0 + 3.2 s, t0 + 3.5 s)。
    let stall1_end_us = result.t0_us + 1_500_000;
    let stall2_start_us = result.t0_us + 3_200_000;
    let recovery_frame = result
        .records
        .iter()
        .find(|record| record.at_us > stall1_end_us)
        .map(|record| record.at_us);
    let recovery_ms = recovery_frame.map_or(u64::MAX, |at| at.saturating_sub(stall1_end_us) / 1000);
    let post_stall_e2e = e2e_in_window(
        &result.records,
        stall1_end_us + 250_000,
        stall2_start_us.saturating_sub(100_000),
    );
    let post_stall_p95 = percentile_us(&post_stall_e2e, 95);
    print_summary(
        &summary,
        cfg.name,
        &format!(
            "stall1_end={}ms recovery={}ms post_stall_p95={}ms closed={:?}",
            ms_text(stall1_end_us - result.t0_us),
            recovery_ms,
            ms_text(post_stall_p95),
            result.closed
        ),
    );

    assert!(
        result.closed.is_none(),
        "会话不应被关闭：{:?}",
        result.closed
    );
    assert_eq!(summary.bad_frames, 0, "所有解码帧都应尺寸/载荷自洽");
    assert_eq!(summary.missing_ts, 0, "所有帧都应带 capture_ts_us");
    assert!(
        summary.frames >= 60,
        "3.8 s @30 fps 扣掉两次 300 ms 停顿仍应收到足够帧，实得 {}",
        summary.frames
    );
    assert!(
        summary.max_gap_us >= 200_000,
        "停顿应真的堵住画面（最长帧间隔应 ≥ 200 ms），实得 {} ms（整形器未生效？）",
        ms_text(summary.max_gap_us)
    );
    assert!(
        summary.max_gap_us < 900_000,
        "单向 300 ms 停顿不应造成 >900 ms 冻结，实得 {} ms",
        ms_text(summary.max_gap_us)
    );
    let recovery_at = recovery_frame.expect("停顿结束后应恢复出帧");
    assert!(
        recovery_at <= stall1_end_us + 1_000_000,
        "停顿结束后应在 1 s 内恢复出帧，实际晚了 {} ms",
        ms_text(recovery_at - stall1_end_us)
    );
    assert!(
        post_stall_e2e.len() >= 15,
        "恢复后到下次停顿前应收到足够帧，实得 {}",
        post_stall_e2e.len()
    );
    assert!(
        post_stall_p95 < 200_000,
        "恢复后 E2E p95 应回到阈值内（< 200 ms），实得 {} ms",
        ms_text(post_stall_p95)
    );
    assert!(
        result
            .records
            .iter()
            .any(|record| record.at_us > result.t0_us + 3_500_000),
        "第二次停顿结束后应继续恢复出帧"
    );
}

/// 场景 4：带宽受限（被控端上行 800 kbps，画面整帧噪声把码率需求顶到 2 Mbps 档位）——
/// 画面持续更新（不冻结 >1 s）、逐帧可解、E2E 有界。编码侧读数（生效码率 / 实测帧率）照常
/// 打印在汇总行；注意当前 `NETWORK_LIMITS_ENABLED = false` 把 QoS 闭环整体短路，因此本用例
/// **不断言**降档（闭环启用后可直接加回 `min_kbps < 1600` 的断言）。
#[tokio::test]
async fn bandwidth_limit_keeps_frames_flowing_with_bounded_e2e() {
    let cfg = RunConfig {
        name: "bandwidth_800kbps_noise",
        forward: LinkProfile::new(Duration::from_millis(1)),
        reverse: LinkProfile::new(Duration::from_millis(1)).with_bandwidth(800_000),
        width: 320,
        height: 240,
        encode: encode_30fps(),
        motion: MotionMode::Noise,
        duration: Duration::from_millis(3800),
        script: Vec::new(),
    };
    let result = run_session(&cfg).await;
    let summary = summarize(
        &result.records,
        (result.t0_us, result.t1_us),
        1_000_000,
        (cfg.width, cfg.height),
    );
    let (min_kbps, last_kbps) = kbps_range(&result.encode_trace);
    let kbps_series: Vec<String> = result
        .encode_trace
        .iter()
        .filter_map(|sample| sample.kbps)
        .map(|kbps| kbps.to_string())
        .collect();
    let dims_last = result.encode_trace.last().and_then(|sample| sample.dims);
    let fps_last = result.encode_trace.last().and_then(|sample| sample.fps);
    print_summary(
        &summary,
        cfg.name,
        &format!(
            "encode_kbps_min={min_kbps:?} last={last_kbps:?} fps_last={fps_last:?} \
             dims_last={dims_last:?} trace=[{}] closed={:?}",
            kbps_series.join(","),
            result.closed
        ),
    );

    assert!(
        result.closed.is_none(),
        "会话不应被关闭：{:?}",
        result.closed
    );
    assert_eq!(summary.bad_frames, 0, "所有解码帧都应尺寸/载荷自洽");
    assert_eq!(summary.missing_ts, 0, "所有帧都应带 capture_ts_us");
    assert!(
        summary.frames >= 20,
        "带宽受限下画面仍应持续出新帧，实得 {}",
        summary.frames
    );
    assert!(
        summary.max_gap_us < 1_000_000,
        "带宽受限下不应冻结 >1000 ms，实得最长帧间隔 {} ms",
        ms_text(summary.max_gap_us)
    );
    assert_eq!(summary.long_gaps, 0, "带宽受限场景不应有 >1000 ms 的帧间隔");
    // 画面持续更新、逐帧可解、E2E 有界。注意：当前被控端 `NETWORK_LIMITS_ENABLED = false`
    // 把 QoS 闭环（AIMD 降码率/帧率/分辨率）整体短路，生效码率恒为档位上限，因此这里**不断言**
    // 「出现降档」（观测值照常打印在汇总行里）；闭环重新启用后可直接把 `min_kbps < 1600`
    // 的降档断言加回来。
    assert!(
        summary.e2e_p95_us < 2_000_000,
        "带宽受限下 E2E p95 应有界（< 2 s），实得 {} ms",
        ms_text(summary.e2e_p95_us)
    );
    assert!(
        summary.e2e_max_us < 2_500_000,
        "带宽受限下 E2E max 应有界（< 2.5 s），实得 {} ms",
        ms_text(summary.e2e_max_us)
    );
}

// ───────────────────────── 高 RTT / 带宽阶跃 / 中断恢复 ─────────────────────────

/// 场景 5：高 RTT（双向单向 200 ms，RTT ≈ 400 ms）——帧持续到达、E2E p95 有界、
/// 无 >2.5 s 冻结、逐帧可解、会话正常关闭（测量结束时仍连接）。
#[tokio::test]
async fn high_rtt_200ms_one_way_keeps_frames_flowing_with_bounded_e2e() {
    let cfg = RunConfig {
        name: "high_rtt_200ms_one_way",
        forward: LinkProfile::new(Duration::from_millis(200)),
        reverse: LinkProfile::new(Duration::from_millis(200)),
        width: 320,
        height: 240,
        encode: encode_30fps(),
        motion: MotionMode::Block,
        duration: Duration::from_millis(3000),
        script: Vec::new(),
    };
    let result = run_session(&cfg).await;
    let summary = summarize_result(&result, 1_000_000, (cfg.width, cfg.height));
    print_summary(
        &summary,
        cfg.name,
        &format!(
            "rtt_ms=400 active={} closed={:?}",
            result.active_at_end, result.closed
        ),
    );

    assert!(
        result.closed.is_none(),
        "会话不应被关闭：{:?}",
        result.closed
    );
    assert!(result.active_at_end, "测量结束时会话应仍处于连接状态");
    assert_eq!(result.displays, 1, "应收到显示器列表");
    assert_eq!(summary.bad_frames, 0, "所有解码帧都应尺寸/载荷自洽");
    assert_eq!(summary.missing_ts, 0, "所有帧都应带 capture_ts_us");
    assert!(
        summary.frames >= 45,
        "3 s @30 fps 在 400 ms RTT 下仍应持续出帧（≥45），实得 {}",
        summary.frames
    );
    assert!(
        summary.e2e_p95_us < 1_500_000,
        "单向 200 ms 延迟下 E2E p95 应 < 1.5 s，实得 {} ms",
        ms_text(summary.e2e_p95_us)
    );
    assert!(
        summary.e2e_max_us < 2_500_000,
        "单向 200 ms 延迟下 E2E max 应 < 2.5 s，实得 {} ms",
        ms_text(summary.e2e_max_us)
    );
    assert!(
        summary.max_gap_us < 1_000_000,
        "高 RTT 不应出现 >1 s 的冻结（要求 <2.5 s），实得最长帧间隔 {} ms",
        ms_text(summary.max_gap_us)
    );
    assert_eq!(summary.long_gaps, 0, "高 RTT 场景不应有 >1 s 的帧间隔");
}

/// 场景 5b（可选）：极端高 RTT（双向单向 400 ms，RTT ≈ 800 ms < 1 s 心跳节拍）——
/// 较小帧（160×120）下仍持续出帧、E2E 有界、不会因存活检测误判掉线。
#[tokio::test]
async fn high_rtt_400ms_one_way_still_streams_without_false_disconnect() {
    let cfg = RunConfig {
        name: "high_rtt_400ms_one_way",
        forward: LinkProfile::new(Duration::from_millis(400)),
        reverse: LinkProfile::new(Duration::from_millis(400)),
        width: 160,
        height: 120,
        encode: encode_30fps(),
        motion: MotionMode::Block,
        duration: Duration::from_millis(2400),
        script: Vec::new(),
    };
    let result = run_session(&cfg).await;
    let summary = summarize_result(&result, 1_500_000, (cfg.width, cfg.height));
    print_summary(
        &summary,
        cfg.name,
        &format!(
            "rtt_ms=800 active={} closed={:?}",
            result.active_at_end, result.closed
        ),
    );

    assert!(
        result.closed.is_none(),
        "会话不应被关闭：{:?}",
        result.closed
    );
    assert!(result.active_at_end, "测量结束时会话应仍处于连接状态");
    assert_eq!(summary.bad_frames, 0, "所有解码帧都应尺寸/载荷自洽");
    assert_eq!(summary.missing_ts, 0, "所有帧都应带 capture_ts_us");
    assert!(
        summary.frames >= 30,
        "2.4 s @30 fps 在 800 ms RTT 下仍应持续出帧（≥30），实得 {}",
        summary.frames
    );
    assert!(
        summary.e2e_p95_us < 2_000_000,
        "单向 400 ms 延迟下 E2E p95 应 < 2 s，实得 {} ms",
        ms_text(summary.e2e_p95_us)
    );
    assert!(
        summary.e2e_max_us < 3_000_000,
        "单向 400 ms 延迟下 E2E max 应 < 3 s，实得 {} ms",
        ms_text(summary.e2e_max_us)
    );
    assert!(
        summary.max_gap_us < 1_500_000,
        "高 RTT 下不应出现 >1.5 s 冻结，实得最长帧间隔 {} ms",
        ms_text(summary.max_gap_us)
    );
    assert_eq!(summary.long_gaps, 0, "高 RTT 场景不应有 >1.5 s 的帧间隔");
}

/// 场景 6：带宽阶跃（反向链路 4 Mbps → 300 kbps → 4 Mbps）。编码档位是 2 Mbps（画面整帧
/// 噪声把码率需求顶到档位上限），快段留 2 Mbps 余量：一是排除编码器自身把 2 Mbps 链路吃满
/// （否则首段 E2E 就被编码器排队垫高到数百毫秒，看不出「恢复」），二是给阶跃回升后的积压
/// 排空留出净速率。断言三阶段都持续出帧、每次阶跃后 ≤2 s 恢复、末段 E2E p95 与首段
/// 同量级（防缓冲泄漏 / 延迟随时间累积）。
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "阶跃场景要分段统计首段/低速段/末段并逐项断言，线性流程最直观"
)]
async fn bandwidth_step_down_and_up_recovers_without_latency_drift() {
    let fast_bps = 4_000_000_u64;
    let slow_bps = 300_000_u64;
    let step_down = Duration::from_millis(1200);
    let step_up = Duration::from_millis(3000);
    let cfg = RunConfig {
        name: "bandwidth_step_4m_300k_4m",
        forward: LinkProfile::new(Duration::from_millis(1)),
        reverse: LinkProfile::new(Duration::from_millis(1)).with_bandwidth(fast_bps),
        width: 320,
        height: 240,
        encode: encode_30fps(),
        motion: MotionMode::Noise,
        duration: Duration::from_millis(5000),
        script: vec![
            LinkEvent {
                at: step_down,
                action: LinkAction::SetBandwidth {
                    dir: LinkDir::Reverse,
                    bps: Some(slow_bps),
                },
            },
            LinkEvent {
                at: step_up,
                action: LinkAction::SetBandwidth {
                    dir: LinkDir::Reverse,
                    bps: Some(fast_bps),
                },
            },
        ],
    };
    let result = run_session(&cfg).await;
    let summary = summarize_result(&result, 2_000_000, (cfg.width, cfg.height));
    let step_down_us = result.t0_us + u64::try_from(step_down.as_micros()).unwrap_or(u64::MAX);
    let step_up_us = result.t0_us + u64::try_from(step_up.as_micros()).unwrap_or(u64::MAX);

    // 首段稳态（跳过起步 300 ms 的编码器/管道建立）、低速段全程、末段最后 800 ms。
    let head_e2e = e2e_in_window(&result.records, result.t0_us + 300_000, step_down_us);
    let slow_e2e = e2e_in_window(&result.records, step_down_us, step_up_us);
    let tail_start_us = result.t1_us.saturating_sub(800_000).max(step_up_us);
    let tail_e2e = e2e_in_window(&result.records, tail_start_us, result.t1_us);
    let head_p95_us = percentile_us(&head_e2e, 95);
    let slow_phase_p95_us = percentile_us(&slow_e2e, 95);
    let tail_p95_us = percentile_us(&tail_e2e, 95);

    let down_recovery_ms = first_frame_at_or_after(&result.records, step_down_us)
        .map_or(u64::MAX, |at| at.saturating_sub(step_down_us) / 1000);
    let up_recovery_ms = first_frame_at_or_after(&result.records, step_up_us)
        .map_or(u64::MAX, |at| at.saturating_sub(step_up_us) / 1000);
    // 升回快链路后第一帧 E2E 回到快链路量级（<500 ms）的耗时：积压应在 ~2 s 内排空。
    let up_low_latency_ms = result
        .records
        .iter()
        .find(|record| record.at_us >= step_up_us && record.e2e_us.is_some_and(|e2e| e2e < 500_000))
        .map_or(u64::MAX, |record| {
            record.at_us.saturating_sub(step_up_us) / 1000
        });

    print_summary(
        &summary,
        cfg.name,
        &format!(
            "head_p95={}ms slow_p95={}ms tail_p95={}ms head_n={} slow_n={} tail_n={} \
             down_recovery={down_recovery_ms}ms up_recovery={up_recovery_ms}ms \
             up_low_latency={up_low_latency_ms}ms active={} closed={:?}",
            ms_text(head_p95_us),
            ms_text(slow_phase_p95_us),
            ms_text(tail_p95_us),
            head_e2e.len(),
            slow_e2e.len(),
            tail_e2e.len(),
            result.active_at_end,
            result.closed
        ),
    );

    assert!(
        result.closed.is_none(),
        "会话不应被关闭：{:?}",
        result.closed
    );
    assert!(result.active_at_end, "测量结束时会话应仍处于连接状态");
    assert_eq!(summary.bad_frames, 0, "所有解码帧都应尺寸/载荷自洽");
    assert_eq!(summary.missing_ts, 0, "所有帧都应带 capture_ts_us");
    assert!(
        head_e2e.len() >= 15,
        "首段 0.9 s @4 Mbps 应持续出帧（≥15），实得 {}",
        head_e2e.len()
    );
    assert!(
        slow_e2e.len() >= 3,
        "降速 1.8 s 期间应仍有帧到达（≥3），实得 {}",
        slow_e2e.len()
    );
    assert!(
        tail_e2e.len() >= 10,
        "末段 0.8 s 应恢复持续出帧（≥10），实得 {}",
        tail_e2e.len()
    );
    assert!(
        down_recovery_ms <= 2_000,
        "降速阶跃后应 ≤2 s 内继续出帧，实际 {down_recovery_ms} ms"
    );
    assert!(
        up_recovery_ms <= 2_000,
        "升速阶跃后应 ≤2 s 内继续出帧，实际 {up_recovery_ms} ms"
    );
    assert!(
        up_low_latency_ms <= 2_000,
        "升回 4 Mbps 后应 ≤2 s 内回到低延迟（E2E<500 ms），实际 {up_low_latency_ms} ms"
    );
    assert!(
        summary.max_gap_us < 2_000_000,
        "阶跃场景不应出现 >2 s 帧间隔，实得 {} ms",
        ms_text(summary.max_gap_us)
    );
    assert_eq!(summary.long_gaps, 0, "不应有 >2 s 的帧间隔");
    // 末段 E2E p95 与首段同量级：允许 2× + 200 ms 的调度余量；若缓冲泄漏 / 延迟随阶跃累积，
    // 尾段会显著高于首段。
    assert!(
        tail_p95_us <= head_p95_us.saturating_mul(2).saturating_add(200_000),
        "末段 E2E p95 应与首段同量级（首段 {} ms，末段 {} ms）",
        ms_text(head_p95_us),
        ms_text(tail_p95_us)
    );
    assert!(
        tail_p95_us < 500_000,
        "末段 E2E p95 应回到快链路量级（<500 ms），实得 {} ms",
        ms_text(tail_p95_us)
    );
}

/// 场景 7：链路中断 → 恢复（双向 1.5 s 黑洞）。低于 4 s 存活超时，会话应自行存活并恢复，
/// 无需人工操作；排空积压后 E2E 回到基线量级。若引擎把 1.5 s 判定为掉线，本用例会失败并
/// 暴露存活超时回归（断线重连路径见 `reconnect_on_same_managers_restores_frames_within_two_seconds`）。
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "中断场景含暂停/恢复两段窗口与恢复耗时断言，线性流程更易读"
)]
async fn link_blackout_1500ms_resumes_without_manual_action() {
    let pause_at = Duration::from_millis(800);
    let resume_at = Duration::from_millis(2300);
    let cfg = RunConfig {
        name: "blackout_1500ms_then_resume",
        forward: LinkProfile::new(Duration::from_millis(1)),
        reverse: LinkProfile::new(Duration::from_millis(1)),
        width: 320,
        height: 240,
        encode: encode_30fps(),
        motion: MotionMode::Block,
        duration: Duration::from_millis(3800),
        script: vec![
            LinkEvent {
                at: pause_at,
                action: LinkAction::SetPaused {
                    dir: LinkDir::Forward,
                    paused: true,
                },
            },
            LinkEvent {
                at: pause_at,
                action: LinkAction::SetPaused {
                    dir: LinkDir::Reverse,
                    paused: true,
                },
            },
            LinkEvent {
                at: resume_at,
                action: LinkAction::SetPaused {
                    dir: LinkDir::Forward,
                    paused: false,
                },
            },
            LinkEvent {
                at: resume_at,
                action: LinkAction::SetPaused {
                    dir: LinkDir::Reverse,
                    paused: false,
                },
            },
        ],
    };
    let result = run_session(&cfg).await;
    let summary = summarize_result(&result, 2_500_000, (cfg.width, cfg.height));
    let pause_us = result.t0_us + u64::try_from(pause_at.as_micros()).unwrap_or(u64::MAX);
    let resume_us = result.t0_us + u64::try_from(resume_at.as_micros()).unwrap_or(u64::MAX);
    let before_pause_frames = result
        .records
        .iter()
        .filter(|record| record.at_us < pause_us)
        .count();
    let after_resume_frames = result
        .records
        .iter()
        .filter(|record| record.at_us > resume_us)
        .count();
    let recovery_ms = first_frame_at_or_after(&result.records, resume_us)
        .map_or(u64::MAX, |at| at.saturating_sub(resume_us) / 1000);
    let settled = e2e_in_window(&result.records, resume_us + 800_000, result.t1_us);
    let settled_p95_us = percentile_us(&settled, 95);

    print_summary(
        &summary,
        cfg.name,
        &format!(
            "before_pause_frames={before_pause_frames} after_resume_frames={after_resume_frames} recovery={recovery_ms}ms \
             settled_n={} settled_p95={}ms active={} closed={:?}",
            settled.len(),
            ms_text(settled_p95_us),
            result.active_at_end,
            result.closed
        ),
    );

    assert!(
        result.closed.is_none(),
        "1.5 s 黑洞低于 4 s 存活超时，会话不应被关闭：{:?}",
        result.closed
    );
    assert!(result.active_at_end, "恢复后会话应仍处于连接状态");
    assert_eq!(summary.bad_frames, 0, "所有解码帧都应尺寸/载荷自洽");
    assert_eq!(summary.missing_ts, 0, "所有帧都应带 capture_ts_us");
    assert!(
        before_pause_frames >= 10,
        "中断前 0.8 s 应持续出帧（≥10），实得 {before_pause_frames}"
    );
    assert!(
        after_resume_frames >= 20,
        "恢复后 1.5 s 应继续出帧（≥20），实得 {after_resume_frames}"
    );
    assert!(
        summary.max_gap_us >= 1_300_000,
        "1.5 s 黑洞应真的堵住画面（最长帧间隔 ≥1.3 s），实得 {} ms（暂停未生效？）",
        ms_text(summary.max_gap_us)
    );
    assert!(
        summary.max_gap_us < 2_500_000,
        "恢复后不应继续冻结（最长帧间隔 <2.5 s），实得 {} ms",
        ms_text(summary.max_gap_us)
    );
    assert!(
        recovery_ms <= 2_000,
        "恢复后应在 2 s 内重新出帧，实际 {recovery_ms} ms"
    );
    assert!(
        settled.len() >= 8,
        "恢复排空后到测量结束应有足够帧（≥8），实得 {}",
        settled.len()
    );
    assert!(
        settled_p95_us < 250_000,
        "恢复排空后 E2E p95 应回到基线量级（<250 ms），实得 {} ms",
        ms_text(settled_p95_us)
    );
}

// ───────────────────────── 断线重连（同一 manager 再次建链） ─────────────────────────

/// 可多次供流的建立器：每次 `establish` 弹出队首的预置流（与 `OneShotEstablisher` 的差别
/// 只在于可以连续给多条会话供流）。`write_early` 与 `OneShotEstablisher` 同义。
struct QueueEstablisher {
    streams: Mutex<VecDeque<BoxDuplex>>,
    write_early: bool,
}

impl QueueEstablisher {
    fn new(write_early: bool) -> Self {
        Self {
            streams: Mutex::new(VecDeque::new()),
            write_early,
        }
    }

    fn push(&self, stream: BoxDuplex) {
        self.streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(stream);
    }
}

#[async_trait]
impl TransportEstablisher for QueueEstablisher {
    async fn establish(
        &self,
        request: EstablishRequest,
        _role: Role,
    ) -> RemoteResult<EstablishedStream> {
        let mut stream = self
            .streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .ok_or_else(|| RemoteError::Signaling("重连测试没有预置可用的流".to_owned()))?;
        if self.write_early && !request.early.is_empty() {
            stream.write_all(&request.early).await?;
            stream.flush().await?;
        }
        Ok(EstablishedStream {
            stream,
            path: TransportPath::Relay,
            reliable: None,
        })
    }
}

/// 与 `integration_tests::params` 相同的最小参数集。
fn matrix_params() -> RemoteParams {
    RemoteParams {
        rendezvous_host: String::new(),
        rendezvous_port: 21116,
        relay_port: 21117,
        relay_server: String::new(),
        always_use_relay: false,
    }
}

/// 与 `integration_tests::establish_session` 同序，但可指定 session_id / token（重连场景用新会话 id）。
async fn establish_session_with_ids(
    ctrl: &Arc<RemoteManager>,
    ctld: &Arc<RemoteManager>,
    session_id: &str,
    token: &str,
) {
    // 双方先拿到能力通告（设置 params）。
    ctrl.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(matrix_params()),
    });
    ctld.handle_control_message(ControlMessage::RemoteCapability {
        params: Some(matrix_params()),
    });
    ctrl.request_connect("office-pc", RemoteMode::Control);

    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(64);
    let (ctld_tx, mut ctld_rx) = mpsc::channel(64);
    ctrl.attach(ctrl_tx);
    ctld.attach(ctld_tx);
    // `attach` 会补上报一次 `RemoteAnnounce`；先排空这类旁路消息。
    let _ = ctrl_rx.try_recv();
    let _ = ctld_rx.try_recv();

    // 服务端：给控制器授权 + 给被控端转达请求（同一 session_id 与 token）。
    ctrl.handle_control_message(ControlMessage::RemoteConnectGrant {
        session_id: session_id.to_owned(),
        token: token.to_owned(),
        target_client: "222222222".to_owned(),
        target_platform: "linux".to_owned(),
        params: matrix_params(),
    });
    ctld.handle_control_message(ControlMessage::RemoteSessionIncoming {
        session_id: session_id.to_owned(),
        token: token.to_owned(),
        from_name: "home-nas".to_owned(),
        mode: RemoteMode::Control,
    });

    // 被控端应回 accepted:true；跳过旁路消息只取真正的应答。
    let response = loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ctld_rx.recv())
            .await
            .expect("等被控端应答超时")
            .expect("应答通道关闭");
        if matches!(msg, ControlMessage::RemoteSessionResponse { .. }) {
            break msg;
        }
    };
    match &response {
        ControlMessage::RemoteSessionResponse { accepted, .. } => assert!(accepted, "应接受会话"),
        other => panic!("应为 RemoteSessionResponse，实得 {other:?}"),
    }
    // 服务端会把该响应无条件转达给控制器（控制器要等它才建立数据面）。
    ctrl.handle_control_message(response);
}

/// 场景 8：断线重连——第一条会话建立并出帧后中断（`abort_active` + 丢弃链路），在**同一对
/// manager** 上再次建立一条新会话（新 session_id / token），断言 ≤2 s 内恢复出帧且画面持续。
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "重连场景分两段会话（断开清理 → 重新建链 → 第二段观测），线性叙述最直观"
)]
async fn reconnect_on_same_managers_restores_frames_within_two_seconds() {
    let ctrl_est = Arc::new(QueueEstablisher::new(true));
    let ctld_est = Arc::new(QueueEstablisher::new(false));
    let ctrl = matrix_manager(
        Arc::clone(&ctrl_est) as Arc<dyn TransportEstablisher>,
        false,
        "home-nas",
        encode_30fps(),
    );
    let ctld = matrix_manager(
        Arc::clone(&ctld_est) as Arc<dyn TransportEstablisher>,
        true,
        "office-pc",
        encode_30fps(),
    );
    let first_sink = Arc::new(TimingSink::default());
    ctrl.install_frame_sink(Arc::clone(&first_sink) as Arc<dyn FrameSink>);
    let screen = Arc::new(MatrixScreen::new(320, 240));
    ctld.install_platform(
        Arc::clone(&screen) as Arc<dyn ScreenSource>,
        Arc::new(RecordingInput::default()),
    );
    let (stop, motion) = spawn_motion(Arc::clone(&screen), MotionMode::Block);

    // 第一段会话：建立 → 出帧 → 稳定运行 0.6 s。
    let LinkHandle {
        ctrl: first_ctrl,
        ctld: first_ctld,
        control: _,
        guard: first_guard,
    } = LinkHandle::new(
        LinkProfile::new(Duration::from_millis(1)),
        LinkProfile::new(Duration::from_millis(1)),
    );
    ctrl_est.push(first_ctrl);
    ctld_est.push(first_ctld);
    establish_session_with_ids(&ctrl, &ctld, "sess-1", "tok-1").await;
    let first_wait = Instant::now();
    while first_sink.count() == 0 && first_wait.elapsed() < FIRST_FRAME_TIMEOUT {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        first_sink.count() >= 1,
        "第一条会话未在 {} s 内出帧",
        FIRST_FRAME_TIMEOUT.as_secs()
    );
    tokio::time::sleep(Duration::from_millis(600)).await;
    let first_frames = first_sink.count();
    assert!(
        first_frames >= 10,
        "第一条会话 0.6 s 应收到足够帧（≥10），实得 {first_frames}"
    );

    // 断线：中断会话并丢弃链路（泵 abort → 两端流 EOF，模拟连接被拔掉）。
    let disconnect_at = Instant::now();
    ctrl.abort_active();
    drop(first_guard);
    while disconnect_at.elapsed() < Duration::from_secs(3)
        && (ctrl.snapshot().active.is_some() || ctld.snapshot().active.is_some())
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    if ctld.snapshot().active.is_some() {
        // 兜底：链路已丢弃，被控端若还没自行清掉 active（读 EOF 的收尾路径有延迟），
        // 再显式中断一次，确保第二条会话是在干净状态上建立。
        ctld.abort_active();
    }
    let cleanup_ms = u64::try_from(disconnect_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    assert!(ctrl.snapshot().active.is_none(), "控制器旧会话应已清理");
    assert!(ctld.snapshot().active.is_none(), "被控端旧会话应已清理");

    // 第二段会话：同一对 manager，新链路 + 新 session_id / token。
    let LinkHandle {
        ctrl: second_ctrl,
        ctld: second_ctld,
        control: _,
        guard: second_guard,
    } = LinkHandle::new(
        LinkProfile::new(Duration::from_millis(1)),
        LinkProfile::new(Duration::from_millis(1)),
    );
    ctrl_est.push(second_ctrl);
    ctld_est.push(second_ctld);
    let second_sink = Arc::new(TimingSink::default());
    ctrl.install_frame_sink(Arc::clone(&second_sink) as Arc<dyn FrameSink>);

    let reconnect_started = Instant::now();
    establish_session_with_ids(&ctrl, &ctld, "sess-2", "tok-2").await;
    while second_sink.count() == 0 && reconnect_started.elapsed() < Duration::from_secs(3) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let reconnect_ms = u64::try_from(reconnect_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let total_recovery_ms = u64::try_from(disconnect_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    assert!(
        second_sink.count() >= 1,
        "重新 establish 后应在 ≤2 s 内恢复出帧，实际 {reconnect_ms} ms"
    );

    let window_start_us = now_us();
    tokio::time::sleep(Duration::from_millis(1600)).await;
    let window_end_us = now_us();
    stop.store(true, Ordering::Relaxed);
    let _ = motion.await;

    let records: Vec<FrameRecord> = second_sink
        .snapshot()
        .into_iter()
        .filter(|record| record.at_us >= window_start_us && record.at_us <= window_end_us)
        .collect();
    let summary = summarize(
        &records,
        (window_start_us, window_end_us),
        500_000,
        (320, 240),
    );
    let second_closed = second_sink.closed_reason();
    print_summary(
        &summary,
        "reconnect_same_managers",
        &format!(
            "first_frames={first_frames} cleanup_ms={cleanup_ms} reconnect_ms={reconnect_ms} \
             total_recovery_ms={total_recovery_ms} active={} closed={second_closed:?}",
            ctrl.snapshot().active.is_some()
        ),
    );

    assert!(
        reconnect_ms <= 2_000,
        "重新 establish 后应在 ≤2 s 内恢复出帧，实际 {reconnect_ms} ms"
    );
    assert!(
        second_closed.is_none(),
        "第二条会话不应被关闭：{second_closed:?}"
    );
    assert!(ctrl.snapshot().active.is_some(), "第二条会话应处于连接状态");
    assert_eq!(summary.bad_frames, 0, "所有解码帧都应尺寸/载荷自洽");
    assert_eq!(summary.missing_ts, 0, "所有帧都应带 capture_ts_us");
    assert!(
        summary.frames >= 25,
        "第二条会话 1.6 s 应持续出帧（≥25），实得 {}",
        summary.frames
    );
    assert!(
        summary.e2e_p95_us < 200_000,
        "第二条会话 E2E p95 应回到 LAN 基线量级（<200 ms），实得 {} ms",
        ms_text(summary.e2e_p95_us)
    );
    assert!(
        summary.max_gap_us < 500_000,
        "第二条会话不应有 >500 ms 冻结，实得 {} ms",
        ms_text(summary.max_gap_us)
    );

    ctrl.abort_active();
    drop(second_guard);
}

// ───────────────────────── 短长稳 soak ─────────────────────────

/// 短 soak 单轮时长（8 s，落在 8–10 s 要求内）；长稳入口逐轮复用同一场景。
const SOAK_ROUND_DURATION: Duration = Duration::from_millis(8000);

/// 一轮 soak 的实测摘要（短 soak 直接断言；长稳入口按轮累计并打印）。
struct SoakReport {
    frames: usize,
    e2e_p95_us: u64,
    head_p95_us: u64,
    tail_p95_us: u64,
    max_gap_us: u64,
}

/// soak 场景配置：抖动 + 周期停顿 + 带宽阶跃 + 小块变化 / 整帧重绘交替。
/// `clock` 由调用方传入（每轮新建，保证停顿相位锚定在本轮测量起点）。
fn soak_config(clock: StallClock, duration: Duration) -> RunConfig {
    let stall = StallProfile {
        clock,
        initial_delay: Duration::from_millis(1500),
        period: Duration::from_millis(2800),
        duration: Duration::from_millis(200),
    };
    RunConfig {
        name: "soak_mixed_impaired",
        forward: LinkProfile::new(Duration::from_millis(2))
            .with_jitter(Duration::from_millis(6), 0x51A7_0001)
            .with_stall(stall.clone()),
        reverse: LinkProfile::new(Duration::from_millis(2))
            .with_jitter(Duration::from_millis(6), 0x51A7_0002)
            .with_bandwidth(3_000_000)
            .with_stall(stall),
        width: 320,
        height: 240,
        encode: encode_30fps(),
        motion: MotionMode::Mixed,
        duration,
        script: vec![
            // 3 Mbps 稳态（编码档位 2 Mbps，留余量）→ 400 kbps 慢链路 → 1.5 Mbps → 500 kbps
            // → 不限速收尾（排空积压，便于比较尾段与首段的 E2E 是否漂移）。
            LinkEvent {
                at: Duration::from_millis(1200),
                action: LinkAction::SetBandwidth {
                    dir: LinkDir::Reverse,
                    bps: Some(400_000),
                },
            },
            LinkEvent {
                at: Duration::from_millis(2800),
                action: LinkAction::SetBandwidth {
                    dir: LinkDir::Reverse,
                    bps: Some(1_500_000),
                },
            },
            LinkEvent {
                at: Duration::from_millis(4600),
                action: LinkAction::SetBandwidth {
                    dir: LinkDir::Reverse,
                    bps: Some(500_000),
                },
            },
            LinkEvent {
                at: Duration::from_millis(6000),
                action: LinkAction::SetBandwidth {
                    dir: LinkDir::Reverse,
                    bps: None,
                },
            },
        ],
    }
}

/// 跑一轮 soak 并做全套断言（短 soak 与长稳入口共用）；返回本轮摘要。
#[expect(
    clippy::too_many_lines,
    reason = "一轮 soak 的窗口统计、单调性检查与断言集中在一处，便于对照同一条汇总行"
)]
async fn run_soak_round(label: &str, duration: Duration) -> SoakReport {
    let cfg = soak_config(StallClock::default(), duration);
    let result = run_session(&cfg).await;
    let summary = summarize_result(&result, 3_000_000, (cfg.width, cfg.height));

    // 首段稳态窗口（首次降速 1.2 s 与首个停顿 [1.5 s,1.7 s) 之前）与末段收尾窗口
    // （最后一次停顿在 7.3 s 结束之后）。比较两段 p95 判断延迟是否随会话变长而漂移。
    let head_e2e = e2e_in_window(
        &result.records,
        result.t0_us + 200_000,
        result.t0_us + 1_100_000,
    );
    let tail_start_us = result.t1_us.saturating_sub(600_000);
    let tail_e2e = e2e_in_window(&result.records, tail_start_us, result.t1_us);
    let head_p95_us = percentile_us(&head_e2e, 95);
    let tail_p95_us = percentile_us(&tail_e2e, 95);

    // capture_ts_us 严格递增 = 帧没有重复投递 / 乱序；seq 严格递增 = 没有回放旧帧。
    let mut ts_dup = 0_usize;
    let mut ts_back = 0_usize;
    let mut seq_non_increasing = 0_usize;
    for pair in result.records.windows(2) {
        if pair[1].capture_ts_us == pair[0].capture_ts_us {
            ts_dup += 1;
        }
        if pair[1].capture_ts_us < pair[0].capture_ts_us {
            ts_back += 1;
        }
        if pair[1].seq <= pair[0].seq {
            seq_non_increasing += 1;
        }
    }

    print_summary(
        &summary,
        cfg.name,
        &format!(
            "round={label} head_p95={}ms tail_p95={}ms head_n={} tail_n={} ts_dup={ts_dup} \
             ts_back={ts_back} seq_non_inc={seq_non_increasing} active={} closed={:?}",
            ms_text(head_p95_us),
            ms_text(tail_p95_us),
            head_e2e.len(),
            tail_e2e.len(),
            result.active_at_end,
            result.closed
        ),
    );

    assert!(
        result.closed.is_none(),
        "{label}: soak 期间会话不应被关闭：{:?}",
        result.closed
    );
    assert!(
        result.active_at_end,
        "{label}: soak 结束时会话应仍处于连接状态"
    );
    assert_eq!(
        summary.bad_frames, 0,
        "{label}: 所有解码帧都应尺寸/载荷自洽"
    );
    assert_eq!(summary.missing_ts, 0, "{label}: 所有帧都应带 capture_ts_us");
    assert!(
        summary.frames >= 80,
        "{label}: 8 s soak 应持续出帧（≥80），实得 {}",
        summary.frames
    );
    assert!(
        summary.max_gap_us >= 150_000,
        "{label}: 周期停顿应真的堵住画面（最长帧间隔 ≥150 ms），实得 {} ms",
        ms_text(summary.max_gap_us)
    );
    assert!(
        summary.max_gap_us < 3_000_000,
        "{label}: soak 不应出现 >3 s 冻结，实得 {} ms",
        ms_text(summary.max_gap_us)
    );
    assert_eq!(summary.long_gaps, 0, "{label}: 不应有 >3 s 的帧间隔");
    assert!(
        head_e2e.len() >= 15,
        "{label}: 首段稳态应收到足够帧（≥15），实得 {}",
        head_e2e.len()
    );
    assert!(
        tail_e2e.len() >= 8,
        "{label}: 末段收尾应收到足够帧（≥8），实得 {}",
        tail_e2e.len()
    );
    assert_eq!(ts_back, 0, "{label}: capture_ts_us 不应倒退");
    assert_eq!(ts_dup, 0, "{label}: capture_ts_us 不应重复");
    assert_eq!(
        seq_non_increasing, 0,
        "{label}: 帧序号应严格递增（无重复 / 回放）"
    );
    assert!(
        tail_p95_us < 500_000,
        "{label}: 末段 E2E p95 应回到基线量级（<500 ms），实得 {} ms",
        ms_text(tail_p95_us)
    );
    assert!(
        tail_p95_us <= head_p95_us.saturating_mul(3).saturating_add(250_000),
        "{label}: 末段 E2E p95 不应随时间漂移（首段 {} ms，末段 {} ms）",
        ms_text(head_p95_us),
        ms_text(tail_p95_us)
    );

    SoakReport {
        frames: summary.frames,
        e2e_p95_us: summary.e2e_p95_us,
        head_p95_us,
        tail_p95_us,
        max_gap_us: summary.max_gap_us,
    }
}

/// 场景 9：短长稳 soak（8 s）——交替「稳态 / 周期停顿（每 2.8 s 堵 200 ms）/ 抖动（2±6 ms）/
/// 带宽变化（3 Mbps → 400 kbps → 1.5 Mbps → 500 kbps → 不限速）」+ 小块变化与整帧重绘交替。
/// 断言全程会话不断、帧持续到达、前后两段 E2E p95 同量级（无延迟漂移）、
/// capture_ts_us / seq 单调无重复。更长时长的轮转入口见 `soak_long_runtime_keeps_passing_rounds`。
#[tokio::test]
async fn soak_mixed_impairments_keeps_session_healthy_without_drift() {
    let report = run_soak_round("short", SOAK_ROUND_DURATION).await;
    assert!(
        report.frames >= 80,
        "短 soak 应持续出帧（≥80），实得 {}",
        report.frames
    );
}

/// 长稳时长（秒）：`SOAK_SECONDS` 可覆盖，缺省 86400（24 h）；非法值回退缺省。
fn soak_seconds_from_env() -> u64 {
    std::env::var("SOAK_SECONDS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(86_400)
}

/// 长稳入口（默认 `#[ignore]`，不拖慢常规 CI）：循环执行与短 soak 相同的 8 s 受损场景，直到
/// 累计时长达到 `SOAK_SECONDS` 环境变量指定的秒数（缺省 86400 = 24 h）。每轮都是全新的
/// 一对 manager 与一条会话，并逐轮做短 soak 的全套断言（会话不关、帧持续、延迟不漂移、
/// 时间戳 / 序号单调），打印累计帧数与漂移指标；内存只保留当前一轮的记录，不随轮数累积。
///
/// 手动运行示例：
/// `SOAK_SECONDS=600 cargo test -p rust-tunnel-remote --lib --target x86_64-pc-windows-gnu soak_long_runtime -- --ignored --nocapture`
#[tokio::test]
#[ignore = "长稳用例：缺省 24 h（SOAK_SECONDS 环境变量可缩短），按需 --ignored 手动运行"]
async fn soak_long_runtime_keeps_passing_rounds() {
    let seconds = soak_seconds_from_env();
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut round = 0_u32;
    let mut total_frames = 0_usize;
    let mut worst_tail_p95_us = 0_u64;
    loop {
        round = round.saturating_add(1);
        let label = format!("long-{round}");
        let report = run_soak_round(&label, SOAK_ROUND_DURATION).await;
        total_frames = total_frames.saturating_add(report.frames);
        worst_tail_p95_us = worst_tail_p95_us.max(report.tail_p95_us);
        println!(
            "[matrix] soak_long: round={round} target_s={seconds} total_frames={total_frames} \
             round_frames={} e2e_p95={}ms head_p95={}ms tail_p95={}ms max_gap={}ms \
             worst_tail_p95={}ms",
            report.frames,
            ms_text(report.e2e_p95_us),
            ms_text(report.head_p95_us),
            ms_text(report.tail_p95_us),
            ms_text(report.max_gap_us),
            ms_text(worst_tail_p95_us),
        );
        if Instant::now() >= deadline {
            break;
        }
    }
    assert!(
        total_frames >= 100,
        "长稳至少跑完一轮且应有 ≥100 帧，实得 {total_frames}"
    );
}

// ───────────────────────── 整形器确定性单测（无真实等待） ─────────────────────────

/// 不依赖 tokio 定时器的整形纯函数：带宽串行化时长、停顿窗口推进。
#[test]
fn shaper_math_matches_link_model() {
    // 800 kbps 下 4 KiB 块的串行化时长 = 4096 × 8 / 800000 s = 40.96 ms。
    let serial = serialization_time(CHUNK_BYTES, 800_000);
    assert_eq!(serial.as_micros(), 40_960);
    // 不限速 / 极小包都不会除零或 overflow。
    assert!(
        serialization_time(1, u64::MAX).is_zero()
            || serialization_time(1, u64::MAX).as_nanos() < 1000
    );

    // 停顿：[+1.2 s, +1.5 s)，每 2 s 重复。
    let stall = StallProfile {
        clock: StallClock::default(),
        initial_delay: Duration::from_millis(1200),
        period: Duration::from_millis(2000),
        duration: Duration::from_millis(300),
    };
    let origin = Instant::now();
    let before = origin + Duration::from_millis(1100);
    assert_eq!(stall.delay_past_stall(origin, before), before);
    let inside = origin + Duration::from_millis(1350);
    assert_eq!(
        stall.delay_past_stall(origin, inside),
        origin + Duration::from_millis(1500)
    );
    let after = origin + Duration::from_millis(1600);
    assert_eq!(stall.delay_past_stall(origin, after), after);
    let second_inside = origin + Duration::from_millis(3250);
    assert_eq!(
        stall.delay_past_stall(origin, second_inside),
        origin + Duration::from_millis(3500)
    );
    // 未 arm 的停顿时钟不生效（整形器构造阶段不误伤握手）。
    assert!(stall.clock.armed().is_none());
}

/// 热更新控制句柄：带宽（含 `None` = 不限速）与暂停标志按方向独立，clone 共享同一状态。
#[test]
fn shaper_control_hot_updates_bandwidth_and_pause_per_direction() {
    let control = LinkControl::new(Some(2_000_000), None);
    assert_eq!(control.bandwidth(LinkDir::Forward), Some(2_000_000));
    assert_eq!(control.bandwidth(LinkDir::Reverse), None);
    assert!(!control.is_paused(LinkDir::Forward));
    assert!(!control.is_paused(LinkDir::Reverse));

    control.set_bandwidth(LinkDir::Reverse, Some(300_000));
    assert_eq!(control.bandwidth(LinkDir::Reverse), Some(300_000));
    assert_eq!(
        control.bandwidth(LinkDir::Forward),
        Some(2_000_000),
        "改一个方向不应影响另一个方向"
    );
    control.set_bandwidth(LinkDir::Reverse, None);
    assert_eq!(
        control.bandwidth(LinkDir::Reverse),
        None,
        "None 应恢复不限速"
    );

    control.set_paused(LinkDir::Forward, true);
    assert!(control.is_paused(LinkDir::Forward));
    assert!(!control.is_paused(LinkDir::Reverse), "暂停应按方向独立");
    control.set_paused(LinkDir::Forward, false);
    assert!(!control.is_paused(LinkDir::Forward));

    // 脚本任务与泵共享同一份状态：clone 上的写入对原句柄可见。
    let shared = control.clone();
    shared.set_bandwidth(LinkDir::Forward, Some(800_000));
    shared.set_paused(LinkDir::Reverse, true);
    assert_eq!(control.bandwidth(LinkDir::Forward), Some(800_000));
    assert!(control.is_paused(LinkDir::Reverse));
}
