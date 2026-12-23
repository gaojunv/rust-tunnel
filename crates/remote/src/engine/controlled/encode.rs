use super::*;

/// 编码侧读数的上报间隔（见 [`EncodeStatsWindow`]）。
pub(super) const STATS_INTERVAL: Duration = Duration::from_secs(1);

/// 交给编码任务的一帧。
///
/// `display`/`rates`/`force_keyframe`/`force_encode` 由会话循环带上：编码任务据此判断是否
/// 需要**重建**编码器（只有几何变化才重建）、是否强制关键帧（首帧、切显示器、切档位、
/// `RequestKeyframe`、降分辨率）以及是否只需**真正编码一次**（补丁模式的基准/退出帧，P 帧即可）。
/// **码率/帧率不触发重建**——它们在编码任务里在线重配置（见 [`encode_loop`]）。
pub(super) struct EncodeJob {
    /// 来源显示器编号。
    pub(super) display: u32,
    /// 当前**生效**编码参数（≤ 档位上限）；P 帧用它。
    pub(super) rates: EncodeRates,
    /// 关键帧（IDR）该用的目标码率（kbps）：AIMD 值，**不受内容面积上限钳制**
    /// （见 [`RateController::keyframe_bitrate_kbps`]）。
    ///
    /// 关键帧要编码整幅画面，面积上限那套「小改动用小预算」的逻辑会把它压到 1.2 Mbps
    /// （1080p 只剩几 KB），整屏文本直接糊掉；而静态画面没有残差，糊掉的
    /// 参考帧**永远不会自行恢复**。必须把这条与 P 帧的预算分开。
    pub(super) keyframe_bitrate_kbps: u32,
    /// 本帧必须是 IDR（首帧/切显示器/切档位/`RequestKeyframe`/降分辨率/编码器重建）。
    pub(super) force_keyframe: bool,
    /// 本帧必须真正编码一次（即使与上一帧相同），但**不要求** IDR。
    /// 补丁模式的基准帧用这个：参考链没断时插 IDR 只是一个带宽尖峰。
    pub(super) force_encode: bool,
    /// 本帧的采集耗时（微秒），只进统计、不参与控制决策。
    pub(super) capture_us: u64,
    /// 诊断：采集派发（tick）→ 采集任务真正开始的等待（微秒）；未测量时 `None`。
    /// **只进延迟日志**（见 [`crate::latency`]），不参与控制决策。
    pub(super) capture_wait_us: Option<u64>,
    /// 本帧采集完成的时刻（本端单调时钟，微秒），原样写进 `VideoPacket.capture_ts_us`。
    pub(super) capture_ts_us: u64,
    /// 诊断：本帧是「输入注入之后的第一拍采集」时，注入到采集完成的耗时（微秒）；
    /// 否则 `None`。**只进延迟日志**（见 [`crate::latency`]），不参与控制决策。
    pub(super) input_to_capture_us: Option<u64>,
    /// 诊断：本帧是第一帧变化面积 ≥ [`INPUT_CHANGE_PERMILLE`] 的采集时，
    /// 最近一次输入注入到本帧采集完成的耗时（微秒）；否则 `None`。
    pub(super) input_to_change_us: Option<u64>,
    /// 原始帧。
    pub(super) frame: RawFrame,
}

/// 编码任务每秒写给会话循环的**完整快照**（C2/C3/C5 与遥测的唯一来源）。
///
/// `SessionStats::Encode` 只带一部分读数（且是进程内通道）；主循环组装 `HostStats` 还需要
/// 出站队列深度、编码器重建/强制 IDR 次数、编码器平台信息。这些只在编码任务里，故每秒经
/// 这个共享槽交出去一次。**不进线上结构**，只是进程内传递。
#[derive(Debug, Clone, Default)]
pub(super) struct EncodeSnapshot {
    /// 最近一秒平均单帧编码耗时（毫秒）。
    pub(super) encode_ms: u32,
    /// 最近一秒平均单帧采集耗时（微秒）。
    pub(super) capture_us: u32,
    /// 最近一秒实测编码帧率。
    pub(super) fps: u32,
    /// 当前生效目标码率（kbps）。
    pub(super) bitrate_kbps: u32,
    /// 最近一秒实测出码速率（kbps）。
    pub(super) sent_kbps: u32,
    /// 最近一秒因无变化跳过的帧数。
    pub(super) skipped: u32,
    /// 最近一秒关键帧数。
    pub(super) keyframes: u32,
    /// 最近一秒关键帧出码码率（kbps）。
    pub(super) idr_kbps: u32,
    /// 最近一秒关键帧出码字节数。
    pub(super) idr_bytes: u64,
    /// 最近一秒普通帧出码码率（kbps）。
    pub(super) p_kbps: u32,
    /// 最近一秒平均变化面积（千分比）。
    pub(super) changed_permille: u32,
    /// 最近一秒编码器重建次数。
    pub(super) encoder_rebuilds: u32,
    /// 最近一秒因 `idr` 产出的关键帧数。
    pub(super) forced_idrs: u32,
    /// 最近一秒因出站队列满而跳过的帧数。
    pub(super) out_queue_skips: u32,
    /// 采样时刻的出站画面队列深度（帧）。
    pub(super) out_queue_depth: u32,
    /// 当前编码尺寸（宽, 高）。
    pub(super) encode_dims: Option<(u32, u32)>,
    /// 当前编码器的平台信息（后端/名称/适配器/零拷贝）。
    pub(super) encoder_info: EncoderInfo,
    /// 当前编码器是否启用帧内渐进刷新（GDR）：为真时主循环跳过 10 s 周期兜底 IDR。
    pub(super) intra_refresh_active: bool,
}

/// 编码侧读数累加器：按 [`STATS_INTERVAL`] 汇总一次，经进程内 [`SessionStatsReporter`] 送到 UI。
///
/// **不进热路径的锁**：只在编码任务里累加几个整数，到点发一条无界通道消息（接收端缺席即丢弃）
/// 并往共享槽写一份完整快照（`std::sync::Mutex`，每秒一次）。
pub(super) struct EncodeStatsWindow {
    /// 本窗口起点。
    pub(super) start: Instant,
    /// 本窗口编码成功的帧数。
    pub(super) frames: u32,
    /// 本窗口出码字节数。
    pub(super) bytes: u64,
    /// 本窗口编码耗时合计（毫秒）。
    pub(super) encode_ms: u64,
    /// 本窗口采集耗时合计（微秒，与被编码的帧一起计）。
    pub(super) capture_us: u64,
    /// 本窗口因「无变化」被跳过的帧数（不含背压/去重之外的其它丢弃）。
    pub(super) skipped: u32,
    /// 本窗口内的**关键帧**数（`VideoPacket.keyframe` 为真）。
    pub(super) keyframes: u32,
    /// 本窗口内关键帧的出码字节数（用于把「关键帧码率」与「普通帧码率」拆开）。
    pub(super) idr_bytes: u64,
    /// 本窗口内普通帧的出码字节数。
    pub(super) p_bytes: u64,
    /// 本窗口内各编码帧的 `changed_permille` 累加（用于算窗口平均变化面积）。
    pub(super) changed_permille_sum: u64,
    /// 本窗口编码器重建次数（C3）。
    pub(super) encoder_rebuilds: u32,
    /// 本窗口因 `idr` 真正产出的关键帧数（C3）。
    pub(super) forced_idrs: u32,
    /// 本窗口因出站队列满而跳过编码的次数（C2 背压）。
    pub(super) out_queue_skips: u32,
    /// 最近一次采样到的出站队列深度（C2；瞬时量，不是窗口累计）。
    pub(super) out_queue_depth: u32,
    /// 最近一次采样到的编码尺寸（几何；主循环据此填 `HostStats.encode_width/height`）。
    pub(super) encode_dims: Option<(u32, u32)>,
    /// 当前编码器是否启用帧内渐进刷新（GDR）。
    pub(super) intra_refresh_active: bool,
    /// 当前编码器的平台信息（只在创建成功时更新）。
    pub(super) encoder_info: EncoderInfo,
}

impl EncodeStatsWindow {
    pub(super) fn new() -> Self {
        Self {
            start: Instant::now(),
            frames: 0,
            bytes: 0,
            encode_ms: 0,
            capture_us: 0,
            skipped: 0,
            keyframes: 0,
            idr_bytes: 0,
            p_bytes: 0,
            changed_permille_sum: 0,
            encoder_rebuilds: 0,
            forced_idrs: 0,
            out_queue_skips: 0,
            out_queue_depth: 0,
            encode_dims: None,
            intra_refresh_active: false,
            encoder_info: EncoderInfo::default(),
        }
    }

    /// 记一帧的产出与耗时（采集 + 编码），并按下「关键帧 / 普通帧」拆解字节。
    pub(super) fn record(
        &mut self,
        bytes: usize,
        encode_ms: u64,
        capture_us: u64,
        keyframe: bool,
        changed_permille: u16,
    ) {
        self.frames = self.frames.saturating_add(1);
        let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
        self.bytes = self.bytes.saturating_add(bytes);
        if keyframe {
            self.keyframes = self.keyframes.saturating_add(1);
            self.idr_bytes = self.idr_bytes.saturating_add(bytes);
        } else {
            self.p_bytes = self.p_bytes.saturating_add(bytes);
        }
        self.changed_permille_sum = self
            .changed_permille_sum
            .saturating_add(u64::from(changed_permille));
        self.encode_ms = self.encode_ms.saturating_add(encode_ms);
        self.capture_us = self.capture_us.saturating_add(capture_us);
    }

    /// 记一帧因「采集层判定无变化」而被跳过。
    pub(super) fn record_skip(&mut self) {
        self.skipped = self.skipped.saturating_add(1);
    }

    /// 到点则上报一次并重置窗口。`bitrate_kbps` 是**当前生效的目标码率**（闭环值，非实测出码率）。
    /// 实测出码速率只进 [`EncodeSnapshot`]（编码侧口径）；QoS 的投递率用 [`ScreenSendMeter`]。
    ///
    /// **重置之前**先把完整快照写进共享槽（`snapshot`）：会话主循环在同一拍（心跳 tick）读它组
    /// 装 `HostStats`。两者都在 ~1s 节拍上，读写顺序不影响正确性——最坏只是多显示/少显示一拍。
    pub(super) fn maybe_report(
        &mut self,
        stats: &SessionStatsReporter,
        bitrate_kbps: u32,
        snapshot: &std::sync::Mutex<Option<EncodeSnapshot>>,
    ) {
        let elapsed = self.start.elapsed();
        if elapsed < STATS_INTERVAL {
            return;
        }
        // 实测出码速率：窗口字节数 / 窗口时长。先算再重置窗口。
        // 它只进 `EncodeSnapshot`（角标「实际码率」是编码侧口径）；QoS 的投递率改用
        // [`ScreenSendMeter`]——那里含补丁字节且不受补丁模式冻结影响。
        let sent_kbps_value = kbps_from_bytes(self.bytes, elapsed);
        let secs = elapsed.as_secs_f64().max(f64::EPSILON);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "帧率为有界非负值，取整后落在 u32 内"
        )]
        let fps = (f64::from(self.frames) / secs).round() as u32;
        let encode_ms = if self.frames == 0 {
            0
        } else {
            u32::try_from(self.encode_ms / u64::from(self.frames)).unwrap_or(u32::MAX)
        };
        let capture_us = if self.frames == 0 {
            0
        } else {
            u32::try_from(self.capture_us / u64::from(self.frames)).unwrap_or(u32::MAX)
        };
        // 出码拆解：关键帧与普通帧分开算码率。单位换算是整数：kbps = bytes × 8 / 毫秒
        // （`bytes × 8 / (secs × 1000) × 1000`），避免浮点在 pedantic 下的 cast 告警。
        let idr_kbps = kbps_from_bytes(self.idr_bytes, elapsed);
        let p_kbps = kbps_from_bytes(self.p_bytes, elapsed);
        let changed_permille = if self.frames == 0 {
            0
        } else {
            u32::try_from(self.changed_permille_sum / u64::from(self.frames)).unwrap_or(u32::MAX)
        };
        stats.report(SessionStats::Encode {
            encode_ms,
            capture_us,
            fps,
            bitrate_kbps,
            skipped: self.skipped,
            keyframes: self.keyframes,
            idr_kbps,
            idr_bytes: self.idr_bytes,
            p_kbps,
            changed_permille,
        });
        // 完整快照（含只有编码任务知道的字段）：写进共享槽供主循环组装 `HostStats`。
        if let Ok(mut slot) = snapshot.lock() {
            *slot = Some(EncodeSnapshot {
                encode_ms,
                capture_us,
                fps,
                bitrate_kbps,
                sent_kbps: sent_kbps_value,
                skipped: self.skipped,
                keyframes: self.keyframes,
                idr_kbps,
                idr_bytes: self.idr_bytes,
                p_kbps,
                changed_permille,
                encoder_rebuilds: self.encoder_rebuilds,
                forced_idrs: self.forced_idrs,
                out_queue_skips: self.out_queue_skips,
                out_queue_depth: self.out_queue_depth,
                encode_dims: self.encode_dims,
                encoder_info: self.encoder_info.clone(),
                intra_refresh_active: self.intra_refresh_active,
            });
        }
        self.start = Instant::now();
        self.frames = 0;
        self.bytes = 0;
        self.encode_ms = 0;
        self.capture_us = 0;
        self.skipped = 0;
        self.keyframes = 0;
        self.idr_bytes = 0;
        self.p_bytes = 0;
        self.changed_permille_sum = 0;
        self.encoder_rebuilds = 0;
        self.forced_idrs = 0;
        self.out_queue_skips = 0;
    }
}

