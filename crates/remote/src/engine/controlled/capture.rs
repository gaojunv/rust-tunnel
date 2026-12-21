use super::*;
use crate::screen::InputEvent;

/// 当前模式下的采集节拍。
///
/// 视频路径跟随生效帧率；补丁路径**固定** [`PATCH_MAX_INTERVAL`]——补丁很小，带宽由
/// `admit_patch_bytes` 兜底，不该被视频侧的内容上限（UI 档 15 fps）拖慢进入/退出判据的检测。
pub(super) fn capture_tick_period(mode: ScreenMode, encode: &EncodeRates) -> Duration {
    match mode {
        ScreenMode::Video => encode.capture_interval(),
        ScreenMode::Patches => PATCH_MAX_INTERVAL,
    }
}

/// 交互期间把下一拍采集**提前**到「上一拍开始后半个周期」（纯函数，便于单测）。
///
/// 采集是周期节拍，而输入事件到达的时刻与节拍相位无关：用户拖动窗口时，一次鼠标移动最
/// 多要等满一个采集周期（默认 30 fps 下 33 ms）才会被采到，而且等待时长逐次随机——这正是
/// 「拖动时延迟忽大忽小」的来源。输入生效后立刻把节拍拉近，采样相位的等待就从
/// `0..period` 降到 `0..period/2`，拖动/打字的第一帧明显更跟手。
///
/// **只提前到半个周期**：上限是「交互期间最多把有效帧率翻倍」，而不是让输入把采集推到
/// 不限速——那会在拖动时把编码器与带宽打满。编码器/出站队列本就有编码前丢帧出口，跟不上
/// 时会自然降速。补丁模式同样适用（打字时游标/输入框反馈更即时）。
pub(super) fn input_capture_target(
    now: Instant,
    last_capture_at: Option<Instant>,
    period: Duration,
) -> Instant {
    let min_interval = period / 2;
    match last_capture_at {
        Some(last) => (last + min_interval).max(now),
        None => now,
    }
}

/// 输入到达时是否把下一拍**提前**：只在 `target` 早于既定计划时才返回它。
///
/// `next_capture_at` 必须是**与 `Sleep` 同步**的最新计划时刻（见 [`schedule_capture`]）。
/// 否则帧率下调后它会停在过去，`target < next_capture_at` 不成立，提前采集会被静默丢弃
/// ——恰好是「空闲后 QoS 降到 15 fps，用户重新开始拖窗」这个最需要它的时刻。
pub(super) fn input_capture_pull(
    now: Instant,
    last_capture_at: Option<Instant>,
    period: Duration,
    next_capture_at: Instant,
) -> Option<Instant> {
    let target = input_capture_target(now, last_capture_at, period);
    (target < next_capture_at).then_some(target)
}

/// 重排采集节拍：**`next_capture_at` 与 `Sleep` 必须同时更新**。
///
/// 固定相位推进（tick 分支）与输入提前采集都读 `next_capture_at`。只 reset `Sleep` 会
/// 让两者不一致——例如 QoS 把帧率降到 15 后 `Sleep` 被推到 66 ms，而 `next_capture_at`
/// 仍停在旧的 16 ms，下一次输入提前采集就会被 `target < next_capture_at` 静默丢弃，
/// 第一帧仍要等满新周期。**所有**重排都必须走这里。
pub(super) fn schedule_capture(capture_tick: &mut CapturePacer, next_capture_at: &mut Instant, at: Instant) {
    *next_capture_at = at;
    capture_tick.set(at);
}

/// 采集节拍唤醒器：独立线程精确等待到点，再经 mpsc 叫醒主循环。
///
/// **为什么不用 `tokio::time::Sleep`**：本机实测 `Sleep` 的唤醒被系统定时器粒度拖后
/// 约 15 ms——结果分支把下一拍排到 15.4 ms 之后，`tick_body` 实际 30 ms 才跑到
/// （`overdue_us≈14500`）。采集快于节拍时（4K60 档：采集 1.8 ms < 16.7 ms 周期）
/// 主循环完全靠它定拍，于是 4K60 被压成 ~31 fps；采集慢于节拍时（4K120 档）反而
/// 走了「到期即派发」的旁路看不出问题。
///
/// **为什么也不用 `Condvar::wait_timeout`**：同样实测被量化到 15.6 ms 网格
/// （`pacer_fire late_us` 在 0–15 ms 之间扫动、平均间隔 15.5 ms），4K60 仍只有 31 fps。
/// 这里改成 `thread::sleep` 分片轮询（本进程内实测 sleep 8000us 实际 8.5 ms 精度）
/// + 最后 200 µs 自旋，节拍迟到稳定在 1 ms 以内。
pub(super) struct CapturePacer {
    pub(super) slot: Arc<Mutex<PacerSlot>>,
}

/// [`CapturePacer`] 的共享槽：最新目标时刻 + 关闭标记。
pub(super) struct PacerSlot {
    pub(super) target: Option<Instant>,
    pub(super) closed: bool,
}

