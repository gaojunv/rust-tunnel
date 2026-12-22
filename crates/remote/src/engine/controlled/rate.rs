use super::*;

/// 把逐帧变化面积喂给内容上限，并在帧率变化时立刻重排采集节拍。
///
/// 升档必须赶在**本帧**编码之前生效：调用方在更新 `last_changed_permille` 之后、构造
/// [`EncodeJob`] 之前调用本函数。
pub(super) fn refresh_activity(
    rate: &mut RateController,
    encode: &mut EncodeRates,
    queues: &OutboundQueues,
    capture_tick: &mut CapturePacer,
    next_capture_at: &mut Instant,
    mode: ScreenMode,
    changed_permille: u16,
) {
    if NETWORK_LIMITS_ENABLED {
        rate.promote_activity(changed_permille);
    }
    let next = rate.current();
    if next.fps != encode.fps {
        schedule_capture(
            capture_tick,
            next_capture_at,
            Instant::now() + capture_tick_period(mode, &next),
        );
    }
    *encode = next;
    // pacing 描述的是**链路速率**，取 AIMD 值而不是内容上限钳制后的生效码率：小面积变化的
    // P 帧本来就只有几 KB，按 1.2 Mbps 摊开没有任何带宽收益，只会给大帧（关键帧）白加延迟。
    apply_rate_budget(queues, rate);
}

/// 把生效码率同步给发送侧的两层限速：大帧分块 pacing（[`crate::outbound::pacing_plan`]）与出码链路预算
/// （[`EncodeBudget`]）。两处都是「一个原子数字」，在主循环更新 QoS 生效值后统一写。
///
/// [`NETWORK_LIMITS_ENABLED`] 关闭时两层限速一律置 0（禁用）。
pub(super) fn apply_rate_budget(queues: &OutboundQueues, rate: &RateController) {
    if !NETWORK_LIMITS_ENABLED {
        queues.set_screen_pacing_kbps(0);
        queues.set_link_budget_kbps(0);
        return;
    }
    queues.set_screen_pacing_kbps(rate.keyframe_bitrate_kbps());
    // 链路预算不得低于编码器当前生效码率的 1.25 倍：`link_budget_kbps` 来自「实测交付
    // 峰值 × 1.25」，而实测交付字节本身受预算限制——静止/低复杂度内容把峰值拉低后，
    // 切换到大面积重绘时预算会卡在 4–10 Mbps 的自我强化低点，把 40 Mbps 档位的正常出码
    // 连续跳过（2026-12-16 本地 4K60 高熵视频：启动 3 秒仅 7 fps，QP 放宽后才慢慢恢复）。
    // 真实慢链路时 QoS 会先把生效码率降下来，这个下限随之下移，不会过度灌满慢链路。
    let budget_kbps = if rate.network_pressure() {
        // 已出现网络压力：按实测交付峰值（×1.0）收紧，避免继续 25% 超发堆排队时延。
        rate.link_budget_kbps().min(rate.constrained_budget_kbps())
    } else {
        // 健康链路：预算不低于当前生效码率 × 1.25，避免「预算限制实测峰值 → 预算更低」
        // 的自我强化低点把 40 Mbps 档位的正常出码连续跳过。
        let floor_kbps = rate.current().bitrate_kbps.saturating_mul(5).div_ceil(4);
        rate.link_budget_kbps().max(floor_kbps)
    };
    queues.set_link_budget_kbps(budget_kbps);
}

/// 把 `QosFeedback` 的 v14 带宽估计字段还原成 [`BandwidthEstimate`]。
///
/// `trend_state` 只认 [`QOS_TREND_OVERUSE`] / [`QOS_TREND_UNDERUSE`]，其它值（含
/// [`crate::session::QOS_TREND_NORMAL`] 与未知值）一律按 [`TrendState::Normal`]；
/// `trend_permille` 是 `trend × 1000`，还原回 `[-1, 1]` 的 `f32`。
#[must_use]
pub(super) fn transport_estimate_from_wire(
    bw_kbps: u32,
    trend_permille: i16,
    trend_state: u8,
    loss_permille: u16,
) -> BandwidthEstimate {
    let state = match trend_state {
        QOS_TREND_OVERUSE => TrendState::Overuse,
        QOS_TREND_UNDERUSE => TrendState::Underuse,
        _ => TrendState::Normal,
    };
    BandwidthEstimate {
        kbps: bw_kbps,
        trend: f32::from(trend_permille) / 1000.0,
        state,
        loss_permille,
    }
}