/// 把窗口内的字节数换算成 kbps（整数运算，按窗口实际时长归一）。
pub(super) fn kbps_from_bytes(bytes: u64, elapsed: Duration) -> u32 {
    let millis = u64::try_from(elapsed.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    u32::try_from(bytes.saturating_mul(8) / millis).unwrap_or(u32::MAX)
}

/// 窗口内**实测帧率**（帧/秒）：`帧数差 × 1000 / 窗口毫秒`（与 [`kbps_from_bytes`] 同口径）。
///
/// 这是 QoS 解码占用率用的「实际吞吐」：与设定档上限无关（见 [`crate::qos::Feedback::fps`]）。
pub(super) fn window_fps(prev_frames: u64, now_frames: u64, elapsed: Duration) -> u32 {
    let millis = u64::try_from(elapsed.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    u32::try_from(now_frames.saturating_sub(prev_frames).saturating_mul(1000) / millis)
        .unwrap_or(u32::MAX)
}

/// `CodecId` → `u8`（**进程内**约定：0=Vp9、1=H264、2=H265）。
///
/// 编码任务把运行时回退后的 codec 写进 `Arc<AtomicU8>`，主循环据此切换采集/补丁/宽度。
/// 它**不上线**：线上 codec 仍由 [`SessionMessage::CodecSelect`] 承载。
pub(super) const fn codec_to_u8(codec: CodecId) -> u8 {
    match codec {
        CodecId::Vp9 => 0,
        CodecId::H264 => 1,
        CodecId::H265 => 2,
    }
}

/// [`codec_to_u8`] 的逆运算；未知值按兜底 codec（VP9）处理。
pub(super) const fn codec_from_u8(value: u8) -> CodecId {
    match value {
        1 => CodecId::H264,
        2 => CodecId::H265,
        _ => CodecId::Vp9,
    }
}

/// 运行时 codec 回退链 `H265 → H264 → Vp9`（纯逻辑，便于单测）。
///
/// 协商到 HEVC 4:4:4 时 `H265` 这一级用 [`H265444EncoderFactory`] 创建 4:4:4 编码器；创建失败
/// 同样沿本链回退（回到普通 H.264/VP9）。**只**在 `encoder_factory.create(...)` 失败时使用——普通编码/在线重配置错误仍走既有的
/// 「丢弃编码器、下一帧重建」路径，避免一次瞬时 GPU 故障就永久降级。每一级最多消费一次：
/// 回退后的编码器再次创建失败时继续往下一级走，但不会回到已经失败过的级别，也不会无限循环。
pub(super) struct EncodeFallback {
    /// H.265 创建失败时接手的 H.264 工厂。
    ///
    /// 仅当协商选中 H.265 **且**控制器声明 `offer.h264` **且**本端确实注入了 H.264 工厂时才为
    /// `Some`；否则 H.265 失败直接落 VP9。
    pub(super) h264: Option<Arc<dyn VideoEncoderFactory>>,
    /// 最终兜底的 VP9 工厂（生产恒为内置 [`vp9_encoder_factory`]；测试可注入假的以锁定
    /// 「VP9 创建也失败时不再循环」）。
    pub(super) vp9: Arc<dyn VideoEncoderFactory>,
    /// VP9 是否已经尝试过（最终一级，只消费一次）。
    pub(super) vp9_attempted: bool,
    /// 当前 codec（[`codec_to_u8`]）：编码任务写、主循环读。只在**回退**时更新。
    pub(super) codec_state: Arc<AtomicU8>,
}

impl EncodeFallback {
    /// 给定当前 codec，返回下一级要切换到的 `(codec, 工厂)`；没有可回退的级别时返回 `None`。
    #[allow(
        clippy::should_implement_trait,
        reason = "签名带 current 参数，不是 Iterator::next 的语义"
    )]
    pub(super) fn next(
        &mut self,
        current: CodecId,
    ) -> Option<(CodecId, Arc<dyn VideoEncoderFactory>)> {
        match current {
            CodecId::H265 => match self.h264.take() {
                Some(factory) => Some((CodecId::H264, factory)),
                None => self.take_vp9(),
            },
            CodecId::H264 => self.take_vp9(),
            CodecId::Vp9 => None,
        }
    }

    /// VP9 的最终一级（只成功返回一次）。
    pub(super) fn take_vp9(&mut self) -> Option<(CodecId, Arc<dyn VideoEncoderFactory>)> {
        if self.vp9_attempted {
            return None;
        }
        self.vp9_attempted = true;
        Some((CodecId::Vp9, Arc::clone(&self.vp9)))
    }
}

/// 静止保活的自适应退避：按「距上次活动多久」给出当前生效的保活补编间隔（纯函数）。
///
/// - `idle <= IDLE_BACKOFF_AFTER`（1.5 s）：原样返回 `base`（生产中即 66 ms）；
/// - 超过阈值后每过 [`IDLE_BACKOFF_STEP`]（250 ms）翻一倍并封顶到 `max`：
///   66 → 132 → 264 → 528 → 1000 ms（`base = 66 ms`、`max = 1 s` 时约 1.75 / 2.0 / 2.25 /
///   2.5 s 各升一档，之后停在 1 s）；
/// - `base == Duration::ZERO`（测试锁「每拍都补编」）或 `max <= base`：不参与退避，返回 `base`。
///
/// `idle` 由调用方用**单调时钟**（`tokio::time::Instant`）算；它量的必须是「距上次**活动**」
/// （真实变化 / 必须编码的帧 / 输入），不能是「距上次编码」——保活补编本身也是编码，用它
/// 计时会每拍清零、永远进不了退避。上限必须显著小于控制器 3 s 无帧看门狗
/// （见 [`IDLE_UNCHANGED_RESEND_MAX`]）。
pub(super) fn effective_resend_interval(base: Duration, max: Duration, idle: Duration) -> Duration {
    if base.is_zero() || max <= base || idle <= IDLE_BACKOFF_AFTER {
        return base;
    }
    let over = idle.saturating_sub(IDLE_BACKOFF_AFTER);
    let steps = over.as_nanos() / IDLE_BACKOFF_STEP.as_nanos().max(1);
    // 上限封顶后循环必然提前退出；把步数收进 u32 以兼容任意长的静止（含虚拟时间）。
    let steps = u32::try_from(steps).unwrap_or(u32::MAX);
    let mut interval = base;
    for _ in 0..steps {
        if interval >= max {
            break;
        }
        interval = interval.saturating_mul(2).min(max);
    }
    interval
}

/// deferred 流水模式单次收集的等待上限（NVENC 正常毫秒级出帧；超时只表示「还没好」，
/// 帧仍留在编码器里，不丢帧）。
pub(super) const DEFERRED_COLLECT_TIMEOUT: Duration = Duration::from_millis(200);
/// `CollectPlan::All` 排空时的最大收集轮数（防御性上限，正常 1–3 轮）。
pub(super) const DEFERRED_FLUSH_MAX_ROUNDS: usize = 16;
/// `CollectPlan::One` 之后非阻塞补收的最大轮数（把已就绪输出顺手取走，不额外等待）。
pub(super) const DEFERRED_TOPOFF_MAX_ROUNDS: usize = 4;
/// 编码任务正常退出（任务队列关闭且会话未取消）时，收尾 flush 的总体时限。
pub(super) const DEFERRED_EXIT_FLUSH_TIMEOUT: Duration = Duration::from_millis(500);

/// 编码任务等待 `rt-encode` 回执的看门狗时限（见 [`encode_loop`]）。
///
/// 正常一帧「提交 → 回执」的耗时远小于它：NVENC/MFT 同步编码典型 5–20 ms（真机 p99 < 30 ms，
/// 驱动偶发慢帧簇也 ≤ 236 ms）；deferred 一次工作最多等一轮 `DEFERRED_COLLECT_TIMEOUT`
/// （200 ms）；创建编码器/在线重配置同样在百毫秒级。而控制器 3 s 无帧就判定冻结并打
/// `RequestKeyframe`、冻结看门狗 10 s 才断会话要求重连：3 s 既给足驱动瞬时阻塞的余量，
/// 又能在会话被判定冻结前截住挂死的编码线程——重启线程后由下一帧带 `create` 重建编码器
/// 并强制 IDR，会话无需重连即可恢复出帧。
pub(super) const ENCODE_REPLY_TIMEOUT: Duration = Duration::from_secs(3);

/// 推送模式下编码线程等待单个输出就绪时传给 `deferred_collect` 的阻塞上限。
///
/// **不是延迟预算**：正常输出 8–15 ms 内由 NVENC 完成事件唤醒；这里只是防止驱动挂死后
/// 线程永久阻塞（编码任务另有 [`ENCODE_REPLY_TIMEOUT`] 看门狗）。
pub(super) const PUSH_COLLECT_TIMEOUT: Duration = Duration::from_millis(500);

/// 推送模式下允许同时在飞（已提交未发出）的最大帧数：超过就在编码前跳过本轮可选帧，
/// 防止采集/提交快于编码时在事件通道里堆积延迟。
pub(super) const PUSH_MAX_IN_FLIGHT: usize = 2;

/// 解析排障开关的取值：`Some("0")` / `Some("false")`（不分大小写）关闭 deferred 流水，
/// 未设置或其它取值保持启用。
pub(super) fn deferred_env_value_enabled(value: Option<&str>) -> bool {
    match value {
        Some(value) => value != "0" && !value.eq_ignore_ascii_case("false"),
        None => true,
    }
}

/// 排障开关：`RUST_TUNNEL_DEFERRED_ENCODE=0`（或 `false`）强制关闭 deferred 流水，
/// 让支持两段式的编码器也走同步 [`VideoEncoderApi::encode_frame`]。进程内只读一次。
pub(super) fn deferred_encode_env_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        deferred_env_value_enabled(std::env::var("RUST_TUNNEL_DEFERRED_ENCODE").ok().as_deref())
    })
}

/// 一帧已提交（或同步编码）帧的**元数据**。
///
/// deferred 模式下输出按提交顺序延迟返回（第 N 帧提交后，本轮取回的是第 N-1 帧的输出），
/// 因此每帧的 `capture_ts_us`、时间统计、`VIDEO_FLAG_CONFIG`/关键帧语义、补丁基准帧标记
/// （`forced_encode`）、`base_frame_sent` 通知与 IDR 在途守卫都必须跟着**元数据**走，并在
/// 输出就绪时按 FIFO 配对——绝不能拿当前采集帧的元数据去发上一帧的输出（会错位一帧）。
pub(super) struct FrameMeta {
    pub(super) display: u32,
    pub(super) codec: CodecId,
    pub(super) width: u32,
    pub(super) height: u32,
    /// 本帧是否触发了几何/配置变化（输出包带 `VIDEO_FLAG_CONFIG`）。
    pub(super) geometry_changed: bool,
    pub(super) capture_ts_us: u64,
    pub(super) capture_us: u64,
    pub(super) capture_wait_us: Option<u64>,
    pub(super) input_to_capture_us: Option<u64>,
    pub(super) input_to_change_us: Option<u64>,
    pub(super) changed_permille: u16,
    pub(super) enc_q_us: u64,
    /// 本帧提交时是否要求 IDR（用于 `forced_idrs` 统计与空包时重新保留请求）。
    pub(super) idr: bool,
    /// 本帧是否带「必须真正编码一次」的请求（补丁基准/退出帧）。
    pub(super) forced_encode: bool,
    /// 提交（开始编码）的时刻：输出就绪时据此算编码耗时并写延迟窗口。
    pub(super) submitted_at: Instant,
    /// 推送模式票据（提交时由编码任务分配，输出事件据此校验 FIFO 配对；非推送模式为 0）。
    pub(super) ticket: u64,
    /// 已承诺 IDR 的在途守卫：输出真正的非空关键帧交给画面队列时 `handoff`，否则随元数据
    /// 丢弃/空包自动销账。
    pub(super) idr_in_flight: Option<IdrInFlight>,
}

impl FrameMeta {
    /// 没有输出（空包）时把本帧携带的请求原样留给后续帧（与同步路径空包语义一致）。
    pub(super) fn rearm_requests(&self, pending_keyframe: &mut bool, pending_encode: &mut bool) {
        *pending_keyframe |= self.idr;
        *pending_encode |= self.forced_encode && !self.idr;
    }
}

/// 输出路径的借用视图：把「编码结果 → `VideoPacket`」这一段共享状态打包，同步与 deferred
/// 两条路径共用同一份实现，保证序号、统计、出码扣账、基准帧信号与延迟日志口径一致。
pub(super) struct EmitState<'a> {
    pub(super) out: &'a mpsc::Sender<SessionFrame>,
    pub(super) cancel: &'a CancellationToken,
    pub(super) window: &'a mut EncodeStatsWindow,
    pub(super) seq: &'a mut u64,
    pub(super) last_keyframe_us: &'a Arc<AtomicU64>,
    pub(super) encode_budget: &'a Arc<EncodeBudget>,
    pub(super) send_meter: &'a Arc<ScreenSendMeter>,
    pub(super) base_frame_sent: &'a Arc<AtomicBool>,
    pub(super) latency_window: &'a Arc<std::sync::Mutex<LatencyWindow>>,
    pub(super) pending_keyframe: &'a mut bool,
    pub(super) pending_encode: &'a mut bool,
}

