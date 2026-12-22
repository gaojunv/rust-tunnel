use super::*;
use crate::migrate::MigrateHandle;

/// 等待 `Hello` 的超时。
pub(super) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// 等待控制器 `CodecOffer` 的超时。
///
/// 控制器在握手完成后**立刻**发 offer，正常路径下这个等待几乎不耗时。超时是防御性的：
/// 对端实现异常（或将来某个控制器忘了发）时不能永久卡住，回退 VP9 继续会话。版本硬相等已经
/// 把老对端挡在握手阶段，所以这里不需要兼容分支，只需要「不永久挂起」。
pub(super) const CODEC_OFFER_TIMEOUT: Duration = Duration::from_secs(5);

/// 被控端读半边类型（协商与主循环共用）。
pub(super) type SessionReader = FramedRead<tokio::io::ReadHalf<BoxDuplex>, SessionCodec>;

/// 协商阶段等待 offer 的结果。
pub(super) enum CodecOfferOutcome {
    /// 收到了控制器的能力声明与偏好请求。
    Offer {
        /// 控制器是否支持 H.264 解码。
        h264: bool,
        /// 控制器是否支持 VP9 解码。
        vp9: bool,
        /// 控制器是否支持 H.265/HEVC 解码。
        h265: bool,
        /// 控制器的 H.265 解码器是否支持 4:4:4 码流。
        h265_444: bool,
        /// 控制器本会话是否**请求文字优先 4:4:4**（被控端只按 `allow_444` 决定是否放行）。
        want_444: bool,
    },
    /// 等待超时，调用方回退 VP9。
    Timeout,
    /// 对端在协商完成前关闭连接（按非主动结束处理）。
    Closed,
}

/// 协商结果：线上 `CodecId` + 是否使用 HEVC 4:4:4 profile。
///
/// HEVC 4:4:4 仍以 `CodecId::H265` 上线（控制器按码流 SPS 自动切 AYUV 解码输出），
/// `h265_444` 只决定被控端创建「4:4:4 profile」还是默认 Main 4:2:0 编码器。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CodecChoice {
    /// 线上 codec。
    pub(super) codec: CodecId,
    /// 是否用 HEVC 4:4:4 profile 编码（仅 `codec == H265` 时可能为 `true`）。
    pub(super) h265_444: bool,
}

impl CodecChoice {
    /// 普通（4:2:0）选择。
    pub(super) const fn plain(codec: CodecId) -> Self {
        Self {
            codec,
            h265_444: false,
        }
    }
}

/// 把支持 H.265 4:4:4 的工厂包装成「每次 `create` 都产出 4:4:4 编码器」的工厂。
///
/// 协商到 HEVC 4:4:4 时用它替换普通 H.265 工厂交给 `encode_loop`：`encode_loop` 与回退链
/// （H265 → H264 → Vp9）完全无感知；创建 4:4:4 编码器失败会走既有回退链，回到 H.264/VP9
/// 的普通工厂（`EncodeFallback` 持有的是原工厂）。
#[derive(Debug)]
pub(super) struct H265444EncoderFactory {
    pub(super) inner: Arc<dyn VideoEncoderFactory>,
}

impl VideoEncoderFactory for H265444EncoderFactory {
    fn codec(&self) -> CodecId {
        CodecId::H265
    }

    fn create(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        self.inner
            .create_h265_444(width, height, target_bitrate_kbps, max_fps)
    }

    fn supports_h265_444(&self) -> bool {
        true
    }
}