/// 把一条 `QosFeedback` 落到 [`RateController`]：先走旧入口
/// [`RateController::on_feedback_at`]（心跳 RTT / 积压 / 解码耗时 / 投递率），再走传输层
/// 带宽估计入口 [`RateController::on_transport_estimate`]（v14 延迟梯度）。
///
/// 两个入口**共享同一个 1 s 冷却**：旧入口降档后新入口必为 `Hold`，新入口降档后旧入口的
/// 降档路径也被同一道闸挡住，不存在两套冷却各自为政。`bw_kbps == 0`（估计器尚无样本）时新
/// 入口按 `bw.rs` 语义直接 `Hold`，整体行为与 v13（只调旧入口）一致。
///
/// 返回的 [`QosDecision`] 取两次调用后的**最终生效值**（`rates` 来自第二次调用之后的
/// `current()`）；动作取真正改变了生效值的那一侧（传输层 `Hold` 时沿用旧入口的动作，反之
/// 亦然），`force_keyframe` 取两者之或——传输层入口恒不置位，几何变化仍只由旧入口负责，
/// 因此不会因为新入口多出关键帧或分辨率变化。
pub(super) fn apply_qos_feedback(
    rate: &mut RateController,
    feedback: &Feedback,
    local_backlog: u32,
    sent_kbps: Option<u32>,
    estimate: &BandwidthEstimate,
    now: std::time::Instant,
) -> QosDecision {
    let base = rate.on_feedback_at(*feedback, local_backlog, sent_kbps, now);
    // 同一拍防「双爬坡」：旧入口刚升过码率/帧率时，新入口在 Normal/Underuse 下不能再叠一次
    // 同方向爬坡（冷却只挂在降档上；不设这道闸，健康探路期 1 s 内会 12→27→60 连跳两档，
    // 20 Mbps 档实测会一口气越过链路容量）。过载（Overuse）证据仍允许新入口抢先降档。
    if base.action == QosAction::Increase && estimate.state != TrendState::Overuse {
        return base;
    }
    let transport = rate.on_transport_estimate(estimate, now);
    let action = if transport.action == QosAction::Hold {
        base.action
    } else {
        transport.action
    };
    QosDecision {
        rates: transport.rates,
        force_keyframe: base.force_keyframe || transport.force_keyframe,
        action,
    }
}

/// 计量窗口换算：把「累计字节差值」按**实际间隔**算成 kbps。
///
/// 抽成纯函数便于单测：`elapsed` 为 0（两次反馈落在同一毫秒/计时精度不足）时由
/// [`kbps_from_bytes`] 的 `max(1 ms)` 兜底，**绝不除零**。
pub(super) fn window_kbps(prev_bytes: u64, now_bytes: u64, elapsed: Duration) -> u32 {
    kbps_from_bytes(now_bytes.saturating_sub(prev_bytes), elapsed)
}

/// 画面出站字节计量器（进程内，不上线）。
///
/// 只累计**真正交给画面队列**的载荷字节：视频是 `VideoPacket.data.len()`，补丁是各
/// `RegionRect.data.len()` 之和。它与编码任务的 [`EncodeStatsWindow`] **互不影响**——后者
/// 仍是「编码侧出码」，角标的「目标/实际码率」继续用它。
///
/// 速率**不在这里按固定节拍采样**：由会话主循环在每次收到 `QosFeedback` 时用累计差值与
/// 实际间隔现算（见 `run_controlled` 的反馈分支）。这样发出的窗口恰好是「上一条反馈 → 本
/// 条反馈」，与控制器 `recv_kbps` 的窗口只差一个单向延迟，不会因两个独立 1 s 计时器的相位
/// 差把突发流量算成 `0.2×` 或 `5×`。
pub(super) struct ScreenSendMeter {
    /// 累计交给画面队列的载荷字节数（编码任务与会话主循环都累加）。
    pub(super) bytes: AtomicU64,
    /// 累计交给画面队列的视频帧数（QoS 解码占用率的「实测吞吐」，见 [`Feedback::fps`]）。
    pub(super) frames: AtomicU64,
}

impl ScreenSendMeter {
    pub(super) fn new() -> Self {
        Self {
            bytes: AtomicU64::new(0),
            frames: AtomicU64::new(0),
        }
    }