impl EmitState<'_> {
    /// 处理一帧配好元数据的输出：空包保留请求不发送；非空包按元数据构造 `VideoPacket`。
    ///
    /// 返回 `false` = 会话收尾（取消或写任务已退出），调用方应结束编码任务。
    pub(super) async fn handle(
        &mut self,
        mut meta: FrameMeta,
        packet: EncodedVideo,
        encode_us_override: Option<u64>,
    ) -> bool {
        let encode_micros = encode_us_override.unwrap_or_else(|| {
            u64::try_from(meta.submitted_at.elapsed().as_micros()).unwrap_or(u64::MAX)
        });
        let encode_ms = encode_micros / 1000;
        if latency::enabled() {
            latency::record(self.latency_window, Stage::Encode, encode_micros);
        }
        if packet.is_empty() {
            // 编码器还在缓冲（MFT lookahead / 复用后首包延迟）：空包**没有兑现**
            // 关键帧/强制编码请求，必须原样留给下一帧。旧实现在这里就清掉
            // `pending_keyframe`，复用编码器重连时首张 IDR 若撞上空包便永远丢失，
            // 新控制器一直停在 `awaiting_keyframe`——画面保持上一场最后一帧且冻结，
            // 只有输入通道仍工作。
            meta.rearm_requests(self.pending_keyframe, self.pending_encode);
            return true;
        }
        *self.seq = self.seq.wrapping_add(1);
        let seq = *self.seq;
        let keyframe = packet.keyframe;
        if meta.idr && !keyframe {
            // 编码器没按要求产出关键帧（复用编码器 / 异步适配器可能先吐一张 P 帧或空
            // 参考帧）：包虽非空，但强制 IDR 的请求**没有兑现**。若不保留请求，后续
            // 编码按「已兑现」继续出 P 帧，控制器停在 `awaiting_keyframe` 丢光它们——
            // 画面冻结在上一帧而输入仍工作。把请求留给下一帧继续强制，直到真的出 IDR。
            *self.pending_keyframe = true;
        }
        if keyframe {
            // 周期 IDR 兜底的水位（主循环读）。必须按**实际编码结果**写：`idr` 为真的
            // 那一拍可能被背压出口跳过，只有 packet 真的是关键帧才算数。
            self.last_keyframe_us
                .store(crate::clock::now_us(), Ordering::Relaxed);
        }
        if meta.idr && keyframe {
            // C3：因 `idr`（首帧/切显示器/切档位/关键帧请求/几何变化/降分辨率）而
            // 真正产出的 IDR。`idr` 为真的那一拍可能被上面的背压出口跳过，
            // 所以必须以 packet 实际是不是关键帧为准。
            self.window.forced_idrs = self.window.forced_idrs.saturating_add(1);
        }
        let payload_bytes = packet.data.len();
        // 出码扣账：只对**可选帧**（非关键帧）计费。关键帧是参考链恢复的硬需求、本来就不受
        // `admit` 约束，把它记进令牌桶只会让一张 1 MB 的首帧 IDR 把桶打成深欠账，随后白白
        // 跳过十几张 P 帧（4K 冷启动实测冻结 0.5 s）；真正要做的是让 P 帧按预算被 QP 压小。
        if !keyframe {
            self.encode_budget
                .charge(payload_bytes, std::time::Instant::now());
        }
        self.window.record(
            payload_bytes,
            encode_ms,
            meta.capture_us,
            keyframe,
            meta.changed_permille,
        );
        let mut flags = 0u8;
        if meta.geometry_changed {
            flags |= VIDEO_FLAG_CONFIG;
        }
        if keyframe {
            flags |= VIDEO_FLAG_KEYFRAME;
        }
        let msg = SessionMessage::VideoPacket {
            display: meta.display,
            seq,
            codec: meta.codec,
            flags,
            width: meta.width,
            height: meta.height,
            data: packet.data,
            capture_ts_us: meta.capture_ts_us,
        };
        let out_started = Instant::now();
        if !send_video(self.out, self.cancel, msg).await {
            return false;
        }
        // 真的产出了关键帧并交给画面队列：销账交给写任务（它在**写完**时置
        // 「刚写出」时间戳）。编码器没照做（`keyframe == false`）时 `idr_in_flight`
        // 保持 armed，由 `Drop` 在本轮结束时销账。
        if keyframe {
            if let Some(guard) = meta.idr_in_flight.take() {
                guard.handoff();
            }
        }
        let out_q_us = u64::try_from(out_started.elapsed().as_micros()).unwrap_or(u64::MAX);
        if latency::enabled() {
            latency::record(self.latency_window, Stage::OutQueue, out_q_us);
            // 逐帧明细：`frame_logs()`（=2）下每帧一行；`Summary`（=1）下只打慢帧。
            // 总耗时是**采集派发到进队列**这一段，不含写任务与网络（那两段由
            // `controlled_wire` 与控制器侧的 `controller` 行给出）。
            let total_us = meta
                .capture_wait_us
                .unwrap_or(0)
                .saturating_add(meta.capture_us)
                .saturating_add(meta.enc_q_us)
                .saturating_add(encode_micros)
                .saturating_add(out_q_us);
            if latency::frame_logs() || total_us > latency::slow_threshold_us() {
                info!(
                    target: "latency",
                    "controlled seq={} idr={} bytes={} changed_permille={} cap_wait_us={:?} cap_us={} enc_q_us={} enc_us={} out_q_us={} input_to_cap_us={:?} input_to_change_us={:?}",
                    seq,
                    keyframe,
                    payload_bytes,
                    meta.changed_permille,
                    meta.capture_wait_us,
                    meta.capture_us,
                    meta.enc_q_us,
                    encode_micros,
                    out_q_us,
                    meta.input_to_capture_us,
                    meta.input_to_change_us
                );
            }
        }
        // 真正进入画面队列之后才计入出码（QoS 投递率口径，见 [`ScreenSendMeter`]）。
        // 被背压挡下/取消的帧没有交付，绝不能计入。帧数同口径（实测吞吐）。
        self.send_meter
            .add_bytes(u64::try_from(payload_bytes).unwrap_or(u64::MAX));
        self.send_meter.add_frame();
        if keyframe || meta.forced_encode {
            // 通知会话循环：这块**全帧基准**已经进入出站队列。补丁走同一条 FIFO 队列，
            // 因此之后的 `RegionUpdate` 必然排在它后面（顺序不变量，见模块文档）。
            //
            // 基准帧是 **P 帧**（补丁不碰参考链），所以不能只看 `keyframe`：
            // `forced_encode` 就是会话循环为「补丁模式基准帧」打的标记（含被背压跳过、
            // 在后续帧上补发的那个请求——没有它，重试成功也不会置位，进入只能等超时）。
            // 退出补丁模式的那一帧也带它，此时没有人在等这个信号，置位无副作用。
            self.base_frame_sent.store(true, Ordering::Relaxed);
        }
        true
    }
}

/// deferred 流水模式下 `rt-encode` 一次工作要收集多少输出。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CollectPlan {
    /// 只提交，不主动等待输出（流水首帧：留给下一帧的提交与它重叠）。
    None,
    /// 取回更早提交的最老一帧（若有），再非阻塞补收已就绪的输出。
    One,
    /// 排空全部已提交输出（收尾 / 尾帧 / 重建与重配置前）。
    All,
}

/// deferred 排空/收尾一步的结果。
pub(super) enum FlushOutcome {
    /// 已排空（或本来就没有挂起帧）。
    Drained,
    /// 会话收尾（取消或写任务已退出）：调用方应结束编码任务。
    Stop,
    /// 编码线程报错/无响应/模式不符：编码器已被丢弃，挂起帧输出丢失（请求已保留）。
    Failed,
}

/// 把所有挂起帧元数据当作「没有输出」销账：只保留它们的关键帧/强制编码请求。
pub(super) fn abandon_pending_metas(
    pending_metas: &mut VecDeque<FrameMeta>,
    pending_keyframe: &mut bool,
    pending_encode: &mut bool,
) {
    for meta in pending_metas.drain(..) {
        meta.rearm_requests(pending_keyframe, pending_encode);
    }
}

/// 等待 `rt-encode` 回执的结果（见 [`wait_encode_reply`]）。
pub(super) enum EncodeWait {
    /// 收到回执。
    Reply(EncodeReply),
    /// 编码线程未回执就丢弃了回执通道（panic/退出）。
    Closed(tokio::sync::oneshot::error::RecvError),
    /// 超过看门狗时限（线程疑似挂死在驱动调用里），携带本次时限。
    TimedOut(Duration),
}

/// 等待一项 [`EncodeWork`] 的 [`EncodeReply`]；`limit == Some` 时启用回执看门狗。
///
/// 生产路径恒传 `Some`（[`ENCODE_REPLY_TIMEOUT`]）：线程挂死时不能永久等待。只有
/// `start_paused` 的虚拟时钟单测传 `None`——该用例约定不注册任何定时器（否则 tokio 会在
/// 等待真实编码线程回执期间把虚拟时间自动推进到超时点，破坏确定性的时间断言）。
pub(super) async fn wait_encode_reply(
    reply_rx: tokio::sync::oneshot::Receiver<EncodeReply>,
    limit: Option<Duration>,
) -> EncodeWait {
    let Some(limit) = limit else {
        return match reply_rx.await {
            Ok(reply) => EncodeWait::Reply(reply),
            Err(err) => EncodeWait::Closed(err),
        };
    };
    match tokio::time::timeout(limit, reply_rx).await {
        Ok(Ok(reply)) => EncodeWait::Reply(reply),
        Ok(Err(err)) => EncodeWait::Closed(err),
        Err(_) => EncodeWait::TimedOut(limit),
    }
}

/// deferred 排空：让 `rt-encode` 收集全部已提交输出，并按 FIFO 与 `pending_metas` 配对发送。
///
/// 用于：循环退出收尾、去重跳过的尾帧排空、重建编码器 / 在线重配置之前。
/// 排空失败（编码线程报错/无响应/超时）时挂起元数据在内部销账并保留请求，返回
/// [`FlushOutcome::Failed`]；超时/回执丢失还会重启编码线程。
#[expect(
    clippy::too_many_arguments,
    reason = "排空一步要同时操作编码线程句柄、画面队列与编码循环的全部输出状态；打包成临时结构体反而要来回搬借用"
)]
pub(super) async fn flush_deferred(
    worker: &mut EncodeWorker,
    encode_reply_timeout: Option<Duration>,
    out: &mpsc::Sender<SessionFrame>,
    cancel: &CancellationToken,
    pending_metas: &mut VecDeque<FrameMeta>,
    window: &mut EncodeStatsWindow,
    seq: &mut u64,
    last_keyframe_us: &Arc<AtomicU64>,
    encode_budget: &Arc<EncodeBudget>,
    send_meter: &Arc<ScreenSendMeter>,
    base_frame_sent: &Arc<AtomicBool>,
    latency_window: &Arc<std::sync::Mutex<LatencyWindow>>,
    pending_keyframe: &mut bool,
    pending_encode: &mut bool,
    rates: EncodeRates,
) -> FlushOutcome {
    if pending_metas.is_empty() {
        return FlushOutcome::Drained;
    }
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    let work = EncodeWork {
        create: None,
        rates,
        frame: None,
        idr: false,
        collect: CollectPlan::All,
        reply: reply_tx,
    };
    if !worker.send(work) {
        warn!("编码线程已退出，结束编码任务");
        return FlushOutcome::Stop;
    }
    // 看门狗：排空同样可能撞上挂死在驱动调用里的编码线程（见 [`ENCODE_REPLY_TIMEOUT`]），
    // 无超时会永久停住编码任务。超时/回执丢失一律放弃挂起帧（保留请求）并重启编码线程。
    let reply = match wait_encode_reply(reply_rx, encode_reply_timeout).await {
        EncodeWait::Reply(reply) => reply,
        EncodeWait::Closed(err) => {
            warn!(error = %err, "deferred 排空时编码工作线程无响应，放弃挂起帧并重启编码线程");
            abandon_pending_metas(pending_metas, pending_keyframe, pending_encode);
            if !worker.restart() {
                return FlushOutcome::Stop;
            }
            return FlushOutcome::Failed;
        }
        EncodeWait::TimedOut(limit) => {
            warn!(
                timeout = ?limit,
                pending = pending_metas.len(),
                "deferred 排空超过看门狗时限未收到编码回执，放弃挂起帧并重启编码线程"
            );
            abandon_pending_metas(pending_metas, pending_keyframe, pending_encode);
            if !worker.restart() {
                return FlushOutcome::Stop;
            }
            return FlushOutcome::Failed;
        }
    };
    if let Some(err) = reply.error {
        warn!(error = %err, "deferred 排空失败，重建编码器");
        abandon_pending_metas(pending_metas, pending_keyframe, pending_encode);
        return FlushOutcome::Failed;
    }
    if !reply.deferred {
        warn!("deferred 排空时编码器已不在流水模式，按失败处理");
        abandon_pending_metas(pending_metas, pending_keyframe, pending_encode);
        return FlushOutcome::Failed;
    }
    for packet in reply.outputs {
        let Some(meta) = pending_metas.pop_front() else {
            warn!("deferred 排空收到多余输出，丢弃");
            break;
        };
        let mut emit = EmitState {
            out,
            cancel,
            window,
            seq,
            last_keyframe_us,
            encode_budget,
            send_meter,
            base_frame_sent,
            latency_window,
            pending_keyframe,
            pending_encode,
        };
        if !emit.handle(meta, packet, None).await {
            return FlushOutcome::Stop;
        }
    }
    // 排空超时仍有挂起帧时保留在队列里：后续收集还能配对；需要丢弃编码器的调用方
    // 自己调用 `abandon_pending_metas`。
    FlushOutcome::Drained
}

/// 推送模式排空：发 `PushDrain` 屏障命令，把事件通道里先到的 `Packet` 按 FIFO 配对发送，
/// 直到 `Drained`（或错误/超时）。语义同 [`flush_deferred`]，供所有「重建/配置变化/退出前」
/// 的排空点统一调用。
#[expect(
    clippy::too_many_arguments,
    reason = "与 flush_deferred 相同的输出路径状态集合，外加推送事件接收端；打包结构体只会多一层借用间接"
)]
pub(super) async fn drain_push(
    worker: &mut EncodeWorker,
    events_rx: &mut tokio::sync::mpsc::UnboundedReceiver<PushEvent>,
    encode_reply_timeout: Option<Duration>,
    out: &mpsc::Sender<SessionFrame>,
    cancel: &CancellationToken,
    pending_metas: &mut VecDeque<FrameMeta>,
    window: &mut EncodeStatsWindow,
    seq: &mut u64,
    last_keyframe_us: &Arc<AtomicU64>,
    encode_budget: &Arc<EncodeBudget>,
    send_meter: &Arc<ScreenSendMeter>,
    base_frame_sent: &Arc<AtomicBool>,
    latency_window: &Arc<std::sync::Mutex<LatencyWindow>>,
    pending_keyframe: &mut bool,
    pending_encode: &mut bool,
) -> FlushOutcome {
    if pending_metas.is_empty() {
        return FlushOutcome::Drained;
    }
    if !worker.send_push_drain() {
        abandon_pending_metas(pending_metas, pending_keyframe, pending_encode);
        let _ = worker.restart();
        return FlushOutcome::Failed;
    }
    let deadline = encode_reply_timeout.map(|limit| tokio::time::Instant::now() + limit);
    loop {
        let received = if let Some(deadline) = deadline {
            let Ok(received) = tokio::time::timeout_at(deadline, events_rx.recv()).await else {
                warn!(
                    remaining = pending_metas.len(),
                    "推送排空超时（编码线程疑似挂死在驱动调用里），丢弃挂起帧并重启编码线程"
                );
                abandon_pending_metas(pending_metas, pending_keyframe, pending_encode);
                let _ = worker.restart();
                return FlushOutcome::Failed;
            };
            received
        } else {
            events_rx.recv().await
        };
        let Some(event) = received else {
            abandon_pending_metas(pending_metas, pending_keyframe, pending_encode);
            let _ = worker.restart();
            return FlushOutcome::Failed;
        };
        if event.generation != worker.generation {
            continue;
        }
        match event.kind {
            PushEventKind::Packet {
                ticket,
                packet,
                encode_us,
            } => {
                let Some(meta) = pending_metas.pop_front() else {
                    warn!(ticket, "推送排空收到无对应提交帧的输出，丢弃");
                    continue;
                };
                if meta.ticket != ticket {
                    warn!(
                        expected = meta.ticket,
                        got = ticket,
                        "推送输出票据与挂起元数据不匹配"
                    );
                }
                let mut emit = EmitState {
                    out,
                    cancel,
                    window,
                    seq,
                    last_keyframe_us,
                    encode_budget,
                    send_meter,
                    base_frame_sent,
                    latency_window,
                    pending_keyframe,
                    pending_encode,
                };
                if !emit.handle(meta, packet, Some(encode_us)).await {
                    return FlushOutcome::Stop;
                }
            }
            PushEventKind::Error { error } => {
                warn!(error = %error, "推送排空时编码线程报错，丢弃挂起帧");
                abandon_pending_metas(pending_metas, pending_keyframe, pending_encode);
                return FlushOutcome::Failed;
            }
            PushEventKind::Drained => {
                if pending_metas.is_empty() {
                    return FlushOutcome::Drained;
                }
                warn!(
                    remaining = pending_metas.len(),
                    "推送排空完成但仍有挂起元数据，按失败处理"
                );
                abandon_pending_metas(pending_metas, pending_keyframe, pending_encode);
                return FlushOutcome::Failed;
            }
        }
    }
}