impl CapturePacer {
    /// 起后台节拍线程：每拍 `set` 新目标，到点向 `tx` 投一个唤醒信号。
    pub(super) fn spawn(tx: mpsc::Sender<()>) -> Self {
        let slot: Arc<Mutex<PacerSlot>> = Arc::new(Mutex::new(PacerSlot {
            target: None,
            closed: false,
        }));
        let thread_slot = Arc::clone(&slot);
        // 线程只做短睡眠，不持锁进入睡眠；命名便于抓栈定位。
        let _ = std::thread::Builder::new()
            .name("capture-pacer".into())
            .spawn(move || pacer_loop(&thread_slot, &tx));
        Self { slot }
    }

    /// 排下一拍（与 [`schedule_capture`] 同步调用，替换旧目标）。
    pub(super) fn set(&self, at: Instant) {
        if let Ok(mut g) = self.slot.lock() {
            g.target = Some(at);
        }
    }
}

impl Drop for CapturePacer {
    fn drop(&mut self) {
        if let Ok(mut g) = self.slot.lock() {
            g.closed = true;
        }
    }
}

/// 节拍线程主体：轮询「最新目标时刻」，到点发一次唤醒信号，再等下一个目标。
///
/// 轮询周期上限 1 ms（`thread::sleep` 精度实测 ~0.2 ms），距目标不足 200 µs 时自旋，
/// 保证 8.3/16.7 ms 两档节拍的迟到都远小于 1 ms。
pub(super) fn pacer_loop(lock: &Mutex<PacerSlot>, tx: &mpsc::Sender<()>) {
    const SLICE: Duration = Duration::from_millis(1);
    const SPIN_TAIL: Duration = Duration::from_micros(200);
    let mut pending: Option<Instant> = None;
    loop {
        if let Ok(mut g) = lock.lock() {
            if g.closed {
                return;
            }
            if let Some(t) = g.target.take() {
                pending = Some(t);
            }
        } else {
            return;
        }
        match pending {
            // 没有排程：1 ms 后再看（`set` 最迟 1 ms 内被采纳）。
            None => std::thread::sleep(SLICE),
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    pending = None;
                    // 接收端已关 → 会话结束，线程退出；队列满（已有未消费的唤醒）不算失败。
                    if tx.try_send(()).is_err() && tx.is_closed() {
                        return;
                    }
                } else {
                    let remain = deadline.saturating_duration_since(now);
                    if let Some(slice) = remain.checked_sub(SPIN_TAIL) {
                        // 留出 SPIN_TAIL 余量：分片睡眠到目标前再自旋。
                        std::thread::sleep(slice.min(SLICE));
                    } else {
                        std::hint::spin_loop();
                    }
                }
            }
        }
    }
}

/// 显示列表的**比较签名**：按 `id` 排序后的 `(id, width, height)`。
///
/// 只取这三个字段：`name`/`primary` 变化不影响采集（GUI 列表刷新本身需要整份 `DisplayList`，
/// 但那由调用方在签名变化时另行处理）；`id` 排序让枚举顺序波动不算变化——平台返回顺序
/// 不保证稳定，按原顺序比较会每拍都误判。
#[must_use]
pub(super) fn display_signature(displays: &[DisplayInfo]) -> Vec<(u32, u32, u32)> {
    let mut signature: Vec<(u32, u32, u32)> =
        displays.iter().map(|d| (d.id, d.width, d.height)).collect();
    signature.sort_unstable_by_key(|entry| entry.0);
    signature
}

/// 显示尺寸 → **最终编码尺寸**，与视频路径的计算顺序完全一致。
///
/// 平台采集源会先按 `max_width` 封顶（Windows 的 `capture_gpu_frame` /
/// `capture_hardware` 用 `encode_dimensions(.., 1.0, ..)`），编码循环随后再施加 `rates.scale`。
/// 补丁模式的目标帧缓冲必须落在**同一套**结果上，否则 4K + 非 1.0 缩放时两边会差一档
/// （视频 960×540、补丁 1920×1080），控制端就会因尺寸不符拒绝所有补丁。
///
/// `max_width` 必须是**本会话协商后的**有效上限（见 [`effective_max_encode_width`]）：
/// 默认 1920，硬件 H.264/H.265 + 原生分辨率时 3840。
pub(super) fn encode_target_dims(
    display_width: u32,
    display_height: u32,
    scale: f32,
    max_width: u32,
) -> (u32, u32) {
    let (capped_width, capped_height) =
        encode_dimensions(display_width, display_height, 1.0, max_width);
    encode_dimensions(capped_width, capped_height, scale, max_width)
}

/// 1080p 的像素数：内容上限的面积基准（见 [`content_area_permille`]）。
pub(super) const CONTENT_CAP_BASE_PIXELS: u64 = 1920 * 1080;