/// 纯函数：根据控制器的 offer、被控端编码能力与允许开关选 codec（以及是否 HEVC 4:4:4）。
///
/// `offer` 是 `(h264, vp9, h265, h265_444, want_444)` 五元组，顺序重要。职责分离后
/// **偏好只由控制端请求**（`h265` / `h265_444` / `want_444`），**被控端只保留允许/上限**
/// （`allow_444` 与本端工厂能力）。规则：
/// - `want_444 && allow_444`（控制端请求文字优先且被控端允许）时：
///   - `h265 && h265_444 && 本端有 HEVC 4:4:4 编码器` → H.265 4:4:4（硬件 HEVC 4:4:4，
///     文字不子采样且不占 CPU）；**它压过软件 VP9**；
///   - 否则 `vp9` → VP9（4:4:4 软件兜底）；
///   - 否则落回下面的普通规则（不把会话逼死）。
/// - `h265 && 本端有 H.265 编码器` → H.265（4:2:0）；
/// - `h264 && 本端有 H.264 编码器` → H.264；
/// - 否则 VP9。超时/关闭（`None`）同样回退 VP9。
///
/// 4:4:4 分支里 `h265` 必须为真：控制端已经通过 `h265`/`h265_444` 表达「不想/不能要 HEVC」，
/// 只在 `h265_444` 上为真不足以选 HEVC 4:4:4。除 4:4:4 分支外，`offer.vp9` 不参与判断：
/// VP9 解码是内置实现，它是双方唯一都必定具备的兜底 codec。
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "五个 offer 位 + 三个本端能力位 + 一个允许开关就是协商矩阵的全部输入，拆结构体只会掩盖优先级顺序"
)]
#[must_use]
pub(super) fn choose_codec(
    offer: Option<(bool, bool, bool, bool, bool)>,
    has_h264_encoder: bool,
    has_h265_encoder: bool,
    has_h265_444_encoder: bool,
    allow_444: bool,
) -> CodecChoice {
    let Some((h264, vp9, h265, h265_444, want_444)) = offer else {
        return CodecChoice::plain(CodecId::Vp9);
    };
    if want_444 && allow_444 {
        if h265 && h265_444 && has_h265_444_encoder {
            return CodecChoice {
                codec: CodecId::H265,
                h265_444: true,
            };
        }
        if vp9 {
            return CodecChoice::plain(CodecId::Vp9);
        }
    }
    if h265 && has_h265_encoder {
        return CodecChoice::plain(CodecId::H265);
    }
    if h264 && has_h264_encoder {
        return CodecChoice::plain(CodecId::H264);
    }
    CodecChoice::plain(CodecId::Vp9)
}

/// 读出控制器的 `CodecOffer`（见 [`CodecOfferOutcome`]）。
///
/// 协商发生在加密装上之后、会话主循环之前。窗口内收到的 `Heartbeat` 要正常应答——控制器的
/// 首个心跳 tick 立即到期，可能在 offer 之后紧跟着到达。其它消息在这个极短窗口里没有意义，
/// 只记日志忽略（真实控制器在握手后**立刻**发 offer，TCP 保序保证它排在帧与输入之前）。
pub(super) async fn read_codec_offer(
    reader: &mut SessionReader,
    queues: &OutboundQueues,
    cancel: &CancellationToken,
    offer_timeout: Duration,
) -> RemoteResult<CodecOfferOutcome> {
    let deadline = sleep(offer_timeout);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(RemoteError::Cancelled),
            () = &mut deadline => return Ok(CodecOfferOutcome::Timeout),
            incoming = reader.next() => match incoming {
                Some(Ok(frame)) => match frame.message {
                    SessionMessage::CodecOffer {
                        h264,
                        vp9,
                        h265,
                        h265_444,
                        want_444,
                    } => {
                        return Ok(CodecOfferOutcome::Offer {
                            h264,
                            vp9,
                            h265,
                            h265_444,
                            want_444,
                        });
                    }
                    SessionMessage::Heartbeat { .. } => {
                        // t2 = 收到时刻、t3 = 发出时刻（都是本端单调时钟）。两者之间只隔一条
                        // 入队，故差值通常只有微秒级——它反映的是本端处理时延。
                        queues
                            .enqueue_ctrl(
                                cancel,
                                SessionFrame::control(SessionMessage::HeartbeatAck {
                                    t2_us: crate::clock::now_us(),
                                    t3_us: crate::clock::now_us(),
                                }),
                            )
                            .await?;
                    }
                    other => debug!(?other, "编解码协商阶段收到未处理消息，忽略"),
                },
                Some(Err(err)) => return Err(RemoteError::Codec(err.to_string())),
                None => return Ok(CodecOfferOutcome::Closed),
            }
        }
    }
}

/// 明文回一条拒绝的 `HelloAck`。
pub(super) async fn reject_handshake<W>(writer: &mut FramedWrite<W, SessionCodec>, reason: &str)
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let ack = SessionFrame::control(SessionMessage::HelloAck {
        accepted: false,
        reason: Some(reason.to_owned()),
        displays: Vec::new(),
        x25519_pub: Vec::new(),
        // 拒绝路径无临时公钥可绑定，MAC 留空。
        hmac_ack: Vec::new(),
    });
    if writer.send(ack).await.is_err() {
        debug!("拒绝应答发送失败");
    }
}