    /// 记一笔真正交付给画面队列的载荷字节。
    pub(super) fn add_bytes(&self, bytes: u64) {
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    /// 记一帧真正交付给画面队列的视频帧。
    pub(super) fn add_frame(&self) {
        self.frames.fetch_add(1, Ordering::Relaxed);
    }

    /// 累计字节数（主循环据此算窗口差值）。
    pub(super) fn total_bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// 累计视频帧数（主循环据此算窗口实测吞吐）。
    pub(super) fn total_frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }
}

/// 组装被控端每秒上报的整机遥测（[`HostStats`]）。
///
/// # 数据来源（**不要**在这里读任何会阻塞的东西）
///
/// - 身份：`std::env::consts::OS`（[`ControlledConfig`] 没有平台字段）+ 编码器快照 +
///   [`ScreenSource::capture_info`]；
/// - 遥测：编码任务每秒写入的 [`EncodeSnapshot`]；
/// - 模式：`patch_mode`（补丁状态机）、`activity`（QoS 的内容档）、`scale`（当前生效缩放）；
/// - C5：主循环累计的采集失败 + `CaptureInfo` 三个**累计计数**的每秒差分。
///
/// 上一份 [`CaptureInfo`] 由 `last_info` 持有，本函数会就地更新它——差分必须恰好每个上报周期
/// 做一次，重复调用会丢事件。
///
/// `scale_permille` 的浮点→整数转换在这里是一处有意的截断：缩放比例恒在
/// `[min_scale, 1.0]`，乘 1000 后远在 `u16` 范围内。
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "缩放比例由 QoS 决定且恒在 [min_scale, 1.0]，乘 1000 后落在 u16 内"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "组装的都是会话主循环已持有的本端状态（采集源/快照/速率/显示器/累计计数），\
              打包成结构体反而要在每秒心跳拍多构造一次"
)]
pub(super) fn build_host_stats(
    screen: &Arc<dyn ScreenSource>,
    snapshot: &std::sync::Mutex<Option<EncodeSnapshot>>,
    encode: &EncodeRates,
    rate: &RateController,
    displays: &[DisplayInfo],
    display_id: u32,
    patch_mode: bool,
    native_resolution: bool,
    capture_failures: u32,
    last_info: &mut Option<CaptureInfo>,
) -> HostStats {
    let snap = snapshot
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
        .unwrap_or_default();
    let capture = screen.capture_info();
    // 三个累计计数 → 每秒增量：首份快照（无上一份）没有基线，给 0 而不是「开机以来的全部」。
    let (capture_fallbacks, capture_open_fallbacks, no_new_frame) = last_info
        .replace(capture.clone())
        .map_or((0, 0, 0), |prev| {
            (
                u32::try_from(capture.fallbacks.saturating_sub(prev.fallbacks)).unwrap_or(u32::MAX),
                u32::try_from(capture.open_fallbacks.saturating_sub(prev.open_fallbacks))
                    .unwrap_or(u32::MAX),
                u32::try_from(capture.no_new_frame.saturating_sub(prev.no_new_frame))
                    .unwrap_or(u32::MAX),
            )
        });
    let (display_width, display_height) = displays
        .iter()
        .find(|d| d.id == display_id)
        .map_or((0, 0), |d| (d.width, d.height));
    let (encode_width, encode_height) = snap.encode_dims.unwrap_or((0, 0));
    let activity = match rate.activity() {
        crate::qos::Activity::Ui => HostActivity::Ui,
        crate::qos::Activity::Mixed => HostActivity::Mixed,
        crate::qos::Activity::Active => HostActivity::Active,
    };
    HostStats {
        platform: std::env::consts::OS.to_owned(),
        encoder_backend: snap.encoder_info.backend.clone(),
        encoder_name: snap.encoder_info.name.clone(),
        encoder_adapter: snap.encoder_info.adapter.clone(),
        capture_backend: capture.backend.clone(),
        capture_adapter: capture.adapter.clone(),
        gpu_capture: capture.gpu_capture,
        gpu_encode: snap.encoder_info.gpu_input,
        gpu_disabled: capture.gpu_disabled,
        gpu_disabled_reason: capture.gpu_disabled_reason.clone(),
        native_resolution,
        encode_width,
        encode_height,
        display_width,
        display_height,
        capture_us: snap.capture_us,
        encode_ms: snap.encode_ms,
        fps: snap.fps,
        bitrate_kbps: snap.bitrate_kbps,
        sent_kbps: snap.sent_kbps,
        skipped: snap.skipped,
        keyframes: snap.keyframes,
        idr_kbps: snap.idr_kbps,
        idr_bytes: snap.idr_bytes,
        p_kbps: snap.p_kbps,
        changed_permille: snap.changed_permille,
        scale_permille: (encode.scale * 1000.0)
            .round()
            .clamp(0.0, f32::from(u16::MAX)) as u16,
        activity,
        patch_mode,
        out_queue_depth: snap.out_queue_depth,
        out_queue_skips: snap.out_queue_skips,
        encoder_rebuilds: snap.encoder_rebuilds,
        forced_idrs: snap.forced_idrs,
        capture_failures,
        capture_fallbacks,
        capture_open_fallbacks,
        no_new_frame,
    }
}