/// 统一排空入口：推送模式走 [`drain_push`]，旧 deferred 路径走 [`flush_deferred`]。
#[expect(
    clippy::too_many_arguments,
    reason = "两个排空实现的并集参数；避免每个调用点各自写一遍 push_active 分支"
)]
pub(super) async fn flush_encoder(
    worker: &mut EncodeWorker,
    events_rx: &mut tokio::sync::mpsc::UnboundedReceiver<PushEvent>,
    push_active: bool,
    encode_reply_timeout: Option<Duration>,
    out: &mpsc::Sender<SessionFrame>,
    cancel: &CancellationToken,
    pending_metas: &mut VecDeque<FrameMeta>,
    window: &mut EncodeStatsWindow,
    seq: &mut u64,
    last_keyframe_us: &Arc<AtomicU64>,
    encode_budget: &Arc<EncodeBudget>,
    send_meter: &Arc<ScreenSendMeter>,
    base_frame_sent: &Arc<AtomicBool>,
    latency_window: &Arc<std::sync::Mutex<LatencyWindow>>,
    pending_keyframe: &mut bool,
    pending_encode: &mut bool,
    flush_rates: EncodeRates,
) -> FlushOutcome {
    if push_active {
        drain_push(
            worker,
            events_rx,
            encode_reply_timeout,
            out,
            cancel,
            pending_metas,
            window,
            seq,
            last_keyframe_us,
            encode_budget,
            send_meter,
            base_frame_sent,
            latency_window,
            pending_keyframe,
            pending_encode,
        )
        .await
    } else {
        flush_deferred(
            worker,
            encode_reply_timeout,
            out,
            cancel,
            pending_metas,
            window,
            seq,
            last_keyframe_us,
            encode_budget,
            send_meter,
            base_frame_sent,
            latency_window,
            pending_keyframe,
            pending_encode,
            flush_rates,
        )
        .await
    }
}

/// 把码率/帧率在线重配置到 `rates`（与编码器当前值不同才调用 `set_bitrate`/`set_fps`）。
pub(super) fn apply_online_rates(
    enc: &mut dyn VideoEncoderApi,
    rates: &EncodeRates,
) -> RemoteResult<()> {
    if enc.bitrate_kbps() != rates.bitrate_kbps {
        enc.set_bitrate(rates.bitrate_kbps)?;
    }
    if enc.fps() != u32::from(rates.fps) {
        enc.set_fps(rates.fps)?;
    }
    Ok(())
}

/// 每会话常驻编码线程（`rt-encode`）的句柄（见模块文档）。
///
/// 线程独占 [`encode_worker`] 的全部阻塞调用（创建编码器、在线重配置、编码/提交/收集）；
/// 编码任务经标准库通道发送 [`EncodeCommand`]：旧同步/旧 deferred 路径与编码器创建用
/// [`EncodeCommand::Work`]（oneshot 回执），推送模式用 [`EncodeCommand::PushSubmit`]（无逐帧回执，
/// 输出经事件通道 [`PushEvent`] 推回）。看门狗判定线程挂死（超过 [`ENCODE_REPLY_TIMEOUT`]）
/// 时调用 [`Self::restart`]：旧线程受控分离，新线程带递增的 `generation`，旧线程迟到的事件
/// 因代号不匹配被编码任务丢弃。
pub(super) struct EncodeWorker {
    /// 指令投递端；`None` = 线程缺失（创建失败，或重启前的占位）。
    pub(super) tx: Option<std::sync::mpsc::Sender<EncodeCommand>>,
    /// 推送事件发送端（所有代线程共用同一通道；事件带 `generation`）。
    pub(super) events_tx: tokio::sync::mpsc::UnboundedSender<PushEvent>,
    /// 当前编码线程代号（每次重启递增）。
    pub(super) generation: u64,
    pub(super) handle: Option<std::thread::JoinHandle<()>>,
}

impl EncodeWorker {
    /// 启动会话的编码线程（创建失败时返回 `tx = None` 的句柄，由调用方结束编码任务）。
    pub(super) fn spawn(events_tx: tokio::sync::mpsc::UnboundedSender<PushEvent>) -> Self {
        let mut worker = Self {
            tx: None,
            events_tx,
            generation: 0,
            handle: None,
        };
        if !worker.restart() {
            warn!("编码线程创建失败，编码任务退出");
        }
        worker
    }

    /// 是否有一条可投递工作的编码线程。
    pub(super) fn is_alive(&self) -> bool {
        self.tx.is_some()
    }

    /// 投递一项旧路径编码工作（创建/旧 deferred/同步回执）。返回 `false` = 线程缺失或通道断开。
    pub(super) fn send(&self, work: EncodeWork) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|tx| tx.send(EncodeCommand::Work(work)).is_ok())
    }

    /// 推送模式提交一帧（不等待输出）。返回 `false` = 线程缺失或通道断开。
    pub(super) fn send_push_submit(
        &self,
        ticket: u64,
        frame: RawFrame,
        idr: bool,
        rates: EncodeRates,
    ) -> bool {
        self.tx.as_ref().is_some_and(|tx| {
            tx.send(EncodeCommand::PushSubmit {
                ticket,
                frame,
                idr,
                rates,
            })
            .is_ok()
        })
    }

    /// 推送模式排空屏障。返回 `false` = 线程缺失或通道断开。
    pub(super) fn send_push_drain(&self) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|tx| tx.send(EncodeCommand::PushDrain).is_ok())
    }

    /// 放弃当前线程（受控分离）并换一条新线程；线程创建失败返回 `false`。
    ///
    /// 用于看门狗判定线程挂死或通道已断开。先关旧通道（`tx = None`）：旧线程完成当前
    /// 阻塞调用后因通道关闭自行退出；新线程代号递增，旧线程迟到的事件会被编码任务忽略。
    pub(super) fn restart(&mut self) -> bool {
        self.tx = None;
        if let Some(handle) = self.handle.take() {
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        let (tx, rx) = std::sync::mpsc::channel::<EncodeCommand>();
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let events_tx = self.events_tx.clone();
        match std::thread::Builder::new()
            .name("rt-encode".into())
            .spawn(move || encode_worker(&rx, &events_tx, generation))
        {
            Ok(handle) => {
                self.tx = Some(tx);
                self.handle = Some(handle);
                true
            }
            Err(err) => {
                warn!(error = %err, "编码线程创建失败");
                false
            }
        }
    }

    /// 会话收尾：关通道并回收空闲线程；若线程仍阻塞在编码调用里则受控分离（阻塞调用无法
    /// 打断，返回后因通道关闭自行退出，与采集线程收尾语义一致）。
    pub(super) fn shutdown(mut self) {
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
            warn!("编码线程收尾未及时退出，受控分离（阻塞调用返回后自行退出）");
        }
    }
}

/// 交给常驻编码线程 `rt-encode` 的一次工作：可选的「创建/重建编码器」+ 码率/帧率在线重配置
/// + 真正编码一帧（同步）或提交/收集 deferred 输出。
///
/// 编码器实例（[`VideoEncoderApi`]）与工厂创建始终在 `rt-encode` 线程上进行、整个会话常驻
/// 同一条线程，不再像旧实现那样每帧随 `spawn_blocking` 在阻塞线程池间迁移。
pub(super) struct EncodeWork {
    /// `Some` = 先丢弃旧编码器并按此规格重建（首建、几何变化、GPU 采集升级、编码出错之后）。
    pub(super) create: Option<EncodeCreate>,
    /// 本帧生效的编码参数（码率/帧率变化在此走在线重配置，不重建）。`frame == None` 时不使用。
    pub(super) rates: EncodeRates,
    /// 原始帧（CPU 的 RGBA 或 GPU 纹理句柄）；随结果原样送回，供去重基准更新。
    /// `None` = 仅收集/排空已有输出，不提交新帧（deferred 的收尾 flush / 重建前排空）。
    pub(super) frame: Option<RawFrame>,
    /// 本帧必须产出 IDR。
    pub(super) idr: bool,
    /// deferred 模式下本次工作要收集多少输出；同步模式忽略。
    pub(super) collect: CollectPlan,
    /// 回传结果的 oneshot（每帧一个；编码任务同一时刻只等待一个）。
    pub(super) reply: tokio::sync::oneshot::Sender<EncodeReply>,
}

/// [`EncodeWork`] 里的编码器创建/重建规格。
pub(super) struct EncodeCreate {
    pub(super) factory: Arc<dyn VideoEncoderFactory>,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) bitrate_kbps: u32,
    pub(super) fps: u8,
}

/// `rt-encode` 对一次 [`EncodeWork`] 的回执。
pub(super) struct EncodeReply {
    /// 请求了创建时的结果：`Ok(EncoderInfo)` 或创建失败的错误；未请求创建时为 `None`。
    pub(super) created: Option<RemoteResult<EncoderInfo>>,
    /// 本次取到的输出（按提交顺序）。同步模式至多 1 个（本帧结果）；deferred 模式可为 0..N 个。
    pub(super) outputs: Vec<EncodedVideo>,
    /// 编码器（处理本次工作后）是否处于 deferred 流水模式；编码器不存在/创建失败时为 `false`。
    pub(super) deferred: bool,
    /// 同步编码/重配置错误，或 deferred 提交/收集错误；无错误为 `None`。
    pub(super) error: Option<RemoteError>,
    /// 当前编码器是否启用帧内渐进刷新（GDR；见 `VideoEncoderApi::intra_refresh_active`）。
    /// 无编码器时为 `false`。
    pub(super) intra_refresh: bool,
    /// 原样送回原始帧（未随工作项提交帧时为 `None`）。
    pub(super) frame: Option<RawFrame>,
    /// 本编码器是否启用推送输出（`supports_push_output()`；创建后据此切到推送模式）。
    pub(super) push: bool,
}

/// `rt-encode` 线程的指令：推送模式用 `PushSubmit`（无逐帧回执，输出经 [`PushEvent`] 推回），
/// 旧同步/旧 deferred 路径以及编码器创建/重建继续走 `Work`。
pub(super) enum EncodeCommand {
    /// 旧路径：创建/重建 + 可选在线重配置 + 编码/收集一次，结果用 oneshot 回执。
    Work(EncodeWork),
    /// 推送模式提交一帧：不等待输出，编码完成后经事件通道推送 `Packet`。
    PushSubmit {
        /// 推送票据（与编码任务侧 `FrameMeta.ticket` 一一对应）。
        ticket: u64,
        /// 原始帧。
        frame: RawFrame,
        /// 是否强制 IDR。
        idr: bool,
        /// 生效编码参数。
        rates: EncodeRates,
    },
    /// 推送模式排空屏障：此前所有已提交输出都会先作为 `Packet` 推出，然后回 `Drained`。
    PushDrain,
}

/// 推送模式编码线程推回的事件（与 `generation` 一起用于丢弃重启前旧线程的迟到事件）。
pub(super) struct PushEvent {
    /// 产生事件的编码线程代号（每次 `EncodeWorker::restart` 递增）。
    pub(super) generation: u64,
    /// 事件本体。
    pub(super) kind: PushEventKind,
}

/// 推送事件本体。
pub(super) enum PushEventKind {
    /// 一帧编码完成。
    Packet {
        /// 提交时分配的票据。
        ticket: u64,
        /// 编码包。
        packet: EncodedVideo,
        /// 编码线程实测的提交→取回耗时（微秒），用于延迟统计。
        encode_us: u64,
    },
    /// 编码/提交/收集失败：编码器已被丢弃，下一帧按重建处理。
    Error {
        /// 错误原因。
        error: RemoteError,
    },
    /// 排空屏障完成（此前所有 `Packet` 已按序推入同一通道）。
    Drained,
}