/// 被控端会话建立阶段的产物（握手/鉴权/密钥交换/编解码协商/音频能力上报/写任务启动）。
///
/// 这些状态在协商完成时一次性交出：主循环据此进入采集/编码/注入/心跳循环，不再关心
/// 明文握手与能力协商细节。
pub(super) struct EstablishedSession {
    /// 会话读半边（已装上接收方向加密）。
    pub(super) reader: SessionReader,
    /// 分档出站队列（写任务独占接收端）。
    pub(super) queues: OutboundQueues,
    /// 初始显示器列表（写入 `HelloAck` 的那一份）。
    pub(super) displays: Vec<DisplayInfo>,
    /// 协商选中的线上 codec。
    pub(super) codec: CodecId,
    /// 控制器 offer 的五元组（超时/回退时为 `None`），供运行时回退链判断。
    pub(super) offer: Option<(bool, bool, bool, bool, bool)>,
    /// 协商选中的编码器工厂。
    pub(super) encoder_factory: Arc<dyn VideoEncoderFactory>,
    /// 音频启停监督任务的开关通道（无音频源/仅文件传输时 `None`）。
    pub(super) audio_enabled_tx: Option<watch::Sender<bool>>,
    /// 本会话的有效编码宽度上限（像素）。
    pub(super) max_encode_width: u32,
    /// 是否处于原生分辨率路径。
    pub(super) native_active: bool,
    /// 与编码任务共享的编码宽度上限槽。
    pub(super) max_encode_width_shared: Arc<AtomicU32>,
    /// 出站写任务句柄。
    pub(super) writer_task: tokio::task::JoinHandle<()>,
    /// 会话内路径迁移运行时（原样透传，供主循环事件分支使用）。
    pub(super) migration: Option<Arc<MigrateRuntime>>,
    /// 迁移句柄（写任务据此切写方向；主循环迁移分支也用）。
    pub(super) mig_handle: Option<MigrateHandle>,
    /// 迁移事件发送端（交给写任务）。
    pub(super) mig_evt_tx: Option<mpsc::UnboundedSender<MigrateEvent>>,
    /// 迁移事件接收端（主循环消费）。
    pub(super) mig_evt_rx: Option<mpsc::UnboundedReceiver<MigrateEvent>>,
    /// 迁移状态机（`migration` 为 `None` 时不存在）。
    pub(super) machine: Option<MigrateMachine>,
    /// 迁移驱动节拍定时器。
    pub(super) migrate_tick: Option<tokio::time::Interval>,
    /// IDR 在途/刚写出观测点（编码任务、写任务、主循环共享）。
    pub(super) idr_tracker: Arc<IdrTracker>,
    /// 延迟诊断共享窗口。
    pub(super) latency_window: Arc<std::sync::Mutex<LatencyWindow>>,
}

/// 会话建立阶段的结果：要么进入主循环，要么在协商阶段就已正常收尾。
pub(super) enum SessionSetup {
    /// 握手、鉴权与编解码协商均已完成。
    Ready(Box<EstablishedSession>),
    /// 协商阶段正常结束（取消或对端在协商前关闭连接），调用方直接返回该 `SessionEnd`。
    Ended(SessionEnd),
}