/// 出码窗口推进器：记录上一次窗口边界与累计字节/帧数，按每条 `QosFeedback` 推进一次。
///
/// 自 `run_controlled_inner` 的 `advance_meter` 闭包搬出：窗口恰好是「上一条反馈 → 本条
/// 反馈」，首条反馈的窗口是「会话开始 → 首条反馈」，窗口字节/帧数取自 [`ScreenSendMeter`]。
pub(super) struct SendMeterWindow {
    /// 上次采样时的累计出码字节。
    bytes: u64,
    /// 上次采样时的累计交付视频帧数。
    frames: u64,
    /// 上次采样时刻。
    at: Instant,
}

impl SendMeterWindow {
    /// 以当前时刻为窗口起点新建（累计值从 0 起算）。
    pub(super) fn new() -> Self {
        Self {
            bytes: 0,
            frames: 0,
            at: Instant::now(),
        }
    }

    /// 推进窗口并返回（本窗口交付码率 kbps、本窗口实测发出帧率 fps）。
    pub(super) fn advance(&mut self, meter: &ScreenSendMeter) -> (Option<u32>, Option<u32>) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.at);
        let total_bytes = meter.total_bytes();
        let total_frames = meter.total_frames();
        let sample = (
            window_kbps(self.bytes, total_bytes, elapsed),
            window_fps(self.frames, total_frames, elapsed),
        );
        self.bytes = total_bytes;
        self.frames = total_frames;
        self.at = now;
        (Some(sample.0), Some(sample.1))
    }
}