/// 常驻编码线程 `rt-encode` 的主体：独占编码器实例，顺序执行 [`EncodeCommand`]。
///
/// - 旧路径（[`EncodeCommand::Work`]）：创建/重建 + 编码/收集一次，oneshot 回执；同步与旧
///   deferred 语义完全不变。新创建的编码器若声明 [`VideoEncoderApi::supports_push_output`]，
///   该次创建工作里的首帧强制按 `CollectPlan::All` 收干净（避免推送模式首帧残留在飞）。
/// - 推送路径（[`EncodeCommand::PushSubmit`]）：提交后阻塞等待 NVENC 完成事件、一取到输出就
///   经事件通道推回；没有逐帧等待预算与超时，只用 [`ENCODE_REPLY_TIMEOUT`] 作驱动挂死保护。
///   每次提交后都把 `deferred_pending()` 收到 0 才处理下一条指令，因此任一时刻至多一帧在飞。
///
/// 平台编码器可能 panic：用 `catch_unwind` 捕获并转成 [`RemoteError::Platform`]，同时丢弃
/// 编码器（内部状态不可信）——线程本身存活，下一帧按重建路径处理。
#[expect(
    clippy::too_many_lines,
    reason = "编码线程的创建/旧工作/推送提交/排空四个分支共享同一份编码器状态与重建语义，拆开只会把状态传来传去"
)]
pub(super) fn encode_worker(
    rx: &std::sync::mpsc::Receiver<EncodeCommand>,
    events_tx: &tokio::sync::mpsc::UnboundedSender<PushEvent>,
    generation: u64,
) {
    let mut encoder: Option<Box<dyn VideoEncoderApi>> = None;
    let mut deferred = false;
    let mut push = false;
    let mut intra_refresh = false;
    while let Ok(command) = rx.recv() {
        match command {
            EncodeCommand::Work(work) => {
                let EncodeWork {
                    create,
                    rates,
                    frame,
                    idr,
                    collect,
                    reply,
                } = work;
                let mut created = None;
                if let Some(spec) = create {
                    encoder = None;
                    deferred = false;
                    push = false;
                    let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        spec.factory
                            .create(spec.width, spec.height, spec.bitrate_kbps, spec.fps)
                    }));
                    match attempt {
                        Ok(Ok(enc)) => {
                            created = Some(Ok(enc.info()));
                            deferred =
                                deferred_encode_env_enabled() && enc.supports_deferred_output();
                            push = deferred && enc.supports_push_output();
                            intra_refresh = enc.intra_refresh_active();
                            encoder = Some(enc);
                        }
                        Ok(Err(err)) => created = Some(Err(err)),
                        Err(_) => {
                            created =
                                Some(Err(RemoteError::Platform("编码器创建 panic".to_owned())));
                        }
                    }
                }
                // 推送编码器在 `Work` 路径里只可能出现在创建/重建这一帧：必须把本帧输出一次
                // 收干净，不能让挂起输出留到后续 `PushSubmit`（那里一帧一票、按单输出约定）。
                let collect = if push && frame.is_some() {
                    CollectPlan::All
                } else {
                    collect
                };
                let mut outputs = Vec::new();
                let mut error = None;
                if let Some(enc) = encoder.as_mut() {
                    let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        encode_worker_item(
                            enc.as_mut(),
                            deferred,
                            &rates,
                            frame.as_ref(),
                            idr,
                            collect,
                        )
                    }));
                    match attempt {
                        Ok(Ok(collected)) => outputs = collected,
                        Ok(Err(err)) => {
                            // 编码/在线重配置/提交/收集失败：编码器内部状态不可信，就地释放；
                            // 编排侧看到错误后会把 `encoder_live` 置 false，下一帧带 `create` 重建。
                            error = Some(err);
                            encoder = None;
                            deferred = false;
                            push = false;
                            intra_refresh = false;
                        }
                        Err(_) => {
                            error = Some(RemoteError::Platform("画面编码 panic".to_owned()));
                            encoder = None;
                            deferred = false;
                            push = false;
                            intra_refresh = false;
                        }
                    }
                }
                if reply
                    .send(EncodeReply {
                        created,
                        outputs,
                        deferred,
                        error,
                        intra_refresh,
                        frame,
                        push,
                    })
                    .is_err()
                {
                    // 编排侧已退出（取消/任务被中止）：丢弃结果并结束线程。
                    break;
                }
            }
            EncodeCommand::PushSubmit {
                ticket,
                frame,
                idr,
                rates,
            } => {
                let Some(enc) = encoder.as_mut() else {
                    let _ = events_tx.send(PushEvent {
                        generation,
                        kind: PushEventKind::Error {
                            error: RemoteError::Encode("推送提交时编码器不存在".to_owned()),
                        },
                    });
                    continue;
                };
                if !push {
                    let _ = events_tx.send(PushEvent {
                        generation,
                        kind: PushEventKind::Error {
                            error: RemoteError::Encode(
                                "编码器未启用推送输出，却收到推送提交".to_owned(),
                            ),
                        },
                    });
                    continue;
                }
                let started = Instant::now();
                let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || -> RemoteResult<EncodedVideo> {
                        apply_online_rates(enc.as_mut(), &rates)?;
                        if enc.deferred_pending() != 0 {
                            return Err(RemoteError::Encode(
                                "推送提交前仍有未取走的旧输出".to_owned(),
                            ));
                        }
                        enc.deferred_submit(&frame, idr)?;
                        let mut packets = Vec::new();
                        loop {
                            if enc.deferred_pending() == 0 {
                                break;
                            }
                            if started.elapsed() >= ENCODE_REPLY_TIMEOUT {
                                return Err(RemoteError::Encode(format!(
                                    "NVENC 推送等待输出超时（{ENCODE_REPLY_TIMEOUT:?} 内未取回）"
                                )));
                            }
                            match enc.deferred_collect(PUSH_COLLECT_TIMEOUT)? {
                                DeferredCollect::Ready(packet) => packets.push(packet),
                                // 暂未就绪：驱动挂死保护以内继续等（适配器已带上限等待）。
                                DeferredCollect::Pending => {
                                    std::thread::sleep(Duration::from_millis(1));
                                }
                            }
                        }
                        if packets.len() != 1 {
                            return Err(RemoteError::Encode(format!(
                                "NVENC 推送提交期望 1 个输出，实得 {} 个",
                                packets.len()
                            )));
                        }
                        let Some(packet) = packets.pop() else {
                            return Err(RemoteError::Encode("NVENC 推送提交未产出输出".to_owned()));
                        };
                        Ok(packet)
                    },
                ));
                let encode_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
                match attempt {
                    Ok(Ok(packet)) => {
                        let _ = events_tx.send(PushEvent {
                            generation,
                            kind: PushEventKind::Packet {
                                ticket,
                                packet,
                                encode_us,
                            },
                        });
                    }
                    Ok(Err(err)) => {
                        encoder = None;
                        deferred = false;
                        push = false;
                        intra_refresh = false;
                        let _ = events_tx.send(PushEvent {
                            generation,
                            kind: PushEventKind::Error { error: err },
                        });
                    }
                    Err(_) => {
                        encoder = None;
                        deferred = false;
                        push = false;
                        intra_refresh = false;
                        let _ = events_tx.send(PushEvent {
                            generation,
                            kind: PushEventKind::Error {
                                error: RemoteError::Platform("画面编码 panic".to_owned()),
                            },
                        });
                    }
                }
            }
            EncodeCommand::PushDrain => {
                // 推送路径每次 `PushSubmit` 都已在处理下一条指令前把输出收完推走；`Drain`
                // 只是事件通道上的顺序屏障：此刻此前所有 `Packet` 都已入队，直接补 `Drained`。
                let _ = events_tx.send(PushEvent {
                    generation,
                    kind: PushEventKind::Drained,
                });
            }
        }
    }
}

/// 在 `rt-encode` 线程上执行一次工作的编码/提交/收集部分（同步或 deferred）。
pub(super) fn encode_worker_item(
    enc: &mut dyn VideoEncoderApi,
    deferred: bool,
    rates: &EncodeRates,
    frame: Option<&RawFrame>,
    idr: bool,
    collect: CollectPlan,
) -> RemoteResult<Vec<EncodedVideo>> {
    if !deferred {
        let Some(frame) = frame else {
            // 同步模式没有挂起输出可排空（`frame == None` 只用于 deferred flush）。
            return Ok(Vec::new());
        };
        return Ok(vec![reconfig_and_encode(enc, rates, frame, idr)?]);
    }
    // 提交前先看有没有更早的提交：有才等最老一帧；没有就不等（首帧留给下一帧与它重叠）。
    let had_pending = enc.deferred_pending() > 0;
    if let Some(frame) = frame {
        apply_online_rates(enc, rates)?;
        enc.deferred_submit(frame, idr)?;
    }
    let mut outputs = Vec::new();
    match collect {
        CollectPlan::None => {}
        CollectPlan::One => {
            // 低延迟收集预算：编码器若能在本拍内交出输出（NVENC 事件驱动，典型 3–8 ms），
            // 提交后立即限时收集，输出不再拖到下一拍（省掉整整一个采集周期）。预算为 0
            // 时完全保持旧语义（测试桩与未声明预算的编码器行为逐位不变）。
            let budget = enc.deferred_frame_wait_budget();
            let deadline = (!budget.is_zero()).then(|| Instant::now() + budget);
            if had_pending {
                let wait = deadline.map_or(DEFERRED_COLLECT_TIMEOUT, |deadline| {
                    deadline.saturating_duration_since(Instant::now())
                });
                if !wait.is_zero() {
                    match enc.deferred_collect(wait)? {
                        DeferredCollect::Ready(packet) => outputs.push(packet),
                        DeferredCollect::Pending => {}
                    }
                }
            }
            if let Some(deadline) = deadline {
                // 把最老挂起帧与本帧一并收走：每轮都用剩余预算等最老一帧，直到队列空
                // 或预算耗尽（超时返回 Pending，帧原样留在编码器里，下一拍再收）。
                while enc.deferred_pending() > 0 {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    match enc.deferred_collect(remaining)? {
                        DeferredCollect::Ready(packet) => outputs.push(packet),
                        DeferredCollect::Pending => break,
                    }
                }
            } else if had_pending {
                // 旧语义（预算为 0）：非阻塞补收同步产出的输出或已完成的在飞帧。
                for _ in 0..DEFERRED_TOPOFF_MAX_ROUNDS {
                    match enc.deferred_collect(Duration::ZERO)? {
                        DeferredCollect::Ready(packet) => outputs.push(packet),
                        DeferredCollect::Pending => break,
                    }
                }
            }
        }
        CollectPlan::All => {
            for _ in 0..DEFERRED_FLUSH_MAX_ROUNDS {
                if enc.deferred_pending() == 0 {
                    break;
                }
                match enc.deferred_collect(DEFERRED_COLLECT_TIMEOUT)? {
                    DeferredCollect::Ready(packet) => outputs.push(packet),
                    // 暂未就绪（超时）：保留在编码器里，下一次收集再取（不丢帧）。
                    DeferredCollect::Pending => break,
                }
            }
        }
    }
    Ok(outputs)
}