/// 编码面积相对 1080p 的倍数（千分比：1080p = 1000，4K = 4000）。
///
/// 内容上限（UI 1.2 Mbps / Mixed 2.5 Mbps）是在 1080p 上标定的。同一个**比例**的变化
/// 面积在 4K 上是四倍像素，按绝对码率收紧会让每像素比特掉到四分之一，文字就被量化糊
/// （见 [`crate::qos::RateController::set_content_area_permille`]）。这里用
/// **实际编码尺寸**（与视频路径同一套计算）算倍数，交给闭环等比放大。
#[must_use]
pub(super) fn content_area_permille(frame_width: u32, frame_height: u32, scale: f32, max_width: u32) -> u32 {
    let (width, height) = encode_dimensions(frame_width, frame_height, scale, max_width);
    let pixels = u64::from(width) * u64::from(height);
    u32::try_from(pixels.saturating_mul(1000) / CONTENT_CAP_BASE_PIXELS).unwrap_or(u32::MAX)
}

/// 本会话的有效编码宽度上限（像素）。
///
/// **只有硬件 H.264/H.265 + 用户显式开启原生分辨率**才放宽到
/// [`NATIVE_MAX_ENCODE_WIDTH`]（3840）；其余一律 [`MAX_ENCODE_WIDTH`]（1920）——
/// 包括「开了选项但对端只有 VP9」：VP9 软件解码 4K 在控制器侧仍是 37–58 ms 一帧。
#[must_use]
pub(super) fn effective_max_encode_width(codec: CodecId, native_resolution: bool) -> u32 {
    if native_resolution && matches!(codec, CodecId::H264 | CodecId::H265) {
        NATIVE_MAX_ENCODE_WIDTH
    } else {
        MAX_ENCODE_WIDTH
    }
}

/// 原生分辨率会话按**显示器面积**放大档位码率上限（帧率、缩放不动）。
///
/// `permille` 来自 [`bitrate_permille_for_pixels`]：1080p 显示器是 1000（原样），
/// 4K 是 4000。用实际像素算而不是「开关是否打开」，避免 1080p 显示器凭空拿到 4 倍。
pub(super) fn session_encode_options(options: EncodeOptions, permille: u32) -> EncodeOptions {
    if permille > 1000 {
        EncodeOptions {
            target_bitrate_kbps: scale_bitrate(options.target_bitrate_kbps, permille),
            ..options
        }
    } else {
        options
    }
}

/// 某台显示器在原生分辨率会话里的码率倍数（千分比）；非原生会话恒 1000。
///
/// `pixels` 必须是**采集/编码像素**（见 [`ScreenSource::encode_pixels`]），不是
/// [`DisplayInfo`] 的输入坐标系尺寸：macOS 的 `DisplayInfo` 是逻辑点，4K 原生会话
/// 直接按它算会让 3840×2160 只拿到 1080p 的码率。
pub(super) fn native_bitrate_permille(pixels: Option<(u32, u32)>, native_active: bool) -> u32 {
    if !native_active {
        return 1000;
    }
    pixels.map_or(NATIVE_BITRATE_FACTOR * 1000, |(width, height)| {
        bitrate_permille_for_pixels(u64::from(width) * u64::from(height))
    })
}

/// 平台采集/编码像素尺寸；平台不单独上报时退回 [`DisplayInfo`]（Windows 的物理像素）。
pub(super) fn display_encode_pixels(
    screen: &dyn ScreenSource,
    display: Option<&DisplayInfo>,
) -> Option<(u32, u32)> {
    display.map(|display| {
        screen
            .encode_pixels(display.id)
            .unwrap_or((display.width, display.height))
    })
}

/// 每会话常驻采集线程（`rt-capture`）的句柄。
///
/// 线程独占 [`run_capture`] 的全部阻塞调用（全帧/补丁采集与压缩、光标采样），主循环经标准库
/// 无界通道投递 [`CaptureJob`]——串行语义由主循环保证（只在没有采集在途时投递，正常至多
/// 1 项在途；只有看门狗判定在途丢失后才会在旧线程尚未返回时投下一项，此时旧线程已被
/// [`Self::restart`] 放弃，其过期结果靠 `generation` 丢弃）。
pub(super) struct CaptureWorker {
    /// 工作投递端；`None` = 线程创建失败（下一拍 `submit` 失败后由主循环 `restart` 重试）。
    pub(super) tx: Option<std::sync::mpsc::Sender<CaptureJob>>,
    pub(super) handle: Option<std::thread::JoinHandle<()>>,
    /// 置位后线程跳过排队中的任务并退出（会话收尾用）。
    pub(super) stop: Arc<AtomicBool>,
    pub(super) screen: Arc<dyn ScreenSource>,
    pub(super) reply: mpsc::Sender<CaptureOutcome>,
}

/// 投给 `rt-capture` 的一拍采集工作。
pub(super) struct CaptureJob {
    pub(super) display: u32,
    pub(super) generation: u64,
    pub(super) request: CaptureRequest,
}