/// 把一条 `QosFeedback` 落到 QoS 闭环：喂活动度、推进投递窗口、调 [`apply_qos_feedback`]，
/// 同步采集节拍/pacing 预算/强制关键帧请求，并在签名变化时记一条 `info`。
///
/// 逻辑自 `run_controlled_inner` 的 `QosFeedback` 默认分支原样搬出。
#[expect(
    clippy::too_many_arguments,
    reason = "线上反馈 8 个字段 + 落地要读写的速率/编码/队列/节拍/日志签名状态，拆结构体反而多一层搬运"
)]
pub(super) fn handle_qos_feedback(
    rtt_ms: u32,
    recv_kbps: u32,
    decode_ms: u32,
    backlog: u32,
    bw_kbps: u32,
    trend_permille: i16,
    trend_state: u8,
    loss_permille: u16,
    rate: &mut RateController,
    encode: &mut EncodeRates,
    queues: &OutboundQueues,
    capture_tick: &mut CapturePacer,
    next_capture_at: &mut Instant,
    meter_window: &mut SendMeterWindow,
    screen_send_meter: &ScreenSendMeter,
    last_changed_permille: u16,
    force_keyframe: &mut bool,
    last_qos_log: &mut Option<(QosAction, u32, u8, u32)>,
) {
    // 控制器的每秒反馈 + 本端出站队列积压 → 一次 AIMD 决策。
    // **码率/帧率走在线重配置（不重建、不插 IDR）**，只有降分辨率才置
    // `force_keyframe`（几何变化，见 [`crate::qos`]）。
    //
    // 先喂**本端**的变化面积：它只收紧/放开生效值上限，不改 AIMD 状态、
    // 不置关键帧（见 `RateController::observe_activity`）。升档已由每帧的
    // `promote_activity` 抢先完成，这里主要负责**带迟滞的降档**。
    rate.observe_activity(last_changed_permille);
    let local_backlog = u32::try_from(queues.screen_backlog()).unwrap_or(u32::MAX);
    // 上一个窗口**实际交给画面队列**的码率（视频 + 补丁）。窗口由
    // `advance_meter` 推进为「上一条反馈 → 本条反馈」，与控制器回报的
    // `recv_kbps`（同一段窗口）只差一个单向延迟，可安全算投递率；
    // 首条反馈没有窗口（`None`），不算投递率。
    let (sent_kbps_now, measured_fps_now) = meter_window.advance(screen_send_meter);
    // v14：同一时刻先走旧入口（`on_feedback_at`），再用反馈里的延迟梯度
    // 带宽估计走新入口（`on_transport_estimate`）；两者共享 1 s 冷却，
    // `bw_kbps == 0`（无样本）时新入口 Hold，行为与 v13 一致。两个入口
    // 只动 AIMD 状态，不重建编码器、不插 IDR、不改几何（见 `apply_qos_feedback`）。
    let feedback = Feedback {
        rtt_ms,
        recv_kbps,
        decode_ms,
        backlog,
        // 本窗口实测发出帧率（0 = 首条反馈尚无样本 → QoS 回退到生效设定值）。
        fps: measured_fps_now.unwrap_or(0),
    };
    let estimate =
        transport_estimate_from_wire(bw_kbps, trend_permille, trend_state, loss_permille);
    let decision = apply_qos_feedback(
        rate,
        &feedback,
        local_backlog,
        sent_kbps_now,
        &estimate,
        std::time::Instant::now(),
    );
    if decision.rates.fps != encode.fps {
        // 帧率变了：采集节拍要立刻跟着变（与 `SetQuality` 同款）。
        let at = Instant::now() + decision.rates.capture_interval();
        schedule_capture(capture_tick, next_capture_at, at);
    }
    *encode = decision.rates;
    apply_rate_budget(queues, rate);
    if decision.force_keyframe {
        *force_keyframe = true;
    }
    let signature = (
        decision.action,
        encode.bitrate_kbps,
        encode.fps,
        encode.scale.to_bits(),
    );
    if *last_qos_log != Some(signature) {
        *last_qos_log = Some(signature);
        // 投递率也内联进消息文本：GUI 日志层会丢掉 tracing 字段，只保留文本。
        let delivery_ratio = sent_kbps_now
            .filter(|sent| *sent > 0)
            .map_or(0.0, |sent| f64::from(recv_kbps) / f64::from(sent));
        // 首条反馈尚无窗口时打印 `-`，别让读者把 0 当成真实出码。
        let sent_label = sent_kbps_now.map_or_else(|| "-".to_owned(), |sent| sent.to_string());
        info!(
            "QoS 调整 action={:?} rtt={}ms rtt_smooth={:?} baseline={:?} recv_kbps={} sent_kbps={} delivery_ratio={:.2} decode_ms={} backlog={} local_backlog={} bitrate_kbps={} fps={} measured_fps={:?} scale={:.3} changed_permille={} cap_kbps={:?} cap_fps={:?} bw_kbps={} bw_state={:?} bw_trend={:.3} bw_loss_permille={}",
            decision.action,
            rtt_ms,
            rate.smoothed_rtt_ms(),
            rate.baseline_rtt_ms(),
            recv_kbps,
            sent_label,
            delivery_ratio,
            decode_ms,
            backlog,
            local_backlog,
            encode.bitrate_kbps,
            encode.fps,
            measured_fps_now,
            encode.scale,
            last_changed_permille,
            rate.content_cap_kbps(),
            rate.content_cap_fps(),
            estimate.kbps,
            estimate.state,
            estimate.trend,
            estimate.loss_permille,
        );
    }
}