/// 握手 → 鉴权 → 密钥交换 → 出站写任务 → 编解码协商 → 音频能力上报。
///
/// 语义与原 `run_controlled_inner` 开头逐行一致；`migration` 为 `None` 时不建迁移通道与
/// 定时器，也不包装流。协商阶段被取消或对端在 `CodecOffer` 前关闭按正常结束返回
/// [`SessionSetup::Ended`]。
///
/// # Errors
/// 握手超时/版本不符/鉴权失败、编解码协商前的 IO 或密钥派生失败时返回对应 [`RemoteError`]。
#[expect(
    clippy::too_many_lines,
    reason = "握手 → 鉴权 → 密钥交换 → 写任务 → 编解码协商 → 音频上报是一条线性建立流程，拆开反而打散顺序依赖"
)]
pub(super) async fn establish_session(
    duplex: BoxDuplex,
    config: &ControlledConfig,
    screen: &Arc<dyn ScreenSource>,
    cancel: &CancellationToken,
    migration: Option<Arc<MigrateRuntime>>,
) -> RemoteResult<SessionSetup> {
    // 迁移包装：只有调用方给了运行时（会话确实跑在中继上）才启用；否则原样使用。
    let (duplex, mig_handle) = match migration.as_ref() {
        Some(rt) => {
            let (wrapped, handle) = MigratableDuplex::new(duplex, rt.role);
            (Box::new(wrapped) as BoxDuplex, Some(handle))
        }
        None => (duplex, None),
    };
    // 分片帧流适配层：包在迁移包装的**外层**——迁移只切换其下方的字节流（读/写半），
    // 分片编号、重组器与重排状态在会话内保持连续，对迁移透明。写侧的 flush 只到入队，
    // 迁移屏障帧（PathFrozen）切写前由 `writer_loop` 经 `chunk_drain` 等旧流真正排空。
    let chunk_stream = crate::chunk_stream::ChunkStream::new(
        duplex,
        crate::chunk_stream::ChunkStreamConfig::for_controlled(),
    )?;
    let chunk_drain = chunk_stream.drain_handle();
    let duplex = Box::new(chunk_stream) as BoxDuplex;
    let (read_half, write_half) = tokio::io::split(duplex);
    let mut reader = FramedRead::new(read_half, SessionCodec::new());
    let mut writer = FramedWrite::new(write_half, SessionCodec::new());

    // 会持续更新（显示器热插拔/分辨率变化），故必须是 `mut`。
    let displays = screen.displays();

    // 1) 读 Hello 并鉴权（明文）。
    let hello = match timeout(HANDSHAKE_TIMEOUT, reader.next()).await {
        Ok(Some(Ok(frame))) => frame,
        Ok(Some(Err(err))) => return Err(RemoteError::Codec(err.to_string())),
        Ok(None) => return Err(RemoteError::Handshake("对端在握手前关闭连接".to_owned())),
        Err(_) => return Err(RemoteError::Handshake("等待 Hello 超时".to_owned())),
    };
    let SessionMessage::Hello {
        session_id,
        proto_version,
        controller_name,
        nonce,
        hmac,
        x25519_pub,
    } = hello.message
    else {
        return Err(RemoteError::Handshake(format!(
            "期望 Hello，实得 {:?}",
            hello.message
        )));
    };

    // 版本与 session 一致性检查；不通过则明文拒绝。
    if proto_version != SESSION_PROTO_VERSION || session_id != config.session_id {
        let reason = format!("握手参数不匹配（proto={proto_version}, session={session_id}）");
        reject_handshake(&mut writer, &reason).await;
        return Err(RemoteError::Handshake(reason));
    }

    // 鉴权：常数时间比对 HMAC；失败/过期/重放一律拒绝并记原因。
    // 拿住返回的 `PendingSession`——它的 token 还要进 KDF 做密钥交换认证。
    let pending =
        match config
            .pending
            .authorize(&session_id, &controller_name, &nonce, &x25519_pub, &hmac)
        {
            Ok(pending) => pending,
            Err(err) => {
                let reason = format!("鉴权失败: {err}");
                warn!(session = %session_id, %reason, "被控端拒绝会话");
                reject_handshake(&mut writer, &reason).await;
                return Err(RemoteError::Auth(reason));
            }
        };

    // 迁移 `conn_id` 由会话 token 派生；被控端**只有这里**持有 token（`authorize` 返回的 pending
    // 会话）。填入运行时供建立任务读取；重复调用无害（`OnceLock` 只保留第一次）。
    if let Some(rt) = migration.as_ref() {
        rt.set_token(&pending.token);
    }

    // 2) 生成临时密钥并回 HelloAck（明文），随后装上加密。
    let keypair = EphemeralKeyPair::generate();
    let responder_pub = keypair.public_bytes().to_vec();
    // 用 token 对自己的临时公钥做 MAC：控制器据此拒绝被中继方替换过的 `x25519_pub`。
    let hmac_ack = ack_mac(
        &pending.token,
        &config.session_id,
        &responder_pub,
        &x25519_pub,
    );
    let ack = SessionFrame::control(SessionMessage::HelloAck {
        accepted: true,
        reason: None,
        displays: displays.clone(),
        x25519_pub: responder_pub,
        hmac_ack,
    });
    writer.send(ack).await?;

    let shared = keypair.diffie_hellman(&x25519_pub)?;
    let initiator_pub: [u8; 32] = x25519_pub
        .as_slice()
        .try_into()
        .map_err(|_| RemoteError::Auth("Hello 的 X25519 公钥长度非法".to_owned()))?;
    let keys = derive_session_keys(
        &pending.token,
        &shared,
        &config.session_id,
        &initiator_pub,
        &keypair.public_bytes(),
        false,
    );
    reader.decoder_mut().set_cipher(Cipher::new(keys.recv)?);
    writer.encoder_mut().set_cipher(Cipher::new(keys.send)?);
    debug!(session = %config.session_id, "被控端会话已加密");

    // 出站写任务：独占写半边。会话 `select!` 循环只把帧投进分档队列，**不再在分支里 await 写**
    // ——否则写侧被背压卡住时（对端停读、中继停走），输入/心跳分支完全得不到轮询，形成队头阻塞。
    // 协商阶段的 `HeartbeatAck` / `CodecSelect` 也走这些队列，故先把它起来。
    let (queues, receivers) = OutboundQueues::new();
    // 迁移状态机（纯状态机，无 I/O）与「建立任务 / 写任务 → 会话循环」的事件通道。
    // `migration` 为 `None` 时两者都不存在：不建通道意味着事件分支永不就绪，也没有额外唤醒。
    let machine = migration
        .as_ref()
        .map(|rt| MigrateMachine::new(rt.role, rt.timing.clone()));
    let (mig_evt_tx, mig_evt_rx) = if migration.is_some() {
        let (tx, rx) = mpsc::unbounded_channel::<MigrateEvent>();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    // 迁移驱动节拍：被控端不主动发起，只用来判各等待态的超时。
    let migrate_tick = migration.as_ref().map(|_| {
        let mut tick = interval_at(Instant::now() + MIGRATE_TICK, MIGRATE_TICK);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        tick
    });
    // IDR 在途/刚写出的共享观测点：编码任务登记、写任务销账、会话循环据此吸收重复的
    // 关键帧请求（见 [`keyframe_request_is_redundant`]）。只在本端参与调度，**不上线**。
    let idr_tracker = IdrTracker::new();
    // 诊断：主循环 / 编码任务 / 写任务共写一份延迟窗口，由主循环每秒取走并打一行汇总
    // （见 `crate::latency`）。未开延迟诊断时只有一次 `enabled()` 判断。
    let latency_window: Arc<std::sync::Mutex<LatencyWindow>> =
        Arc::new(std::sync::Mutex::new(LatencyWindow::new()));
    let writer_task = tokio::spawn(writer_loop(
        writer,
        receivers,
        cancel.clone(),
        Some(Arc::clone(&latency_window)),
        Some(Arc::clone(&idr_tracker)),
        // 迁移句柄：写任务据此在屏障帧（本端是 `PathFrozen`）落旧流之后切换写方向。
        mig_handle.clone(),
        mig_evt_tx.clone(),
        // 分片帧流的排空句柄：屏障帧写完先等旧流真正排空，再切写方向。
        Some(chunk_drain),
    ));

    // 2.5) 编解码协商：**必须先拿到 `CodecOffer` 才能开始采集/编码**——否则首帧可能用了控制器
    // 解不了的 codec，只能靠后来请求关键帧重来。控制器在握手后立刻发它；超时回退 VP9（
    // 见 [`CODEC_OFFER_TIMEOUT`]），对端在协商前关连接按正常结束处理。
    let outcome = match read_codec_offer(&mut reader, &queues, cancel, CODEC_OFFER_TIMEOUT).await {
        Ok(outcome) => outcome,
        Err(RemoteError::Cancelled) => {
            return Ok(SessionSetup::Ended(SessionEnd {
                reason: "用户中断".to_owned(),
                deliberate: true,
            }));
        }
        Err(err) => return Err(err),
    };
    let offer = match outcome {
        CodecOfferOutcome::Offer {
            h264,
            vp9,
            h265,
            h265_444,
            want_444,
        } => Some((h264, vp9, h265, h265_444, want_444)),
        CodecOfferOutcome::Timeout => {
            warn!(
                timeout = ?CODEC_OFFER_TIMEOUT,
                "等待 CodecOffer 超时，回退 VP9"
            );
            None
        }
        CodecOfferOutcome::Closed => {
            return Ok(SessionSetup::Ended(SessionEnd {
                reason: "对端在编解码协商前关闭连接".to_owned(),
                deliberate: false,
            }));
        }
    };
    let choice = choose_codec(
        offer,
        config.h264_encoder_factory.is_some(),
        config.h265_encoder_factory.is_some(),
        config
            .h265_encoder_factory
            .as_ref()
            .is_some_and(|factory| factory.supports_h265_444()),
        config.allow_444,
    );
    let codec = choice.codec;
    // 按协商结果取编码器工厂。`choose_codec` 只在对应工厂存在时才返回该硬件 codec；这里仍是
    // 防御性检查（不 panic），缺失时给出明确的平台错误而不是静默换 codec。
    let encoder_factory: Arc<dyn VideoEncoderFactory> = if choice.h265_444 {
        let inner = config.h265_encoder_factory.clone().ok_or_else(|| {
            RemoteError::Platform("协商选择了 H.265 4:4:4，但本端没有 H.265 编码器工厂".to_owned())
        })?;
        Arc::new(H265444EncoderFactory { inner })
    } else {
        match codec {
            CodecId::H265 => config.h265_encoder_factory.clone().ok_or_else(|| {
                RemoteError::Platform("协商选择了 H.265，但本端没有编码器工厂".to_owned())
            })?,
            CodecId::H264 => config.h264_encoder_factory.clone().ok_or_else(|| {
                RemoteError::Platform("协商选择了 H.264，但本端没有编码器工厂".to_owned())
            })?,
            CodecId::Vp9 => vp9_encoder_factory(),
        }
    };
    queues
        .enqueue_ctrl(
            cancel,
            SessionFrame::control(SessionMessage::CodecSelect { codec }),
        )
        .await?;
    info!(
        "编解码协商完成（被控端） codec={codec:?} h265_444={}",
        choice.h265_444
    );

    // 2.6) 音频：协商完成后先上报一次能力（控制端的扬声器按钮据此可用/置灰），并按需启动
    // 监督任务。放在 `CodecSelect` **之后**是刻意的：现有单测与会话契约都以「协商后第一帧是
    // CodecSelect」为准。**绝不在这里开始采集**——只有控制端发 `SetAudioEnabled{true}` 才采。
    let audio_enabled_tx = if config.mode == RemoteMode::FileTransfer {
        let state = AudioState::unavailable("仅文件传输会话不转发声音");
        queues
            .enqueue_ctrl(cancel, SessionFrame::control(state.to_message()))
            .await?;
        config.stats.report(SessionStats::Audio(state));
        None
    } else if let Some(source) = config.audio.as_ref() {
        let mut state = source.capability();
        if !config.audio_allowed.load(Ordering::Relaxed) {
            state.available = false;
            state.reason = Some("本机已停止转发声音".to_owned());
        }
        state.enabled = false;
        queues
            .enqueue_ctrl(cancel, SessionFrame::control(state.to_message()))
            .await?;
        config.stats.report(SessionStats::Audio(state));
        Some(spawn_audio_supervisor(
            Arc::clone(source),
            queues.ctrl_sender(),
            queues.audio_sender(),
            Arc::clone(&config.audio_allowed),
            config.stats.clone(),
            cancel.clone(),
        ))
    } else {
        let state = AudioState::unavailable("本机不支持音频采集");
        queues
            .enqueue_ctrl(cancel, SessionFrame::control(state.to_message()))
            .await?;
        config.stats.report(SessionStats::Audio(state));
        None
    };

    // 本会话的**有效编码宽度上限**：起步按非原生（1920）——只有控制端经 `SetQuality` 显式选
    // 「原生」档且本端 `allow_native_resolution` 允许时才放宽到 3840（见 `handle_set_quality`
    // 与 [`effective_max_encode_width`]）。采集侧也按它预缩放——采集实现必须与编码循环用
    // 同一个值，否则补丁/全帧两条路径的尺寸会差一档。
    let max_encode_width = effective_max_encode_width(codec, false);
    let native_active = max_encode_width > MAX_ENCODE_WIDTH;
    screen.set_max_encode_width(max_encode_width);
    // 画质档位（`SetQuality`）可在会话中切到「原生」/切回，编码宽度上限随之变化。
    // 编码任务与采集侧必须用同一个值，故共享一个原子槽由主循环写入、编码任务每帧读取。
    let max_encode_width_shared = Arc::new(AtomicU32::new(max_encode_width));
    info!("编码宽度上限（被控端） max_width={max_encode_width} native={native_active}");

    Ok(SessionSetup::Ready(Box::new(EstablishedSession {
        reader,
        queues,
        displays,
        codec,
        offer,
        encoder_factory,
        audio_enabled_tx,
        max_encode_width,
        native_active,
        max_encode_width_shared,
        writer_task,
        migration,
        mig_handle,
        mig_evt_tx,
        mig_evt_rx,
        machine,
        migrate_tick,
        idr_tracker,
        latency_window,
    })))
}