impl CaptureWorker {
    /// 启动会话的采集线程（在线程创建失败时返回一个 `tx = None` 的句柄，下一拍重试）。
    pub(super) fn spawn(screen: Arc<dyn ScreenSource>, reply: mpsc::Sender<CaptureOutcome>) -> Self {
        let mut worker = Self {
            tx: None,
            handle: None,
            stop: Arc::new(AtomicBool::new(false)),
            screen,
            reply,
        };
        worker.restart();
        worker
    }

    /// 投递一拍采集。返回 `false` 表示通道不可用（线程缺失或已退出），调用方应 `restart`。
    pub(super) fn submit(&self, display: u32, generation: u64, request: CaptureRequest) -> bool {
        self.tx.as_ref().is_some_and(|tx| {
            tx.send(CaptureJob {
                display,
                generation,
                request,
            })
            .is_ok()
        })
    }

    /// 放弃当前线程（受控分离）并换一条新线程。
    ///
    /// 用于看门狗判定在途采集丢失（线程可能挂死在阻塞调用里）或通道已断开。旧线程的阻塞调用
    /// 返回后发现通道关闭即自行退出；即使它侥幸回传结果，也因 `generation` 过期被丢弃。
    pub(super) fn restart(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.tx = None;
        if let Some(handle) = self.handle.take() {
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        let (tx, rx) = std::sync::mpsc::channel::<CaptureJob>();
        let stop = Arc::new(AtomicBool::new(false));
        let screen = Arc::clone(&self.screen);
        let reply = self.reply.clone();
        let thread_stop = Arc::clone(&stop);
        match std::thread::Builder::new()
            .name("rt-capture".into())
            .spawn(move || capture_worker_loop(&screen, &rx, &reply, &thread_stop))
        {
            Ok(handle) => {
                self.tx = Some(tx);
                self.handle = Some(handle);
                self.stop = stop;
            }
            Err(err) => warn!(error = %err, "采集线程创建失败，等待下一拍重试"),
        }
    }

    /// 会话收尾：置停止标记、关通道；空闲线程立即回收。若线程正阻塞在采集调用里，
    /// 则受控分离（阻塞调用无法打断，与旧的 `spawn_blocking` 一致），它返回后自行退出。
    pub(super) fn shutdown(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.tx = None;
        if let Some(handle) = self.handle.take() {
            // 空闲线程在通道关闭后只需微秒级即可退出：给它一个小让让窗口再决定 join/分离。
            for _ in 0..256 {
                if handle.is_finished() {
                    let _ = handle.join();
                    return;
                }
                std::thread::yield_now();
            }
        }
    }
}

/// `rt-capture` 线程主体：逐项执行阻塞采集并经 `reply` 回传结果。
///
/// `run_capture` 可能 panic（平台实现 bug）：用 `catch_unwind` 吞掉并保持线程存活——
/// panic 的那一拍**不回传结果**，由会话主循环的看门狗按「在途丢失」处理（与旧实现
/// `spawn_blocking` 的 `JoinHandle` 被丢弃完全一致）。
pub(super) fn capture_worker_loop(
    screen: &Arc<dyn ScreenSource>,
    rx: &std::sync::mpsc::Receiver<CaptureJob>,
    reply: &mpsc::Sender<CaptureOutcome>,
    stop: &Arc<AtomicBool>,
) {
    while let Ok(job) = rx.recv() {
        if stop.load(Ordering::Relaxed) || reply.is_closed() {
            break;
        }
        let CaptureJob {
            display,
            generation,
            request,
        } = job;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_capture(screen.as_ref(), display, generation, request, reply);
        }));
        if outcome.is_err() {
            warn!(
                generation,
                "采集线程捕获到 panic，该拍结果作废（由看门狗兜底）"
            );
        }
    }
}

/// 后台采集任务要做的采集类型。
#[derive(Debug, Clone, Copy)]
pub(super) enum CaptureRequest {
    /// 全帧视频采集（CPU 或 GPU）。
    Frame {
        /// 是否走 GPU 采集。
        gpu: bool,
    },
    /// 脏矩形补丁采集（编码尺寸坐标系，紧包 NV12）。
    Patches {
        /// 编码缩放比例（语义同 [`crate::video::encode_dimensions`]）。
        scale: f32,
        /// 编码宽度封顶。
        max_width: u32,
    },
}

/// 一次后台采集的产物。
pub(super) enum CapturePayload {
    /// 全帧原始帧；失败为 `None`。
    Frame(Option<RawFrame>),
    /// 脏矩形补丁（**已在采集任务里压缩好**）；采集失败或「本拍不适合补丁」为 `None`。
    Patches(Option<PatchBatch>),
}