/// 处理控制器 `SetQuality`：换档位上限、必要时放宽/收回原生编码宽度、重置闭环到新上限。
///
/// 逻辑自 `run_controlled_inner` 的 `SetQuality` 分支原样搬出（含日志与强制关键帧）。
#[expect(
    clippy::too_many_arguments,
    reason = "换档位要同时更新编码宽度/上限槽、速率控制、编码参数、补丁状态与采集节拍，都是主循环持有的本端状态"
)]
pub(super) fn handle_set_quality(
    preset: QualityPreset,
    config: &ControlledConfig,
    codec: CodecId,
    max_encode_width: &mut u32,
    native_active: &mut bool,
    screen: &Arc<dyn ScreenSource>,
    max_encode_width_shared: &AtomicU32,
    rate: &mut RateController,
    selected_fps: Option<u8>,
    encode: &mut EncodeRates,
    queues: &OutboundQueues,
    screen_mode: &mut PatchMode,
    patch_staging: &mut PatchStaging,
    force_keyframe: &mut bool,
    capture_tick: &mut CapturePacer,
    next_capture_at: &mut Instant,
    displays: &[DisplayInfo],
    display_id: u32,
) {
    // 档位是**上限**：换上限并把闭环重置到新上限（用户显式意图，不带降级历史）。
    // 原生分辨率由**控制端**显式选「原生」档请求，被控端只保留「允许」开关
    //（`allow_native_resolution`）：两者同时成立才放宽到原生宽度（仅硬件 H.264/H.265；
    // VP9 仍 1920）；其它档位恢复到 1920，控制端没选原生时被控端绝不自作主张。
    let native_requested = config.allow_native_resolution && preset == QualityPreset::Native;
    let want_width = effective_max_encode_width(codec, native_requested);
    if want_width != *max_encode_width {
        *max_encode_width = want_width;
        *native_active = *max_encode_width > MAX_ENCODE_WIDTH;
        screen.set_max_encode_width(*max_encode_width);
        max_encode_width_shared.store(*max_encode_width, Ordering::Relaxed);
        info!(
            "编码宽度上限（被控端） max_width={} native={}",
            *max_encode_width, *native_active
        );
    }
    // 原生分辨率会话按**当前显示器面积**放大（见 `session_encode_options`）。
    rate.set_ceiling(session_encode_options(
        preset.options(),
        native_bitrate_permille(
            display_encode_pixels(&**screen, displays.iter().find(|d| d.id == display_id)),
            *native_active,
        ),
    ));
    // 用户显式选的帧率优先级高于档位默认值：换画质不应把它覆盖回去。
    if let Some(fps) = selected_fps {
        rate.set_frame_rate_ceiling(fps);
    }
    *encode = rate.current();
    // pacing 跟随 AIMD 链路码率（大帧摊开的时间按它算）。
    apply_rate_budget(queues, rate);
    // 档位可能改缩放 → 几何可能变化：补丁模式的持久缓冲尺寸随之作废，
    // 必须退出（并靠下面的 `force_keyframe` 重发基准）。
    screen_mode.exit(PatchExitReason::Reconfigure, std::time::Instant::now());
    patch_staging.clear();
    let at = Instant::now() + encode.capture_interval();
    schedule_capture(capture_tick, next_capture_at, at);
    *force_keyframe = true;
}

/// 主循环每秒诊断计数的累计器（采集节拍/采集等待/输入事件/显示器复查耗时）。
///
/// 这些量只在每秒心跳拍读一次、打印后整体清零；收拢成结构体后心跳处理不必逐一搬运
/// 十来个局部变量。
#[derive(Default)]
pub(super) struct LoopDiag {
    /// 采集节拍间隔累计（毫秒）。
    pub(super) tick_dt_sum_ms: u64,
    /// 采集节拍间隔样本数。
    pub(super) tick_dt_count: u32,
    /// 间隔超过 40 ms 的慢拍数。
    pub(super) tick_slow: u32,
    /// 上一拍仍在途而跳过派发的次数。
    pub(super) tick_spawn_skip: u32,
    /// 采集等待（派发 → 结果回传）累计（毫秒）。
    pub(super) cap_wait_sum_ms: u64,
    /// 采集等待样本数。
    pub(super) cap_wait_count: u32,
    /// 采集等待最大值（毫秒）。
    pub(super) cap_wait_max_ms: u64,
    /// 本秒收到的输入事件数。
    pub(super) input_events: u32,
    /// 显示器复查枚举耗时最大值（毫秒）。
    pub(super) display_max_ms: u64,
}