/// 编码任务（tokio 编排任务）：去重 → 几何重建/在线重配置判定 → 编码 → 投递。
///
/// **线程模型（W2-4）**：本函数本身跑在 tokio 任务上，保留所有时间判据与状态机；真正阻塞的
/// 「创建编码器 / 在线重配置 / 编码」通过 [`EncodeWork`] 交给每会话常驻的 `rt-encode`
/// 线程（[`encode_worker`]），编码器实例整个会话都留在那条线程上，不再每帧 `spawn_blocking`。
///
/// # 丢弃策略（**改动前先读模块文档**）
///
/// - **静止画面默认不喂编码器**：CPU 路径与上一帧原始 RGBA 逐字节相同、GPU 路径由采集层
///   的**像素级**变化检测报告「内容没变」（[`RawFrame::changed`] 为 `false`）时直接跳过——
///   不转换、不编码、不发送。这是带宽趋零的唯一来源：GPU 路径只看「有没有新合成帧」是不够的
///   （WGC 在静止桌面上仍按刷新节奏产帧），所以平台采集源会在拿到新帧后再做一次
///   320×180 下采样 + 回读比较（见 `win-video` 的 `capture::change`）。
/// - **静止时也不是永远不发**：距上次真正编码超过当前有效保活间隔就补编一帧。该间隔活跃时
///   是 `unchanged_resend`（生产 66 ms），长期静止（超过 [`IDLE_BACKOFF_AFTER`]）按
///   [`effective_resend_interval`] 逐档退避到 [`IDLE_UNCHANGED_RESEND_MAX`]（1 s）。检测有盲区
///   （点采样），编码前的背压出口与采集看门狗也会让「已检测到的变化」一帧都没发出去；
///   没有这条保活，用户看到的是「远端静止一段时间后，第一次变化要反复几次才出现」。
///   **补编只绕过「无变化就跳过」这一道闸门，不参与 `idr` 的计算，因此绝不会带出 IDR。**
///   变化（`!unchanged`）、强制编码帧或任一输入事件（`input_activity` 代次推进）都会把退避
///   立刻复位回 `unchanged_resend`。
/// - **输出队列满 → 在编码之前跳过这一帧**（等价降帧率）。**绝不**先编码再丢弃：时域编码的
///   参考链是串起来的，丢掉一个已编码的 P 帧会让后续引用它的帧在解码端永远解不出来。
///
/// # 重建 vs 在线重配置（**本阶段最容易踩的坑**）
///
/// 只有**几何**（编码宽高，即 `rates.scale` 推出的尺寸）变化才重建编码器并重发 `ScreenConfig`。
/// **码率 / 帧率变化走 [`VideoEncoder::set_bitrate`] / [`VideoEncoder::set_fps`] 在线重配置，
/// 不重建、不插 IDR**。把码率放进重建键会让 AIMD 每秒插一个关键帧，正好把阶段 2 消掉的带宽
/// 尖峰引回来（见 `vendor/shiguredo_libvpx` 的补丁 6 与 [`crate::qos`]）。
///
/// # 虚拟时钟
///
/// 去重、保活退避（`Instant::now()`）、统计窗口、`send_video` 的取消等待都在本 tokio 任务里，
/// 故 `tokio::test(start_paused = true)` + `time::advance` 的时间语义与旧实现逐位一致；
/// `rt-encode` 线程只做阻塞调用与通道收发，不读时钟、不 sleep。
///
/// # 编码线程看门狗
///
/// 等待 `rt-encode` 回执带 [`ENCODE_REPLY_TIMEOUT`] 上限：驱动调用挂死（线程永久不回执）时
/// 超时按「编码失败」处理——放弃本帧与全部在飞挂起元数据（保留它们的关键帧/强制编码请求）、
/// 清空基准与已下发状态，并用 [`EncodeWorker::restart`] 换一条新线程；下一帧因此带 `create`
/// 重建编码器并强制 IDR，会话无需重连即可恢复出帧。此前的错误路径（编码出错/线程退出）同样
/// 会重启线程，保证后续帧不会投进已死的通道。
#[expect(
    clippy::too_many_lines,
    reason = "去重 → 几何重建 → 在线重配置 → 编码 → 投递是一条不可分割的流水线，拆成多个函数反而要来回传编码器与基准状态"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "编码卡片的输入（任务队列/出站队列/取消/统计/codec/工厂/保活间隔/出码速率槽/基准帧信号）都是它独占持有的依赖，打包成结构体反而多一层间接"
)]
pub(super) async fn encode_loop(
    mut rx: mpsc::Receiver<EncodeJob>,
    out: mpsc::Sender<SessionFrame>,
    cancel: CancellationToken,
    // 等待 `rt-encode` 回执的看门狗时限：生产路径传 `Some(ENCODE_REPLY_TIMEOUT)`，测试可注入
    // 短值（不必真的等满 3 s）；`None` 仅用于 `start_paused` 虚拟时钟用例（不设定时器）。
    encode_reply_timeout: Option<Duration>,
    stats: SessionStatsReporter,
    mut codec: CodecId,
    mut encoder_factory: Arc<dyn VideoEncoderFactory>,
    unchanged_resend: Duration,
    // 输入活动代次（主循环每收到一条 `Input` 帧 +1）：编码任务观察到代次变化就把静止退避
    // 复位，让下一次保活立刻回到 `unchanged_resend`（见 [`IDLE_BACKOFF_AFTER`]）。
    input_activity: Arc<AtomicU64>,
    send_meter: Arc<ScreenSendMeter>,
    // 画面出码的链路预算令牌桶（见 [`EncodeBudget`]）：预算为负时跳过本帧（不编码）。
    encode_budget: Arc<EncodeBudget>,
    base_frame_sent: Arc<AtomicBool>,
    // 最近一次真正编码出关键帧的时刻（微秒；0 = 还没有）。主循环据此做周期 IDR 兜底。
    last_keyframe_us: Arc<AtomicU64>,
    // 「采集路径刚升级到 GPU，编码器必须按新采集设备重建」的一次性信号（主循环置位）。
    // 只在 GPU 帧上消费一次，见循环体开头的说明。
    encoder_reset: Arc<AtomicBool>,
    // 本会话的编码宽度上限（1920 或原生 3840，见 [`effective_max_encode_width`]）。
    // 与平台采集侧用的是**同一个值**，否则补丁尺寸与全帧尺寸会对不上。`SetQuality`
    // 切「原生」/切回时主循环会更新它；回退到 VP9 后也会就地压回 [`MAX_ENCODE_WIDTH`]。
    max_encode_width_shared: Arc<AtomicU32>,
    // 每秒写一次的完整快照槽（主循环组装 `HostStats` 用）。
    encode_snapshot: Arc<std::sync::Mutex<Option<EncodeSnapshot>>>,
    // 诊断：与主循环/写任务共享的延迟窗口（见 [`crate::latency`]）。
    latency_window: Arc<std::sync::Mutex<LatencyWindow>>,
    // IDR 在途/刚写出观测点：编码任务在承诺编码 IDR 时入账，写任务写完时销账
    // （见 [`IdrTracker`]）。主循环据此吸收重复的关键帧请求。
    idr_tracker: Arc<IdrTracker>,
    // 运行时回退链（H265 → H264 → Vp9，**仅**编码器创建失败时触发）。
    mut fallback: EncodeFallback,
) {
    // 每会话一条常驻编码线程 `rt-encode`（见 [`EncodeWorker`] / [`encode_worker`]）：编码器
    // 实例与阻塞编码调用都留在它上面，不再每帧 `spawn_blocking`。工作项经标准库通道单向
    // 投递，结果用每帧一个 oneshot 回传（同一时刻只 await 一个，顺序天然 FIFO）；回执超时
    // 由看门狗重启线程（见上方「编码线程看门狗」）。
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel::<PushEvent>();
    let mut worker = EncodeWorker::spawn(events_tx);
    if !worker.is_alive() {
        return;
    }
    // 编排侧只记编码器是否存活；实例本身在 `rt-encode` 线程上。`false` 时下一个工作项带
    // `create` 重建（首建 / 几何变化 / GPU 采集升级 / 编码出错之后）。
    let mut encoder_live = false;
    // 当前编码器的**几何**（宽, 高）。**只有它变化才重建**——码率/帧率不在这里。
    let mut encoder_dims: Option<(u32, u32)> = None;
    // 上一帧的原始 RGBA（去重基准）。保留它是去重的定义：memcmp 远快于密码学哈希。
    let mut prev_rgba: Option<Vec<u8>> = None;
    // 已下发的 `ScreenConfig` 尺寸；变化时重发。
    let mut sent_dims: Option<(u32, u32)> = None;
    // 已下发的 `ScreenConfig` codec；运行时回退换 codec 时同样必须重发（几何可能不变）。
    let mut sent_codec: Option<CodecId> = None;
    // 因出站队列满而被跳过的那一帧若曾要求关键帧，这里记下来，**下一帧编码时补上**。
    //
    // 少了它就有个真实的坑：控制器进入 `awaiting_keyframe` 后只请求一次 IDR，若那一帧恰好因
    // 队列满被跳过，控制器就要一直等到 `KEYFRAME_INTERVAL` 的周期性兜底（数百帧）才恢复——
    // 用户看到的是「画面卡住十几秒」。关键帧请求不能因为一次背压丢弃而蒸发。
    let mut pending_keyframe = false;
    // 同上，但只要求「真正编码一次」（P 帧即可）：补丁模式的基准帧/退出帧被背压跳过时，
    // 请求同样不能蒸发——否则会话循环会一直等 `base_frame_sent`，直到 `PATCH_BASE_TIMEOUT`
    // 放弃进入（白白再等一秒），或者退出后画面停在补丁模式的最后一帧。
    let mut pending_encode = false;
    let mut seq: u64 = 0;
    let mut window = EncodeStatsWindow::new();
    // 上一次**真正编码**（含空包）的时刻：静止保活补编的水位（见 [`UNCHANGED_RESEND_INTERVAL`]）。
    let mut last_encode: Option<Instant> = None;
    // 最近一次**活动**的时刻：真实画面变化（`!unchanged`）、必须编码的帧（`encode_now`）或
    // 输入事件到达（`input_activity` 代次变化）。静止退避只按它计时——保活补编本身**不**推进
    // 它，否则每次补编都把计时清零，退避永远触发不了（见 [`IDLE_BACKOFF_AFTER`]）。
    let mut last_active: Option<Instant> = None;
    // 最近一次观察到的输入活动代次（初值 0 = 还没有输入）。
    let mut seen_input_activity: u64 = 0;
    // 当前编码器实例是否处于 deferred 两段式流水模式（创建时由 `rt-encode` 判定并随回执送回）。
    let mut deferred_active = false;
    // 已提交、尚未取回输出的帧元数据（FIFO）：deferred 模式下输出晚一帧返回，按此配对。
    let mut pending_metas: VecDeque<FrameMeta> = VecDeque::new();
    // 最近一次成功提交/编码的生效码率/帧率：deferred 模式下判断是否需要在线重配置（先排空再改）。
    let mut applied_rates: Option<EncodeRates> = None;
    // 当前编码器是否走事件推送模式（`supports_push_output()`；创建后由回执判定）。
    let mut push_active = false;
    // 推送票据：每次 `PushSubmit` 递增，与 `FrameMeta.ticket` 一一对应。
    let mut next_ticket: u64 = 0;

    'encode: loop {
        let job = tokio::select! {
            biased;
            event = events_rx.recv(), if push_active => {
                let Some(event) = event else {
                    warn!("编码线程事件通道关闭（疑似线程退出），重启编码线程");
                    abandon_pending_metas(&mut pending_metas, &mut pending_keyframe, &mut pending_encode);
                    encoder_live = false;
                    push_active = false;
                    deferred_active = false;
                    prev_rgba = None;
                    sent_dims = None;
                    applied_rates = None;
                    if !worker.restart() {
                        break 'encode;
                    }
                    continue 'encode;
                };
                if event.generation != worker.generation {
                    continue 'encode;
                }
                match event.kind {
                    PushEventKind::Packet {
                        ticket,
                        packet,
                        encode_us,
                    } => {
                        let Some(meta) = pending_metas.pop_front() else {
                            warn!(ticket, "推送输出无对应挂起元数据，丢弃");
                            continue 'encode;
                        };
                        if meta.ticket != ticket {
                            warn!(
                                expected = meta.ticket,
                                got = ticket,
                                "推送输出票据与挂起元数据不匹配"
                            );
                        }
                        let mut emit = EmitState {
                            out: &out,
                            cancel: &cancel,
                            window: &mut window,
                            seq: &mut seq,
                            last_keyframe_us: &last_keyframe_us,
                            encode_budget: &encode_budget,
                            send_meter: &send_meter,
                            base_frame_sent: &base_frame_sent,
                            latency_window: &latency_window,
                            pending_keyframe: &mut pending_keyframe,
                            pending_encode: &mut pending_encode,
                        };
                        if !emit.handle(meta, packet, Some(encode_us)).await {
                            break 'encode;
                        }
                    }
                    PushEventKind::Error { error } => {
                        warn!(error = %error, "画面编码失败（推送），重建编码器");
                        abandon_pending_metas(
                            &mut pending_metas,
                            &mut pending_keyframe,
                            &mut pending_encode,
                        );
                        encoder_live = false;
                        push_active = false;
                        deferred_active = false;
                        prev_rgba = None;
                        sent_dims = None;
                        applied_rates = None;
                    }
                    PushEventKind::Drained => {}
                }
                continue 'encode;
            }
            received = rx.recv() => {
                let Some(job) = received else {
                    break 'encode;
                };
                job
            }
            () = tokio::time::sleep(Duration::from_millis(100)), if push_active && !pending_metas.is_empty() => {
                let stalled = pending_metas
                    .front()
                    .is_some_and(|meta| meta.submitted_at.elapsed() >= ENCODE_REPLY_TIMEOUT);
                if stalled {
                    warn!(
                        pending = pending_metas.len(),
                        "推送编码超过看门狗时限未出帧（疑似驱动调用挂死），放弃在飞帧并重启编码线程"
                    );
                    abandon_pending_metas(
                        &mut pending_metas,
                        &mut pending_keyframe,
                        &mut pending_encode,
                    );
                    encoder_live = false;
                    push_active = false;
                    deferred_active = false;
                    prev_rgba = None;
                    sent_dims = None;
                    applied_rates = None;
                    if !worker.restart() {
                        break 'encode;
                    }
                }
                continue 'encode;
            }
        };
        if cancel.is_cancelled() {
            break;
        }
        let EncodeJob {
            display,
            rates,
            keyframe_bitrate_kbps,
            force_keyframe,
            force_encode,
            capture_us,
            capture_wait_us,
            capture_ts_us,
            input_to_capture_us,
            input_to_change_us,
            frame,
        } = job;
        // 诊断：采集完成 → 编码任务取走（编码队列深度 1 + 会话循环调度）。
        let enc_q_us = if latency::enabled() && capture_ts_us != 0 {
            let us = crate::clock::now_us().saturating_sub(capture_ts_us);
            latency::record(&latency_window, Stage::EncodeQueue, us);
            us
        } else {
            0
        };
        // 本帧的变化面积（千分比）：进统计窗口的平均，并随每帧上报落进日志/UI。
        let changed_permille = frame.changed_permille;
        // 出站队列当前深度（C2）：主循环的 `HostStats` 每秒读一次快照。
        window.out_queue_depth =
            u32::try_from(out.max_capacity().saturating_sub(out.capacity())).unwrap_or(u32::MAX);
        // 每秒上报一次编码侧读数（静止画面也会经过这里——采集每拍都投递任务，只是被去重跳过）。
        // 快照写入发生在窗口重置**之前**，因此主循环读到的是刚刚结束的那一秒。
        window.maybe_report(&stats, rates.bitrate_kbps, &encode_snapshot);

        // GPU 帧没有 CPU 像素：不能做 memcmp 去重（也绝不能拿空 `rgba` 去比较）。
        let is_gpu = frame.gpu.is_some();
        // 回退到 VP9 之后主循环还没把采集切回 CPU（它下一拍才观察到 `codec_state`）：
        // VP9 是纯软件编码器，吃不了 GPU 纹理。跳过这些帧，但把「必须编码 / 必须 IDR」的请求
        // 留到下一张 CPU 帧上（`continue` 不会清 `pending_*`）。
        if codec == CodecId::Vp9 && is_gpu {
            pending_keyframe |= force_keyframe;
            pending_encode |= force_encode && !force_keyframe;
            continue;
        }
        // **采集路径升级到 GPU 后重建编码器**（主循环在 `gpu_capture` false→true 时置位）。
        //
        // 为什么必须显式重建：升级前建的编码器可能绑着 `gpu_context().device() == None`
        // （或旧会话的设备），而 NVENC 适配器恒报 `gpu_input == true`——之后
        // `NvencAdapter::is_same_device` 一直为 false，本场会话永远退回回读、拿不回零拷贝。
        //
        // **不要用 `encoder_info.gpu_input` 当判据**：它的语义是「编码器绑定在 GPU 设备上」
        // （遥测口径），不是「能不能吃 GPU 帧」。例如 `loopback_bench` 的 `MftAdapter` 在
        // `gpu == false` 时会走回读编码并如实上报 false，按它丢帧只会变成隔帧丢弃 + 隔帧重建 +
        // 全 IDR 风暴。真实的「吃不了纹理」由平台编码器自己的 `encode_frame` 返回 Err 处理
        // （既有错误路径会丢编码器、下一帧重建）。
        //
        // **只在 GPU 帧上消费**：升级瞬间编码队列里可能还压着 BitBlt 的 CPU 帧，在那些帧上
        // 重建会用「还没有新采集设备」的时机。**不要 `continue`**：让这一帧直接走下面的
        // 编码器重建路径，用刚采到的设备重建（NVENC 因此复用采集设备、恢复
        // 零拷贝），并以 IDR 编码本帧（`pending_keyframe`）。
        //
        // 同一个原子 `swap` 只消费一次；GPU→CPU→GPU（锁屏/解锁）不会因它反复重建——
        // 升级在会话内只发生一次。
        if is_gpu && encoder_reset.swap(false, Ordering::Relaxed) {
            encoder_live = false;
            push_active = false;
            prev_rgba = None;
            pending_keyframe = true;
        }
        // 变化判据分两条路：
        // - GPU：采集层已经做过**像素级**变化检测（`RawFrame::changed`），不做 CPU 读回比较。
        //   检测器不可用时采集层保守给 `true`，这里不需要额外兜底。
        // - CPU：沿用逐字节 memcmp（与上一帧相同即视为静止）。
        let unchanged = if is_gpu {
            !frame.changed
        } else {
            prev_rgba.as_deref() == Some(frame.rgba.as_slice())
        };
        // 每帧读共享上限：`SetQuality` 切「原生」/切回时由主循环更新。
        let max_encode_width = max_encode_width_shared.load(Ordering::Relaxed).max(2);
        let (width, height) =
            encode_dimensions(frame.width, frame.height, rates.scale, max_encode_width);
        // 当前几何（供 `HostStats.encode_width/height`）。
        window.encode_dims = Some((width, height));
        // **几何变化才重建**：码率/帧率在下方在线重配置。
        let geometry_changed = encoder_dims != Some((width, height));
        // `ScreenConfig` 是「(尺寸, codec)」的通告：二者任一变化都要重发。几何变化仍单独触发
        // 编码器重建（下面）；codec 变化由运行时回退产生（`CodecSelect` 已先走画面车道）。
        let screen_config_changed = sent_dims != Some((width, height)) || sent_codec != Some(codec);
        // deferred 流水：旧几何/旧 codec 的挂起帧必须先发出去，而且必须排在新 `ScreenConfig`
        // 之前（否则对端会先按新尺寸配置解码器、再收到旧尺寸的包）。
        if screen_config_changed && deferred_active && encoder_live && !pending_metas.is_empty() {
            let flush_rates = applied_rates.unwrap_or(rates);
            match flush_encoder(
                &mut worker,
                &mut events_rx,
                push_active,
                encode_reply_timeout,
                &out,
                &cancel,
                &mut pending_metas,
                &mut window,
                &mut seq,
                &last_keyframe_us,
                &encode_budget,
                &send_meter,
                &base_frame_sent,
                &latency_window,
                &mut pending_keyframe,
                &mut pending_encode,
                flush_rates,
            )
            .await
            {
                FlushOutcome::Drained => {}
                FlushOutcome::Stop => break,
                FlushOutcome::Failed => {
                    // 排空时编码器出错并已释放：按编码失败处理（下一帧重建并重发配置）。
                    encoder_live = false;
                    push_active = false;
                    deferred_active = false;
                    prev_rgba = None;
                    sent_dims = None;
                    sent_codec = None;
                    applied_rates = None;
                    pending_keyframe = true;
                    continue;
                }
            }
        }
        if screen_config_changed {
            let config = SessionMessage::ScreenConfig {
                display,
                codec,
                width,
                height,
            };
            if !send_video(&out, &cancel, config).await {
                break;
            }
            sent_dims = Some((width, height));
            sent_codec = Some(codec);
        }
        if geometry_changed {
            encoder_live = false;
            push_active = false;
            prev_rgba = None;
            encoder_dims = Some((width, height));
        }
        // IDR 只在参考链/几何真的失效时才需要。
        let idr = force_keyframe || geometry_changed || pending_keyframe;
        // 「必须编码一次」可以只要 P 帧（补丁模式的基准/退出帧）。`pending_encode` 是上一帧
        // 因背压被跳过的同一请求，所以它也算「本帧被要求编码」。
        let forced_encode = force_encode || pending_encode;
        let encode_now = idr || forced_encode;

        // 静止保活：距上次真正编码超过**当前有效保活间隔**就补一帧。活跃/刚静止时该间隔
        // 就是 `unchanged_resend`（66 ms）；连续无变化、无输入、无强制编码超过
        // [`IDLE_BACKOFF_AFTER`]（1.5 s）后按 [`effective_resend_interval`] 逐档退避，最长
        // [`IDLE_UNCHANGED_RESEND_MAX`]（1 s，仍远低于控制器 3 s 无帧看门狗）。它只绕过下面
        // 的「无变化就跳过」闸门——**不**参与 `idr` 的计算，所以补编永远是普通 P 帧，
        // 不会带出 IDR（QoS 每秒动一次就插 IDR 是专门修掉的回归）。
        let now = Instant::now();
        // 快速唤醒 ① 输入：主循环一收到 `Input` 帧就推进代次；这里观察到新代次即把「活动」
        // 重置到当前，下一拍退避就回到短间隔（最坏只等正在进行的这一拍 + 输入提前的下一拍）。
        let observed_input = input_activity.load(Ordering::Relaxed);
        if observed_input != seen_input_activity {
            seen_input_activity = observed_input;
            last_active = Some(now);
        }
        // 快速唤醒 ② 变化/强制帧：`!unchanged` 或 `encode_now` 都算活动。放在下面任何
        // 跳过闸门**之前**记账——被背压/链路预算跳过的那一帧同样是「画面变了」，若不计入，
        // 阻塞解除后还要白等一个退避间隔才补上。
        if !unchanged || encode_now {
            last_active = Some(now);
        }
        let idle_for_backoff =
            last_active.map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
        let resend_interval = effective_resend_interval(
            unchanged_resend,
            IDLE_UNCHANGED_RESEND_MAX,
            idle_for_backoff,
        );
        let resend_due =
            last_encode.is_none_or(|at| now.saturating_duration_since(at) >= resend_interval);

        // 静止画面：**默认**不喂编码器（不转换、不编码、不发送），但距上次编码超过
        // 当前有效保活间隔时必须补编一帧（保活，见 [`UNCHANGED_RESEND_INTERVAL`] /
        // [`IDLE_UNCHANGED_RESEND_MAX`]）——「永久不发」会让检测盲区/背压丢弃变成画面上
        // 永久冻结的一帧。
        // `encode_now`（首帧/切显示器/切档位/RequestKeyframe/几何变化/补丁基准帧）为真时
        // 必须照常编码，否则控制器要的 IDR、或补丁模式要的基准帧会被这里吞掉。
        if !encode_now && unchanged && !resend_due {
            window.record_skip();
            // deferred 流水：本帧不提交，但上一帧的输出还挂在编码器里——顺手排空发出去，
            // 避免「画面停止变化后最后一帧要等下一次保活补编才送达」。跳过帧不提交、不消费
            // 任何帧的元数据（只按 FIFO 配对已提交帧自己的输出）。
            if deferred_active && encoder_live && !pending_metas.is_empty() {
                let flush_rates = applied_rates.unwrap_or(rates);
                match flush_encoder(
                    &mut worker,
                    &mut events_rx,
                    push_active,
                    encode_reply_timeout,
                    &out,
                    &cancel,
                    &mut pending_metas,
                    &mut window,
                    &mut seq,
                    &last_keyframe_us,
                    &encode_budget,
                    &send_meter,
                    &base_frame_sent,
                    &latency_window,
                    &mut pending_keyframe,
                    &mut pending_encode,
                    flush_rates,
                )
                .await
                {
                    FlushOutcome::Drained => {}
                    FlushOutcome::Stop => break,
                    FlushOutcome::Failed => {
                        encoder_live = false;
                        push_active = false;
                        deferred_active = false;
                        prev_rgba = None;
                        sent_dims = None;
                        applied_rates = None;
                    }
                }
            }
            continue;
        }
        // 背压出口在**编码之前**：出站队列满就跳过这一帧。绝不能改成「编码后丢弃」。
        // 被跳过的关键帧请求必须留下（`pending_keyframe`），否则控制器的恢复请求会蒸发；
        // 「只需编码一次」的请求同理（`pending_encode`）。
        // 推送模式下已提交未发出的帧（`pending_metas`）迟早要各占一个出站队列槽位，
        // 必须提前预留，否则「编码前跳过」的背压闸门会被绕过。
        let push_in_flight = if push_active { pending_metas.len() } else { 0 };
        if out.capacity() == 0
            || (push_active
                && (out.capacity() <= push_in_flight || push_in_flight >= PUSH_MAX_IN_FLIGHT))
        {
            pending_keyframe |= idr;
            pending_encode |= force_encode && !idr;
            window.out_queue_skips = window.out_queue_skips.saturating_add(1);
            debug!(
                push_active,
                push_in_flight,
                out_capacity = out.capacity(),
                "出站队列已满或在飞帧已满，跳过本轮编码（编码前丢帧，不破坏参考链）"
            );
            continue;
        }
        // 链路预算（令牌桶，见 [`EncodeBudget`]）：整屏重绘的突发帧在 QP 地板下每帧
        // 80–120 KB，60 fps 就是 44–48 Mbps——远超链路排水能力。额度为负时跳过**可选帧**
        // （不是关键帧/强制帧），把突发摊到预算速率上；参考链不受影响。
        if !encode_now && !encode_budget.admit(std::time::Instant::now()) {
            window.record_skip();
            debug!("链路预算不足，跳过本轮可选帧（编码前丢帧，不破坏参考链）");
            continue;
        }
        // 本帧真正的编码码率：关键帧用 AIMD 值（不被内容面积上限钳制），P 帧用生效值。
        //
        // 关键帧是**整幅画面**，用 1.2 Mbps 编 1080p 只有几 KB，文本必然糊；
        // 而静止画面的 P 帧没有残差，糊掉的参考帧不会自行恢复。见
        // [`RateController::keyframe_bitrate_kbps`]。
        let pick_frame_rates = |idr: bool| {
            if idr {
                EncodeRates {
                    bitrate_kbps: keyframe_bitrate_kbps.max(rates.bitrate_kbps),
                    ..rates
                }
            } else {
                rates
            }
        };
        let mut idr = idr;
        let mut forced_encode = forced_encode;
        let mut frame_rates = pick_frame_rates(idr);
        // `encoder_live == false`：这一帧让常驻编码线程先创建（重建）编码器再编码。
        // **创建时也用关键帧码率**：MFT 的峰值与 VBV 缓冲只在创建时设定（运行期改会
        // 插 IDR），用一个被面积上限压低的码率创建会把整场会话的峰值永久锁死。
        let create = if encoder_live {
            None
        } else {
            Some(EncodeCreate {
                factory: Arc::clone(&encoder_factory),
                width,
                height,
                bitrate_kbps: keyframe_bitrate_kbps.max(rates.bitrate_kbps),
                fps: rates.fps,
            })
        };
        // deferred 流水：重建编码器、或本帧要在线改码率/帧率之前，必须先把上一帧的挂起输出
        // 排空发出去——旧编码器/旧参数编出来的帧要用它自己的输出顺序送达，不能因重建被丢弃；
        // 已提交帧的统计口径也只能跟着它自己的元数据走。
        if deferred_active
            && !pending_metas.is_empty()
            && (create.is_some()
                || applied_rates.is_none_or(|applied| {
                    applied.bitrate_kbps != frame_rates.bitrate_kbps
                        || applied.fps != frame_rates.fps
                }))
        {
            let flush_rates = applied_rates.unwrap_or(rates);
            match flush_encoder(
                &mut worker,
                &mut events_rx,
                push_active,
                encode_reply_timeout,
                &out,
                &cancel,
                &mut pending_metas,
                &mut window,
                &mut seq,
                &last_keyframe_us,
                &encode_budget,
                &send_meter,
                &base_frame_sent,
                &latency_window,
                &mut pending_keyframe,
                &mut pending_encode,
                flush_rates,
            )
            .await
            {
                FlushOutcome::Drained => {}
                FlushOutcome::Stop => break,
                FlushOutcome::Failed => {
                    // 排空时编码器出错并已释放：按编码失败处理（下一帧重建）。
                    encoder_live = false;
                    push_active = false;
                    deferred_active = false;
                    prev_rgba = None;
                    sent_dims = None;
                    applied_rates = None;
                    pending_keyframe |= idr;
                    pending_encode |= force_encode && !idr;
                    continue;
                }
            }
            if create.is_some() && !pending_metas.is_empty() {
                // 马上要丢弃编码器重建，但排空超时仍有在飞帧：极端故障下的最后手段是丢弃
                // 这些已编码帧，但其中的关键帧/强制编码请求保留给重建后的第一帧。
                warn!("deferred 排空未完成即重建编码器，丢弃残余在飞帧");
                abandon_pending_metas(
                    &mut pending_metas,
                    &mut pending_keyframe,
                    &mut pending_encode,
                );
            }
            // 排空期间若有空包输出重新保留了请求，本帧要跟着升级。
            idr |= pending_keyframe;
            forced_encode |= pending_encode;
            frame_rates = pick_frame_rates(idr);
        }
        // 承诺一个 IDR：从这一刻起到它**写完**，外部来的重复关键帧请求都会被吸收
        // （见 [`IdrTracker`] / [`keyframe_request_is_redundant`]）。登记点必须在真正编码
        // **之前**——否则「已决定编码 IDR」到「出包」那十几毫秒里到达的请求会再插一个。
        // RAII 保证编码器创建失败/编码出错/空包这些 `continue` 路径自动销账。
        let mut idr_in_flight = idr.then(|| IdrInFlight::begin(Arc::clone(&idr_tracker)));
        let started = Instant::now();
        // 本帧的元数据（与输出按 FIFO 配对；deferred 模式下输出晚一帧才回来）。
        let mut meta = FrameMeta {
            display,
            codec,
            width,
            height,
            geometry_changed,
            capture_ts_us,
            capture_us,
            capture_wait_us,
            input_to_capture_us,
            input_to_change_us,
            changed_permille,
            enc_q_us,
            idr,
            forced_encode,
            submitted_at: started,
            ticket: 0,
            idr_in_flight: None,
        };
        // 推送模式：提交后立即返回，输出由编码线程在完成事件置位后经事件通道推回；
        // 没有逐帧等待预算/超时，本循环回到顶部继续接收下一采集帧或推送事件。
        if push_active {
            let ticket = next_ticket;
            next_ticket = next_ticket.wrapping_add(1);
            meta.ticket = ticket;
            meta.idr_in_flight = idr_in_flight.take();
            last_encode = Some(Instant::now());
            prev_rgba = if is_gpu {
                None
            } else {
                // CPU 回退帧送出后拿不回原始缓冲：拷一份保留去重基准（GPU 主路径不拷）。
                Some(frame.rgba.clone())
            };
            applied_rates = Some(frame_rates);
            pending_keyframe = false;
            pending_encode = false;
            if !worker.send_push_submit(ticket, frame, idr, frame_rates) {
                warn!("编码线程已退出（推送提交失败），重启编码线程");
                abandon_pending_metas(
                    &mut pending_metas,
                    &mut pending_keyframe,
                    &mut pending_encode,
                );
                encoder_live = false;
                push_active = false;
                deferred_active = false;
                prev_rgba = None;
                sent_dims = None;
                applied_rates = None;
                pending_keyframe |= idr;
                pending_encode |= force_encode && !idr;
                if !worker.restart() {
                    break;
                }
                continue;
            }
            pending_metas.push_back(meta);
            continue;
        }
        // deferred 流水：有更早的挂起帧才在本轮等它输出；没有（首帧）则只提交，留给下一帧
        // 的提交与它重叠。
        // deferred 流水：有更早的挂起帧、本帧要创建编码器（创建后才知道是否 deferred，交给
        // worker 按实际模式决定）或编码器声明了本拍内收集预算时才在本轮收集；预算为 0 且
        // 无挂起帧（首帧）保持旧行为「只提交」。
        let collect = if deferred_active || !encoder_live {
            CollectPlan::One
        } else {
            CollectPlan::None
        };
        // 编码（以及可选的创建/在线重配置）是阻塞调用，交给常驻 `rt-encode` 线程独占执行；
        // 整帧随工作项移入、随回执原样送回（独占持有）。`reconfig_and_encode` 与编码同一次
        // 阻塞调用。
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let work = EncodeWork {
            create,
            rates: frame_rates,
            frame: Some(frame),
            idr,
            collect,
            reply: reply_tx,
        };
        if !worker.send(work) {
            warn!("编码线程已退出，结束编码任务");
            break;
        }
        // 看门狗：线程可能挂死在驱动调用（NVENC 提交/收集等）里永不回执，没有超时整条
        // 编码任务就会永久停住、被控端不再出帧（见 [`ENCODE_REPLY_TIMEOUT`]）。`reply_rx`
        // 按值交给 `wait_encode_reply`：超时即丢弃接收端，旧线程的迟到回执将因发送失败被丢弃。
        let reply = match wait_encode_reply(reply_rx, encode_reply_timeout).await {
            EncodeWait::Reply(reply) => reply,
            EncodeWait::Closed(err) => {
                // 线程无回执（panic/退出）：按编码任务失败处理，丢弃基准并保留请求，换新线程。
                warn!(error = %err, "编码工作线程无响应，重启编码线程");
                if !pending_metas.is_empty() {
                    abandon_pending_metas(
                        &mut pending_metas,
                        &mut pending_keyframe,
                        &mut pending_encode,
                    );
                }
                encoder_live = false;
                push_active = false;
                deferred_active = false;
                prev_rgba = None;
                sent_dims = None;
                applied_rates = None;
                pending_keyframe |= idr;
                pending_encode |= force_encode && !idr;
                if !worker.restart() {
                    break;
                }
                continue;
            }
            EncodeWait::TimedOut(limit) => {
                // 超时（疑似驱动调用挂死）：与编码失败同口径——放弃本帧与全部在飞挂起元数据
                // 并保留它们的关键帧/强制编码请求，清空去重基准与已下发状态，重启编码线程；
                // 下一帧带 `create` 重建编码器并强制 IDR（见上方「编码线程看门狗」）。
                warn!(
                    timeout = ?limit,
                    idr,
                    deferred_active,
                    pending_frames = pending_metas.len(),
                    "编码线程超过看门狗时限未回执（疑似驱动调用挂死），放弃在飞帧并重启编码线程"
                );
                abandon_pending_metas(
                    &mut pending_metas,
                    &mut pending_keyframe,
                    &mut pending_encode,
                );
                encoder_live = false;
                push_active = false;
                deferred_active = false;
                prev_rgba = None;
                sent_dims = None;
                applied_rates = None;
                pending_keyframe |= idr;
                pending_encode |= force_encode && !idr;
                // 本帧的 IDR 承诺守卫还在局部：随分支结束由 `Drop` 销账一次（从未进入挂起
                // 元数据）；挂起元数据里的守卫也随 `abandon_pending_metas` 各自销账，不重叠。
                let _ = idr_in_flight.take();
                if !worker.restart() {
                    break;
                }
                continue;
            }
        };
        let EncodeReply {
            created,
            outputs,
            deferred,
            error,
            intra_refresh,
            frame,
            push,
        } = reply;
        deferred_active = deferred;
        push_active = push;
        if push {
            debug!("编码器启用事件推送输出（rt-encode 完成事件置位即推回，无逐帧等待预算）");
        }
        window.intra_refresh_active = intra_refresh;
        if let Some(created) = created {
            match created {
                Ok(info) => {
                    // C3：每次**成功创建**都算一次重建（含首建；几何未变时的首建也是从无到有）。
                    window.encoder_rebuilds = window.encoder_rebuilds.saturating_add(1);
                    window.encoder_info = info;
                    encoder_live = true;
                }
                Err(err) => {
                    // 创建失败：线程没有编码本帧，先销掉刚才承诺的 IDR（与旧实现「创建失败时
                    // 尚未登记 IDR」一致），再决定回退还是跳过本帧。
                    let _ = idr_in_flight.take();
                    // **只有编码器创建失败**才触发运行时回退（`H265 → H264 → Vp9`，每级一次）。
                    // 普通编码/在线重配置错误仍走下面的「丢弃编码器、下一帧重建」，否则一次
                    // 瞬时 GPU 故障就会把整场会话永久降级。
                    if let Some((next_codec, factory)) = fallback.next(codec) {
                        warn!(
                            error = %err,
                            from = ?codec,
                            to = ?next_codec,
                            "编码器创建失败，运行时回退 codec"
                        );
                        codec = next_codec;
                        encoder_factory = factory;
                        if codec == CodecId::Vp9 {
                            // 纯软件路径：4K 原生分辨率不可用，宽度上限就地回落到 1920，
                            // 这样紧接着的 CPU 帧不会先按旧上限编出一张 4K VP9。
                            max_encode_width_shared.store(MAX_ENCODE_WIDTH, Ordering::Relaxed);
                        }
                        // 先让主循环看到新 codec（下一拍切换采集/补丁/宽度），再把
                        // `CodecSelect` 走**画面车道**（`send_video`）：它因此排在旧 codec 的
                        // 最后一帧之后、新 codec 的 `ScreenConfig` 之前（见 `CodecSelect` 文档）。
                        fallback
                            .codec_state
                            .store(codec_to_u8(codec), Ordering::Relaxed);
                        if !send_video(&out, &cancel, SessionMessage::CodecSelect { codec }).await {
                            break;
                        }
                        pending_keyframe = true;
                        continue;
                    }
                    warn!(error = %err, "编码器创建失败，跳过本帧");
                    pending_keyframe |= idr;
                    pending_encode |= force_encode && !idr;
                    continue;
                }
            }
        }
        // 编码/重配置/提交/收集失败：编码线程已释放编码器，这里只记「需重建」，下一帧带
        // `create` 重建（几何未变，但 `pending_keyframe` 会强制关键帧）。
        if let Some(err) = error {
            warn!(error = %err, "画面编码失败，重建编码器");
            // deferred 模式：在飞的挂起帧输出随编码器释放一起丢失，把它们的关键帧/强制编码
            // 请求保留给重建后的下一帧（重建后的第一帧本来就是新的参考链起点）。
            if !pending_metas.is_empty() {
                abandon_pending_metas(
                    &mut pending_metas,
                    &mut pending_keyframe,
                    &mut pending_encode,
                );
            }
            encoder_live = false;
            push_active = false;
            deferred_active = false;
            prev_rgba = None;
            sent_dims = None;
            applied_rates = None;
            pending_keyframe |= idr;
            pending_encode |= force_encode && !idr;
            continue;
        }
        // 既没创建成功也没编码（编排侧状态与线程不一致的防御分支）：重建并保留请求。
        let Some(raw_frame) = frame else {
            warn!("编码线程未返回原始帧，重建编码器");
            encoder_live = false;
            push_active = false;
            prev_rgba = None;
            pending_keyframe |= idr;
            pending_encode |= force_encode && !idr;
            continue;
        };
        if deferred_active {
            // deferred 流水：本帧已提交，编码器会按提交顺序产出它的输出；本轮取回的
            // `outputs` 属于**更早**提交的帧，按 FIFO 与 `pending_metas` 配对发送。
            //
            // 保活水位与去重基准按「提交成功」推进：编码器已经消费了本帧（包括可能的空包），
            // 否则下一帧会因 `prev_rgba` 还停在上上帧而把同一画面重复编码一遍。
            last_encode = Some(Instant::now());
            prev_rgba = if is_gpu { None } else { Some(raw_frame.rgba) };
            applied_rates = Some(frame_rates);
            // 关键帧/强制编码请求已承诺给本帧：由它的元数据跟随真实输出兑现
            // （空包时 `EmitState::handle` 会按元数据重新保留请求）。
            pending_keyframe = false;
            pending_encode = false;
            // 本帧元数据（连同 IDR 在途守卫）先挂到队尾，再按 FIFO 配对 `outputs`：
            // `outputs` 通常是更早提交的帧（上一帧），但也可能包含**本帧**的输出（同步产出
            // 的缩放直通 / 引擎已完成的在飞帧被非阻塞补收）——按提交顺序 FIFO 配对即可。
            meta.idr_in_flight = idr_in_flight.take();
            pending_metas.push_back(meta);
            for packet in outputs {
                let Some(collected) = pending_metas.pop_front() else {
                    warn!("deferred 模式收到无对应提交帧的输出，丢弃");
                    break;
                };
                let mut emit = EmitState {
                    out: &out,
                    cancel: &cancel,
                    window: &mut window,
                    seq: &mut seq,
                    last_keyframe_us: &last_keyframe_us,
                    encode_budget: &encode_budget,
                    send_meter: &send_meter,
                    base_frame_sent: &base_frame_sent,
                    latency_window: &latency_window,
                    pending_keyframe: &mut pending_keyframe,
                    pending_encode: &mut pending_encode,
                };
                if !emit.handle(collected, packet, None).await {
                    break 'encode;
                }
            }
        } else {
            // 同步路径（既有行为完全不变）：`outputs` 至多一帧（本帧的编码结果）。
            let Some(packet) = outputs.into_iter().next() else {
                warn!("编码线程未返回编码结果，重建编码器");
                encoder_live = false;
                push_active = false;
                prev_rgba = None;
                pending_keyframe |= idr;
                pending_encode |= force_encode && !idr;
                continue;
            };
            // 编码器实例继续留在 `rt-encode` 线程上（`encoder_live` 保持 true）。
            // 任何一次成功的编码都推进保活水位（**包括空包**）：否则编码器持续吐空包时
            // 会变成每拍重试，保活间隔形同虚设。
            last_encode = Some(Instant::now());
            // GPU 帧没有 CPU 像素可留作去重基准；置 `None` 让下一帧照常编码。
            prev_rgba = if is_gpu { None } else { Some(raw_frame.rgba) };
            applied_rates = Some(frame_rates);
            if !packet.is_empty() {
                // 已真正产出非空编码包：`idr`/`forced` 的请求现在才算被兑现。
                pending_keyframe = false;
                pending_encode = false;
            }
            meta.idr_in_flight = idr_in_flight.take();
            let mut emit = EmitState {
                out: &out,
                cancel: &cancel,
                window: &mut window,
                seq: &mut seq,
                last_keyframe_us: &last_keyframe_us,
                encode_budget: &encode_budget,
                send_meter: &send_meter,
                base_frame_sent: &base_frame_sent,
                latency_window: &latency_window,
                pending_keyframe: &mut pending_keyframe,
                pending_encode: &mut pending_encode,
            };
            if !emit.handle(meta, packet, None).await {
                break;
            }
        }
    }
    // 收尾 flush：任务队列正常关闭（会话未取消）时，把最后一帧还挂在编码器里的输出取回并
    // 按它的元数据发送，不丢帧；取消/写任务已退出时直接丢弃（编码器对象随线程关闭回收）。
    if deferred_active && !pending_metas.is_empty() && !cancel.is_cancelled() {
        let flush_rates = applied_rates.unwrap_or(EncodeRates {
            bitrate_kbps: 0,
            fps: 0,
            scale: 1.0,
        });
        let flushed = tokio::time::timeout(
            DEFERRED_EXIT_FLUSH_TIMEOUT,
            flush_encoder(
                &mut worker,
                &mut events_rx,
                push_active,
                encode_reply_timeout,
                &out,
                &cancel,
                &mut pending_metas,
                &mut window,
                &mut seq,
                &last_keyframe_us,
                &encode_budget,
                &send_meter,
                &base_frame_sent,
                &latency_window,
                &mut pending_keyframe,
                &mut pending_encode,
                flush_rates,
            ),
        )
        .await;
        match flushed {
            Ok(FlushOutcome::Drained) if pending_metas.is_empty() => {}
            Ok(FlushOutcome::Drained) => {
                warn!(
                    remaining = pending_metas.len(),
                    "编码任务收尾 flush 超时，仍有挂起帧未取回"
                );
            }
            Ok(FlushOutcome::Failed) => warn!("编码任务收尾 flush 失败，丢弃挂起帧"),
            Ok(FlushOutcome::Stop) => {}
            Err(_) => warn!("编码任务收尾 flush 超时，丢弃挂起帧"),
        }
    }
    pending_metas.clear();
    // 收尾：关掉工作通道，让 `rt-encode` 线程读到通道关闭后退出并回收（此刻没有在途工作项
    // ——循环只在收到回执/超时/跳过之后才回到 `rx.recv()`）。若线程仍阻塞在编码调用里，
    // `shutdown` 只给它很短窗口后受控分离（返回后因通道关闭自行退出）；若本任务被 abort 在
    // 等待回执处，`worker` 随 future 丢弃，同样关闭通道并分离线程。
    worker.shutdown();
}