/// 采集任务里**已经完成 zstd 压缩**的一拍补丁。
///
/// 会话循环只据此做尺寸/活跃度判断、带宽预算和入队——压缩本身发生在常驻采集线程
/// `rt-capture`（[`run_capture`]）里，不再阻塞事件循环（旧实现会同步卡住循环 10–40 ms）。
pub(super) struct PatchBatch {
    /// 目标帧缓冲宽度（编码尺寸）。
    pub(super) width: u32,
    /// 目标帧缓冲高度（编码尺寸）。
    pub(super) height: u32,
    /// 本拍变化面积（千分比）。
    pub(super) changed_permille: u16,
    /// 原始脏矩形数（判断是否超过 [`MAX_REGION_RECTS`]）。
    pub(super) rect_count: usize,
    /// 本拍没有变化（空补丁；只有保活间隔到点才发送）。
    pub(super) empty: bool,
    /// 压缩后的 `RegionUpdate` 消息；`None` = 装不进单拍预算（调用方退出补丁模式）。
    pub(super) messages: Option<Vec<SessionMessage>>,
    /// 压缩后总字节数（`messages` 为 `Some` 时有效）。
    pub(super) bytes: u64,
}

/// 一次后台采集的结果。
pub(super) struct CaptureOutcome {
    /// 采集代次（见循环里的 `capture_generation`）：用于丢弃被看门狗判定为丢失的过期结果。
    pub(super) generation: u64,
    /// 采集产物（全帧或补丁）。
    pub(super) payload: CapturePayload,
    /// 阻塞采集任务**真正开始**的时刻（本端单调时钟，微秒）。
    ///
    /// 与 `capture_ts_us` 相减得采集本身耗时；与派发时刻相减得阻塞线程池/运行时调度等待
    /// （诊断用，见 [`crate::latency`]）。
    pub(super) started_us: u64,
    /// 本次采集耗时（微秒；采集失败时也记实际耗时）。**测量**用，不参与控制决策。
    ///
    /// 用微秒而不是毫秒：GPU 采集常在 1 ms 以内，毫秒取整会恒为 0（现场看到的就是这个）。
    pub(super) capture_us: u64,
    /// 采集**完成**的时刻（本端单调时钟，微秒；[`crate::clock::now_us`]）。
    ///
    /// 它随画面帧一路上线（`VideoPacket` / `RegionUpdate` 的 `capture_ts_us`），控制器据此算
    /// 「采集 → 解码完成」的端到端延迟（D2）。失败时仍填（该帧本来就不会上线，只求代码统一）。
    pub(super) capture_ts_us: u64,
    /// 本拍采样到的远端光标形状（进程内传递，不上线）。
    ///
    /// `None` = 平台不支持/读取失败；`Some(Hidden)` 表示远端隐藏了光标。即使采集失败也采样，
    /// 光标形状不依赖画面是否成功。
    pub(super) cursor: Option<CursorShape>,
}

/// 诊断：「输入 → 画面开始变」判据的变化面积门限（千分比）。
///
/// 50‰ 是「用户看得出来画面动了」的量级：悬停高亮、光标附近重绘通常低于它，
/// 点击标签/展开文件夹这种整块重绘远高于它。只用于 [`Stage::InputToChange`] 的采样。
pub(super) const INPUT_CHANGE_PERMILLE: u16 = 50;

/// 在常驻采集线程 `rt-capture` 里采集一帧（全帧视频或脏矩形补丁）。
///
/// `ScreenSource::capture`（xcap）是 CPU/IO 阻塞调用：1080p 几十毫秒，Wayland 的 xcap portal
/// 路径可能数秒。跑在 async worker 上会饿死同一 worker 上的控制通道读循环与心跳，故整体在
/// [`CaptureWorker`] 的常驻 OS 线程上执行（不再每拍 `spawn_blocking`）。
///
/// 本函数**可能 panic**（平台实现 bug）：调用方 [`capture_worker_loop`] 用 `catch_unwind`
/// 吞掉它、结果永不回传，由会话主循环的看门狗兜底（见 [`CAPTURE_WATCHDOG`]）。
pub(super) fn run_capture(
    screen: &dyn ScreenSource,
    display: u32,
    generation: u64,
    request: CaptureRequest,
    tx: &mpsc::Sender<CaptureOutcome>,
) {
    let started = Instant::now();
    // 诊断：采集任务真正开始的时刻（与派发时刻的差 = 阻塞线程池/运行时调度等待）。
    let started_us = crate::clock::now_us();
    let (payload, capture_us, capture_ts_us) = match request {
        CaptureRequest::Frame { gpu } => {
            let captured = if gpu {
                screen.capture_gpu(display)
            } else {
                screen.capture(display)
            };
            let capture_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
            // 采集**返回之后**立刻打时间戳：它是控制器的端到端延迟（采集→解码完成）的起点。
            // 失败路径也打（结果不会上线，只是让所有分支形状一致）。
            let capture_ts_us = crate::clock::now_us();
            let payload = CapturePayload::Frame(match captured {
                Ok(frame) => Some(frame),
                Err(err) => {
                    warn!(error = %err, "屏幕采集失败");
                    None
                }
            });
            (payload, capture_us, capture_ts_us)
        }
        CaptureRequest::Patches { scale, max_width } => {
            let captured = screen.capture_patches(display, scale, max_width);
            let capture_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
            let capture_ts_us = crate::clock::now_us();
            let batch = match captured {
                Ok(Some(patches)) => Some(build_patch_batch(display, &patches, capture_ts_us)),
                Ok(None) => None,
                Err(err) => {
                    warn!(error = %err, "脏矩形补丁采集失败");
                    None
                }
            };
            (CapturePayload::Patches(batch), capture_us, capture_ts_us)
        }
    };
    // 光标形状每拍采样一次（很便宜：`GetCursorInfo` 是常数时间）。**采集失败也采样**——
    // 形状与画面无关，一次采集错误不该让控制端的光标停住。`None` = 平台读不到。
    let cursor = screen.cursor_shape();
    // 接收端随会话循环存活；会话已结束时发送失败是正常的，忽略。
    let _ = tx.blocking_send(CaptureOutcome {
        generation,
        payload,
        started_us,
        capture_us,
        capture_ts_us,
        cursor,
    });
}