/// 处理一次心跳拍：存活检测、周期 IDR 兜底、发送 `Heartbeat`，并上报整机遥测与延迟汇总。
///
/// 逻辑自 `run_controlled_inner` 的 `heartbeat.tick()` 分支原样搬出。返回：
/// - `Ok(None)`：本拍正常结束，继续主循环；
/// - `Ok(Some(reason))`：对端心跳超时，调用方以该原因**非主动**结束会话（`deliberate: false`）；
/// - `Err(err)`：向控制队列投递心跳/遥测失败，调用方结束会话。
///
/// # Errors
/// 控制队列写入失败时返回该错误。
#[expect(
    clippy::too_many_arguments,
    reason = "心跳拍同时做存活检测、周期 IDR 判定、心跳发送与整机遥测，读写的是主循环持有的全部本端状态"
)]
#[expect(
    clippy::too_many_lines,
    reason = "存活检测 + 周期 IDR 兜底 + 心跳发送 + 遥测组装与清零是一段连续的心跳拍处理"
)]
pub(super) async fn handle_heartbeat_tick(
    heartbeat_sent: &mut VecDeque<Instant>,
    last_ack_at: Option<Instant>,
    last_keyframe_us: &Arc<AtomicU64>,
    screen_mode: &PatchMode,
    force_keyframe: &mut bool,
    encode_snapshot: &std::sync::Mutex<Option<EncodeSnapshot>>,
    queues: &OutboundQueues,
    cancel: &CancellationToken,
    screen: &Arc<dyn ScreenSource>,
    encode: &EncodeRates,
    rate: &RateController,
    displays: &[DisplayInfo],
    display_id: u32,
    native_active: bool,
    capture_failures: &mut u32,
    last_capture_info: &mut Option<CaptureInfo>,
    stats: &SessionStatsReporter,
    latency_window: &Arc<std::sync::Mutex<LatencyWindow>>,
    diag: &mut LoopDiag,
) -> RemoteResult<Option<String>> {
    // 存活检测：队首是最老的未应答心跳。超过 `LIVENESS_TIMEOUT` 仍没配对，说明链路
    // 已经断了（中继停转发但 TCP 未断时对端不会给我们任何错误，会话会「永久冻结」
    // 而 UI 仍显示在线）。必须在容量上限的 `pop_front` 之前判（理由同控制器侧）。
    // 队列空（还没发过心跳）时不判。
    if heartbeat_sent
        .front()
        .is_some_and(|sent| sent.elapsed() >= LIVENESS_TIMEOUT)
    {
        let last_ack_ms =
            last_ack_at.map(|at| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX));
        warn!(?last_ack_ms, "对端心跳超时（链路可能已中断），结束会话");
        return Ok(Some("对端心跳超时（链路可能已中断）".to_owned()));
    }
    // 周期 IDR 兜底（1 Hz 心跳拍顺带检查，不额外引定时器）：全帧视频下若距上个
    // 关键帧已超过 [`PERIODIC_KEYFRAME_INTERVAL`]，主动置一次 `force_keyframe`。
    // 它只兜「控制端整段没恢复」（丢包风暴、请求被限频吞掉）；正常会话里静止 P 帧
    // 保活已经让画面持续流动，这个分支几乎不会命中。
    //
    // **补丁模式里不发**：编码器根本不跑，没有参考链要刷新（真机 `att1.log` 里
    // 「周期兜底」一条都没有命中）。**刚离开补丁模式也不发**：`last_keyframe_us`
    // 在补丁期间不会推进，一次 30 s 的补丁会话结束后它会显得「30 秒没关键帧」，
    // 于是退出的第一拍就白插一张 200–400 KB 的 IDR——而退出后的第一帧 P 帧就够
    // （补丁不碰参考链）。判据因此取二者中较新的那个时刻。
    //
    // `last_keyframe_us == 0` = 还没有关键帧（会话刚起）：跳过，等首帧 IDR 写值，
    // 否则会话一开始就会白插一个重复的 IDR。`force_keyframe` 已为真时也不必重复。
    let last_kf_us = last_keyframe_us.load(Ordering::Relaxed);
    let periodic_us = u64::try_from(PERIODIC_KEYFRAME_INTERVAL.as_micros()).unwrap_or(u64::MAX);
    let patch_recent =
        screen_mode.recently_exited(PERIODIC_KEYFRAME_INTERVAL, std::time::Instant::now());
    let intra_refresh_active = encode_snapshot
        .lock()
        .ok()
        .and_then(|slot| slot.as_ref().map(|snap| snap.intra_refresh_active))
        .unwrap_or(false);
    if periodic_keyframe_due(
        screen_mode.mode == ScreenMode::Video,
        *force_keyframe,
        patch_recent,
        intra_refresh_active,
        last_kf_us,
        crate::clock::now_us(),
        periodic_us,
    ) {
        *force_keyframe = true;
        debug!(
            age_ms = crate::clock::now_us().saturating_sub(last_kf_us) / 1000,
            "距上个关键帧超过周期兜底间隔，强制刷新 IDR"
        );
    }
    // FIFO 配对：迟到的 ack 认领最老的未应答心跳，而不是最新那个。
    if heartbeat_sent.len() >= HEARTBEAT_SENT_CAP {
        heartbeat_sent.pop_front();
    }
    heartbeat_sent.push_back(Instant::now());
    queues
        .enqueue_ctrl(
            cancel,
            SessionFrame::control(SessionMessage::Heartbeat {
                t1_us: crate::clock::now_us(),
            }),
        )
        .await?;
    // 同一拍（1s）向控制器上报整机遥测。这里也把同一份数据喂给本机 UI
    // （被控端横幅/状态页要显示「采集 x ms · 编码 y ms」）。
    //
    // 读的都是共享槽/原子/本端变量，**不做任何阻塞调用**：`screen.capture_info()`
    // 由平台实现保证常数时间（只读几个 `AtomicU64` 与已缓存的适配器名）。
    let host = build_host_stats(
        screen,
        encode_snapshot,
        encode,
        rate,
        displays,
        display_id,
        screen_mode.is_patches(),
        native_active,
        *capture_failures,
        last_capture_info,
    );
    // 诊断：每秒打印被控端真实遥测（**debug**；默认 info 下静默）。`fps` 是
    // **实测**编码帧率（不是目标值），配合 `capture_us` / `encode_ms` /
    // `out_queue_skips` 可判断掉帧发生在采集、编码还是发送背压。
    debug!(
        fps = host.fps,
        capture_us = host.capture_us,
        encode_ms = host.encode_ms,
        skipped = host.skipped,
        keyframes = host.keyframes,
        idr_kbps = host.idr_kbps,
        p_kbps = host.p_kbps,
        changed_permille = host.changed_permille,
        out_queue_depth = host.out_queue_depth,
        out_queue_skips = host.out_queue_skips,
        encoder_rebuilds = host.encoder_rebuilds,
        forced_idrs = host.forced_idrs,
        patches = host.patch_mode,
        activity = ?host.activity,
        encoder_backend = %host.encoder_backend,
        encoder_name = %host.encoder_name,
        capture_backend = %host.capture_backend,
        gpu_capture = host.gpu_capture,
        gpu_encode = host.gpu_encode,
        encode_width = host.encode_width,
        encode_height = host.encode_height,
        scale_permille = host.scale_permille,
        tick_ms = if diag.tick_dt_count > 0 {
            diag.tick_dt_sum_ms / u64::from(diag.tick_dt_count)
        } else {
            0
        },
        tick_slow = diag.tick_slow,
        tick_spawn_skip = diag.tick_spawn_skip,
        cap_wait_ms = if diag.cap_wait_count > 0 {
            diag.cap_wait_sum_ms / u64::from(diag.cap_wait_count)
        } else {
            0
        },
        cap_wait_max_ms = diag.cap_wait_max_ms,
        input_events = diag.input_events,
        display_max_ms = diag.display_max_ms,
        "被控端每秒遥测"
    );
    // 诊断：每秒一行分阶段延迟汇总（**只在延迟诊断打开时**）。
    // 与上面的 `debug!` 分开：那条是既有遥测（debug 级），这条是给「切标签为什么
    // 慢」用的拆解（info 级、默认完全静默）。窗口由主循环/编码任务/写任务共写。
    if latency::enabled() {
        if let Some(report) = latency::take_report(latency_window, Side::Controlled) {
            // 全部信息塞进 message：GUI 的日志面板 / 服务端日志只保留 `message`
            // 字段（结构化字段会被丢掉），文件与 stdout 则两种都完整。
            info!(
                target: "latency",
                "controlled fps={} patches={} {}",
                host.fps,
                host.patch_mode,
                report.summary()
            );
        }
    }
    // 本秒诊断计数已上报，清零后重新累计。
    *diag = LoopDiag::default();
    stats.report(SessionStats::Host(Box::new(host.clone())));
    queues
        .enqueue_ctrl(
            cancel,
            SessionFrame::control(SessionMessage::HostStats(host)),
        )
        .await?;
    // C5 的每秒增量上报完即清零，下一窗口重新累计。
    *capture_failures = 0;
    Ok(None)
}