/// 先在线重配置码率/帧率（若与编码器当前值不同），再编码。
///
/// **绝不重建编码器**：重建会强制 IDR，闭环每秒动一次就是每秒一个关键帧。几何不变时
/// `set_bitrate` / `set_fps` 走 vendor 补丁 6（`vpx_codec_enc_config_set`）。
///
/// # Errors
/// libvpx 拒绝重配置或编码失败时返回 [`RemoteError::Encode`]（调用方丢弃编码器、下一帧重建）。
pub(super) fn reconfig_and_encode(
    enc: &mut dyn VideoEncoderApi,
    rates: &EncodeRates,
    frame: &RawFrame,
    force: bool,
) -> RemoteResult<EncodedVideo> {
    // 诊断：把「在线重配置」与「真正编码」分开计时。正常 NVENC 1080p 的编码应在几毫秒；
    // 持续几十毫秒时，这个拆解能区分是 `nvEncReconfigureEncoder` 慢，还是 encode 本身
    // （CPU 输入回读/转换、GPU 上下文争用）。
    let reconfig_started = std::time::Instant::now();
    apply_online_rates(enc, rates)?;
    let reconfig_us = reconfig_started.elapsed().as_micros();
    let encode_started = std::time::Instant::now();
    // CPU 帧走 trait 默认实现（= `encode`）；GPU 帧由平台实现覆盖。
    let result = enc.encode_frame(frame, force);
    let encode_us = encode_started.elapsed().as_micros();
    if encode_us >= 20_000 || reconfig_us >= 20_000 {
        debug!(
            reconfig_us,
            encode_us,
            gpu_input = frame.gpu.is_some(),
            width = frame.width,
            height = frame.height,
            "慢帧编码拆解"
        );
    }
    result
}

/// 把一帧画面消息投给出站写任务，**绝不丢弃**。
///
/// 画面帧一旦编码就不能丢（参考链），故这里 `send().await` 直到画面队列腾空；背压由编码任务
/// 之前的「跳过采集」出口消化（见 [`encode_loop`]）。返回 `false` 表示会话正在收尾
/// （取消触发或写任务已结束），编码任务据此退出。
pub(super) async fn send_video(
    out: &mpsc::Sender<SessionFrame>,
    cancel: &CancellationToken,
    msg: SessionMessage,
) -> bool {
    tokio::select! {
        biased;
        () = cancel.cancelled() => false,
        res = out.send(SessionFrame::screen(msg)) => res.is_ok(),
    }
}