/// 在常驻采集线程里压好这一拍补丁。
///
/// **为什么不在会话循环里压**：zstd level 1 对复杂桌面内容单拍可达 10–40 ms，同步执行会
/// 直接拖慢采集节拍（真机表现为采集 30 Hz 掉到 ~22 Hz、偶发顿挫）。采集任务本来就是阻塞
/// 上下文，把压缩放进来后循环只做预算判断与入队。
///
/// 压缩器每拍新建（zstd 上下文构造是微秒级；30 Hz 下开销可忽略），换取无需跨任务搬运
/// 可变状态的简单性。
pub(super) fn build_patch_batch(display: u32, patches: &CapturedPatches, capture_ts_us: u64) -> PatchBatch {
    let mut compressor = match zstd::bulk::Compressor::new(PATCH_ZSTD_LEVEL) {
        Ok(compressor) => Some(compressor),
        Err(err) => {
            warn!(error = %err, "zstd 压缩器创建失败，本拍补丁作废");
            None
        }
    };
    let messages = compressor
        .as_mut()
        .and_then(|compressor| build_region_updates(compressor, display, patches, capture_ts_us));
    let bytes = messages.as_ref().map_or(0, |messages| {
        messages.iter().fold(0_u64, |acc, msg| {
            acc.saturating_add(region_update_bytes(msg))
        })
    });
    PatchBatch {
        width: patches.width,
        height: patches.height,
        changed_permille: patches.changed_permille,
        rect_count: patches.rects.len(),
        empty: patches.rects.is_empty(),
        messages,
        bytes,
    }
}

/// 消费一帧**全帧视频**采集结果：喂活动度/内容上限、推进补丁进入判据并投递编码任务。
///
/// 逻辑自 `run_controlled_inner` 的 `CapturePayload::Frame` 分支原样搬出：成功投递编码任务
/// 才清掉强制关键帧/强制编码请求，编码队列满则保留请求并跳过本帧（编码前丢帧、不破坏参考链），
/// 队列关闭按链路断开返回错误。
///
/// # Errors
/// 编码任务队列已关闭（写侧结束/会话收尾）时返回 [`link_closed`]。
#[expect(
    clippy::too_many_arguments,
    reason = "一帧采集结果要更新主循环的码率/补丁状态并投递编码任务；这些状态本就分散在主循环各局部量中"
)]
pub(super) fn handle_video_capture(
    frame: Option<RawFrame>,
    last_changed_permille: &mut u16,
    rate: &mut RateController,
    encode: &mut EncodeRates,
    queues: &OutboundQueues,
    capture_tick: &mut CapturePacer,
    next_capture_at: &mut Instant,
    screen_mode: &mut PatchMode,
    force_keyframe: &mut bool,
    force_encode: &mut bool,
    patch_capable: bool,
    base_frame_sent: &AtomicBool,
    max_encode_width: u32,
    display_id: u32,
    capture_us: u64,
    capture_wait_us: Option<u64>,
    capture_ts_us: u64,
    input_to_capture_us: Option<u64>,
    input_to_change_us: Option<u64>,
    capture_failures: &mut u32,
    encode_tx: &mpsc::Sender<EncodeJob>,
) -> RemoteResult<()> {
    if let Some(frame) = frame {
        debug!(capture_us, "采集一帧");
        *last_changed_permille = frame.changed_permille;
        // 逐帧升档：用户一开始拖窗/切窗口就放量，不等下一次 1 Hz 反馈
        // （那正是「一开始操作先顿一下」的根因）。
        refresh_activity(
            rate,
            encode,
            queues,
            capture_tick,
            next_capture_at,
            screen_mode.mode,
            *last_changed_permille,
        );
        // 进入判据只喂**视频**采集：连续多次低活跃才值得付补丁模式的
        // 固定开销。命中时本帧必须充当**基准全帧**（见模块文档的顺序约束）。
        //
        // 必须排除已在补丁模式的情况：切换瞬间可能还有一次在途的
        // 视频采集结果，不排除的话它会把计数攒到阈值、在补丁模式里
        // 又发一次强制全帧。
        if patch_capable
            && !screen_mode.is_patches()
            && screen_mode.observe_video(frame.changed_permille, std::time::Instant::now())
        {
            // 基准帧必须是 **IDR**：补丁只覆盖变化矩形，静态区域
            // 沿用这一帧。若它继承了一张糊的参考（切标签/整页重绘
            // 那一帧被单帧预算压过），整页会长期糊住——补丁模式里
            // 编码器不跑，intra refresh 也停了，没有别的自愈路径。
            *force_keyframe = true;
            *force_encode = true;
            base_frame_sent.store(false, Ordering::Relaxed);
        }
        // 内容上限按**编码像素数**等比放大：1080p 的 1.2 Mbps 在 4K
        // 上只有四分之一的每像素比特，文字会被量化糊（见 `qos` 的
        // `set_content_area_permille`）。几何变化本来就要重建 + 关键帧，
        // 所以这里每帧设置一次没有额外代价（内部按值去重）。
        rate.set_content_area_permille(content_area_permille(
            frame.width,
            frame.height,
            encode.scale,
            max_encode_width,
        ));
        let job = EncodeJob {
            display: display_id,
            rates: *encode,
            keyframe_bitrate_kbps: rate.keyframe_bitrate_kbps(),
            force_keyframe: *force_keyframe,
            force_encode: *force_encode,
            capture_us,
            capture_wait_us,
            capture_ts_us,
            input_to_capture_us,
            input_to_change_us,
            frame,
        };
        // 有界(2) 队列满 = 编码/发送侧还没消化完积压 → **编码之前**跳过这一
        // 帧（等价降帧率）。关键帧/强制编码请求保留到真正投递成功的那一次。
        match encode_tx.try_send(job) {
            Ok(()) => {
                *force_keyframe = false;
                *force_encode = false;
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                debug!("编码队列已满，跳过本轮采集（编码前丢帧，不破坏参考链）");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(link_closed()),
        }
    } else {
        // C5：采集调用返回错误（`run_capture` 已记日志）。只计数——
        // 会话继续，下一拍照常采集。
        *capture_failures = capture_failures.saturating_add(1);
    }
    Ok(())
}

/// 处理一次显示器复查拍：枚举、比较签名、推送 `DisplayList`，并在当前显示器消失或分辨率
/// 变化时重建补丁/编码器状态并立刻抓帧。
///
/// 逻辑自 `run_controlled_inner` 的 `display_tick` 分支原样搬出（空列表视为一次枚举失败）。
/// 返回错误只表示控制队列写入失败（写任务已结束/取消），调用方结束会话。
///
/// # Errors
/// 向控制队列投递 `DisplayList` 失败时返回该错误。
#[expect(
    clippy::too_many_arguments,
    reason = "显示器复查要更新主循环的目标显示器/补丁状态/采集节拍与诊断最大值，都是本端循环状态"
)]
pub(super) async fn handle_display_recheck(
    screen: &Arc<dyn ScreenSource>,
    displays: &mut Vec<DisplayInfo>,
    display_id: &mut u32,
    queues: &OutboundQueues,
    cancel: &CancellationToken,
    screen_mode: &mut PatchMode,
    patch_staging: &mut PatchStaging,
    force_keyframe: &mut bool,
    capture_tick: &mut CapturePacer,
    next_capture_at: &mut Instant,
    display_max_ms: &mut u64,
) -> RemoteResult<()> {
    let display_started = Instant::now();
    let fresh = screen.displays();
    *display_max_ms = (*display_max_ms).max(
        u64::try_from(display_started.elapsed().as_millis()).unwrap_or(u64::MAX),
    );
    if fresh.is_empty() {
        // 空列表一律视为**一次枚举失败**（拔掉唯一显示器、锁屏/切桌面瞬间等）：
        // 不应用。否则会把控制器列表清空、并把采集目标改成一块不存在的屏。
        debug!("显示器枚举返回空列表，保留旧列表");
    } else if display_signature(&fresh) != display_signature(displays) {
        let old_current = displays.iter().find(|d| d.id == *display_id).cloned();
        let count = fresh.len();
        *displays = fresh;
        // 控制队列（可取消地等空位、绝不丢）：GUI 据此刷新显示器下拉框。
        queues
            .enqueue_ctrl(
                cancel,
                SessionFrame::control(SessionMessage::DisplayList(displays.clone())),
            )
            .await?;
        let new_current = displays.iter().find(|d| d.id == *display_id);
        match (old_current, new_current) {
            // 当前采集的显示器被拔掉：改选 primary（没有则第一个），并立刻出帧。
            (_, None) => {
                if let Some(target) = displays
                    .iter()
                    .find(|d| d.primary)
                    .or_else(|| displays.first())
                {
                    let new_id = target.id;
                    info!(
                        "当前显示器 {display_id} 已消失，切换到显示器 {new_id}（共 {count} 台）"
                    );
                    *display_id = new_id;
                }
                // 几何/来源都变了：补丁模式的持久缓冲与编码器尺寸都要重建。
                screen_mode.exit(PatchExitReason::Reconfigure, std::time::Instant::now());
                patch_staging.clear();
                *force_keyframe = true;
                schedule_capture(capture_tick, next_capture_at, Instant::now());
            }
            // 当前显示器还在但分辨率变了：同上（控制器那块合成帧已作废）。
            (Some(old), Some(new)) if (old.width, old.height) != (new.width, new.height) => {
                info!(
                    "显示器 {} 分辨率变化 {}x{} -> {}x{}，重建编码器并强制关键帧",
                    *display_id, old.width, old.height, new.width, new.height
                );
                screen_mode.exit(PatchExitReason::Reconfigure, std::time::Instant::now());
                patch_staging.clear();
                *force_keyframe = true;
                schedule_capture(capture_tick, next_capture_at, Instant::now());
            }
            // 其它变化（拔插了别的显示器、primary 变了）：列表已刷新，当前采集目标
            // 不受影响，参考链与几何都没变，**不**插 IDR。
            (_, Some(_)) => {
                info!("显示器列表变化（当前显示器 {} 未变，共 {count} 台）", *display_id);
            }
        }
    }
    Ok(())
}

/// 处理一条控制器 `Input` 消息：注入输入、记录诊断起点，并按需提前下一拍采集/推进活动代次。
///
/// 逻辑自 `run_controlled_inner` 的 `Input` 分支原样搬出（含输入触发采集的两种路径：
/// 采集在途只记 `input_capture_pending`，否则按 [`input_capture_pull`] 重排节拍）。
#[expect(
    clippy::too_many_arguments,
    reason = "输入消息同时牵动注入、诊断时刻、采集节拍与活动代次，都是主循环持有的局部状态"
)]
pub(super) fn handle_input_message(
    event: InputEvent,
    inject: bool,
    capture: bool,
    input: &Arc<dyn InputSink>,
    input_events: &mut u32,
    latency_window: &Arc<std::sync::Mutex<LatencyWindow>>,
    last_input_us: &mut Option<u64>,
    pending_input_capture_us: &mut Option<u64>,
    input_activity: &AtomicU64,
    capture_in_flight: bool,
    input_capture_pending: &mut bool,
    last_capture_tick: Option<Instant>,
    mode: ScreenMode,
    encode: &EncodeRates,
    capture_tick: &mut CapturePacer,
    next_capture_at: &mut Instant,
) {
    *input_events = input_events.saturating_add(1);
    // `InputSink::apply` 是 enigo 注入，快操作（微秒级），留在 async worker
    // 上即可——为它付一次 `spawn_blocking` 的调度开销并不划算。
    if inject {
        // 诊断：注入本身的耗时，以及「输入已生效」的时刻（两条输入
        // 交互延迟测量的起点，见 [`crate::latency`]）。
        let inject_started = std::time::Instant::now();
        match input.apply(event) {
            Ok(()) if latency::enabled() => {
                let now = crate::clock::now_us();
                latency::record(
                    latency_window,
                    Stage::Inject,
                    u64::try_from(inject_started.elapsed().as_micros()).unwrap_or(u64::MAX),
                );
                *last_input_us = Some(now);
                *pending_input_capture_us = Some(now);
            }
            Ok(()) => {}
            Err(err) => warn!(error = %err, "输入注入失败"),
        }
    }
    // 输入**会改变远端画面**（拖窗/悬停/滚动/打字）：主动把下一拍采集
    // 拉近，不让用户白等一个周期节拍（见 [`input_capture_target`]）。
    //
    // 纯鼠标移动本身不进画面（采集帧不含光标，控制端用本机光标），
    // 但它会触发悬停效果、拖动窗口、滚动条等——照样要立刻采一拍照。
    if capture {
        // 输入是活动：推进代次，编码任务下一拍就退出静止保活退避
        // （见 [`IDLE_BACKOFF_AFTER`]）。放在采集相位调整之前——就算
        // 采集在途/被节拍拖住，最快那一拍的结果到达时退避也已复位。
        input_activity.fetch_add(1, Ordering::Relaxed);
        if capture_in_flight {
            // 采集在途：等结果回来时立刻补拍（见 capture_rx 分支）。
            *input_capture_pending = true;
        } else {
            let planned = *next_capture_at;
            if let Some(target) = input_capture_pull(
                Instant::now(),
                last_capture_tick,
                capture_tick_period(mode, encode),
                planned,
            ) {
                schedule_capture(capture_tick, next_capture_at, target);
                // `select!` 之后没有其它语句：本分支一结束就立刻回到循环顶部
                // 的「到期即派发」。因此 `target <= now` 时零额外等待（不经过
                // pacer 唤醒或下一轮 `select!` 轮询）；若 `target` 在未来，
                // 顶部检查不成立，仍由 pacer 按新相位到点唤醒。
            }
        }
    }
}
