//! 控制器主循环的阶段拆分：会话装配/协商、收尾、画面包与补丁处理、QoS 反馈与无帧看门狗。
//!
//! 这里只承载 [`run_controller_inner`](super::run_controller_inner) 的私有辅助逻辑；
//! 所有拆分都保持原 `select!` 分支内的执行顺序与语义不变。

use super::decode::{decode_loop, DecodeJob, DecodeNotice, DecodeQueue, DecodeShared, PushOutcome};
use super::keyframe::{
    dispatch_keyframe_request, ChainGate, FreezeAction, FreezeWatchdog, KeyframeGate,
    FREEZE_ABORT_REASON,
};
use super::rate::{
    feed_bandwidth_sample, feedback_bandwidth_fields, loss_sample, transport_delta, QosSampler,
};
use super::{
    apply_path_report, codec_offer, ControllerConfig, BYE_TIMEOUT, HANDSHAKE_TIMEOUT,
    URGENT_BACKLOG_FRAMES, URGENT_FEEDBACK_MIN_INTERVAL,
};
use crate::auth::verify_ack_mac;
use crate::clock::now_us;
use crate::crypto::{derive_session_keys, Cipher};
use crate::error::{RemoteError, RemoteResult};
use crate::latency::{self, Side};
use crate::migrate::{
    apply_migration_actions, MigratableDuplex, MigrateAction, MigrateEvent, MigrateHandle,
    MigrateMachine, MigrateRuntime,
};
use crate::outbound::{send_cancellable, writer_loop, OutboundQueues};
use crate::reliable::{ReliableMetrics, ReliableSnapshot};
use crate::screen::FrameSink;
use crate::session::{
    CodecId, ControllerHandshake, RegionRect, SessionCodec, SessionEnd, SessionFrame,
    SessionMessage, MAX_REGION_RECTS, VIDEO_FLAG_KEYFRAME,
};
use crate::stats::{KeyframeReason, SessionStats};
use crate::transfer::TransferHub;
use crate::transport::{BoxDuplex, TransportPath};
use crate::video::MAX_FRAME_DIM;
use futures_util::StreamExt as _;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{timeout, Instant};
use tokio_util::codec::{FramedRead, FramedWrite};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// 会话装配完成、进入主循环前的全部上下文。
pub(super) struct ControllerSetup {
    /// 出站队列（与写任务共享同一组通道）。
    pub(super) queues: OutboundQueues,
    /// 会话帧读半边（已包分片帧流适配层并装好加密）。
    pub(super) reader: FramedRead<tokio::io::ReadHalf<BoxDuplex>, SessionCodec>,
    /// 写任务句柄（收尾时发 `Bye` 并回收）。
    pub(super) writer_task: tokio::task::JoinHandle<()>,
    /// 待解码队列（主循环投递、解码任务消费）。
    pub(super) decode_queue: Arc<DecodeQueue>,
    /// 主循环与解码任务共享的原子读数。
    pub(super) decode_shared: Arc<DecodeShared>,
    /// 解码任务句柄（收尾时先停它再 `on_closed`）。
    pub(super) decode_task: tokio::task::JoinHandle<()>,
    /// 解码任务 → 主循环的通知接收端。
    pub(super) notice_rx: mpsc::UnboundedReceiver<DecodeNotice>,
    /// 循环自己保留的通知发送端（`recv()` 因此不会返回 `None`）。
    pub(super) notice_tx: mpsc::UnboundedSender<DecodeNotice>,
    /// 迁移状态机（无迁移运行时为 `None`）。
    pub(super) machine: Option<MigrateMachine>,
    /// 迁移事件发送端（写任务/动作执行回传事件）。
    pub(super) mig_evt_tx: Option<mpsc::UnboundedSender<MigrateEvent>>,
    /// 迁移事件接收端（主循环消费）。
    pub(super) mig_evt_rx: Option<mpsc::UnboundedReceiver<MigrateEvent>>,
    /// 迁移包装层句柄（路径/可靠层切换用）。
    pub(super) mig_handle: Option<MigrateHandle>,
    /// 初始选中的显示器（优先主显示器，否则第一台）。
    pub(super) selected_display: u32,
}

/// 装配控制器会话：迁移/分片适配、握手与加密、CodecOffer、写任务与解码任务。
///
/// 返回 `Ok(None)` 表示 `CodecOffer` 发送期间被取消（调用方按「用户中断」正常收尾）。
pub(super) async fn setup_controller_session(
    duplex: BoxDuplex,
    config: &ControllerConfig,
    handshake: ControllerHandshake,
    sink: &Arc<dyn FrameSink>,
    cancel: &CancellationToken,
    migration: Option<&Arc<MigrateRuntime>>,
) -> RemoteResult<Option<ControllerSetup>> {
    // 迁移包装：新旧流的切换由包装内部在各自的 poll 里应用，外层 `tokio::io::split` 保持不变
    // （嵌套 split 安全；读/写半仍各归 `FramedRead` / `writer_loop` 独占）。
    let (duplex, mig_handle) = match migration {
        Some(rt) => {
            let (wrapped, handle) = MigratableDuplex::new(duplex, rt.role);
            (Box::new(wrapped) as BoxDuplex, Some(handle))
        }
        None => (duplex, None),
    };
    // 分片帧流适配层：包在迁移包装的**外层**——迁移只切换其下方的字节流（读/写半），
    // 分片编号、重组器与重排状态在会话内保持连续，对迁移透明。写侧的 flush 只到入队，
    // 迁移屏障帧（PathCommit）切写前由 `writer_loop` 经 `chunk_drain` 等旧流真正排空。
    let chunk_stream = crate::chunk_stream::ChunkStream::new(
        duplex,
        crate::chunk_stream::ChunkStreamConfig::for_controller(),
    )?;
    let chunk_drain = chunk_stream.drain_handle();
    let duplex = Box::new(chunk_stream) as BoxDuplex;
    let (read_half, write_half) = tokio::io::split(duplex);
    let mut reader = FramedRead::new(read_half, SessionCodec::new());
    let mut writer = FramedWrite::new(write_half, SessionCodec::new());

    // 迁移状态机（纯状态机，无 I/O）与「建立任务 / 写任务 → 会话循环」的事件通道。
    // `migration` 为 `None` 时两者都不存在：不建通道意味着事件分支永不就绪，也不会有额外唤醒。
    let machine = migration.map(|rt| MigrateMachine::new(rt.role, rt.timing.clone()));
    let (mig_evt_tx, mig_evt_rx) = if migration.is_some() {
        let (tx, rx) = mpsc::unbounded_channel::<MigrateEvent>();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    let Some(selected_display) =
        negotiate_session(&mut reader, &mut writer, config, &handshake, sink, cancel).await?
    else {
        return Ok(None);
    };

    // 2.6) 出站写任务：独占写半边，按 close → ctrl → screen → file 的优先级取帧。
    //
    // 握手阶段的 `CodecOffer` 仍直接写 writer（上面那一步），此后所有帧都只投队列。这样主循环
    // 不会在任何一次网络写上阻塞——对端停读/中继停走时，读画面、心跳、输入仍能继续轮询。
    // `queues` 与写任务共享同一组通道；`file_staging` 保证文件块在队列满时不丢字节。
    let (queues, receivers) = OutboundQueues::new();
    let writer_task = tokio::spawn(writer_loop(
        writer,
        receivers,
        cancel.clone(),
        None,
        // 控制器不产生 IDR（它只发输入/心跳/文件消息），IDR 去重是**被控端**的发送侧策略。
        None,
        // 迁移句柄：写任务据此在屏障帧（本端是 `PathCommit`）落旧流之后切换写方向。
        mig_handle.clone(),
        mig_evt_tx.clone(),
        // 分片帧流的排空句柄：屏障帧写完先等旧流真正排空，再切写方向。
        Some(chunk_drain),
    ));

    // 解码任务：解码是 CPU 密集的**同步**调用，放在会话 `select!` 的分支里执行会让输入转发
    // 被它占住。故把解码挪到独立任务，循环只把原始载荷投进有界队列，输入/心跳照常得到轮询。
    //
    // 真正的 `decode` 在会话级常驻 OS 线程 `rt-decode` 上执行（见 [`DecodeWorker`]）：
    // 解码任务本身只做状态机与调度，不再每帧 `spawn_blocking` 占用运行时阻塞池线程。
    let decode_queue = Arc::new(DecodeQueue::new());
    // 解码任务 → 循环的通知通道（无界：只承载低频控制/状态变化，**不上线**）。
    // 循环自己保留 `notice_tx`，故 `recv()` 永不返回 `None`（否则会 100% 空转）。
    let (notice_tx, notice_rx) = mpsc::unbounded_channel::<DecodeNotice>();
    // 主循环与解码任务共享的原子读数（见 [`DecodeShared`]）：解码耗时、补丁计数、时钟偏差、
    // 端到端延迟、延迟窗口。**参考链/等待关键帧的状态不在这里**——它由主循环的 [`ChainGate`]
    // 独立持有，解码侧只经 [`DecodeNotice`] 告知（见 `ChainGate` 的文档：共享一个原子会让
    // 「IDR 已入队」与「IDR 已解出」两个清除点互相覆盖）。
    let decode_shared = Arc::new(DecodeShared::new());
    let decode_task = tokio::spawn(decode_loop(
        Arc::clone(&decode_queue),
        notice_tx.clone(),
        std::sync::Arc::clone(sink),
        cancel.clone(),
        Arc::clone(&decode_shared),
        config.h264_decoder_factory.clone(),
        config.h265_decoder_factory.clone(),
        config.stats.clone(),
    ));
    // 循环自己持有发送端（`recv()` 因此不会返回 `None`）。
    let notice_tx_keepalive = notice_tx.clone();

    Ok(Some(ControllerSetup {
        queues,
        reader,
        writer_task,
        decode_queue,
        decode_shared,
        decode_task,
        notice_rx,
        notice_tx: notice_tx_keepalive,
        machine,
        mig_evt_tx,
        mig_evt_rx,
        mig_handle,
        selected_display,
    }))
}

/// 握手阶段：等 `HelloAck`、校验 MAC、派生密钥并装配加密、通告 `CodecOffer`。
///
/// 返回 `Ok(None)` 表示发送 `CodecOffer` 时被取消；成功时返回初始选中的显示器编号。
async fn negotiate_session(
    reader: &mut FramedRead<tokio::io::ReadHalf<BoxDuplex>, SessionCodec>,
    writer: &mut FramedWrite<tokio::io::WriteHalf<BoxDuplex>, SessionCodec>,
    config: &ControllerConfig,
    handshake: &ControllerHandshake,
    sink: &Arc<dyn FrameSink>,
    cancel: &CancellationToken,
) -> RemoteResult<Option<u32>> {
    // 1) 等 HelloAck（Hello 已由建立阶段流水线写出）。
    let ack = match timeout(HANDSHAKE_TIMEOUT, reader.next()).await {
        Ok(Some(Ok(frame))) => frame,
        Ok(Some(Err(err))) => return Err(RemoteError::Codec(err.to_string())),
        Ok(None) => return Err(RemoteError::Handshake("对端在握手前关闭连接".to_owned())),
        Err(_) => return Err(RemoteError::Handshake("等待 HelloAck 超时".to_owned())),
    };
    let SessionMessage::HelloAck {
        accepted,
        reason,
        displays,
        x25519_pub,
        hmac_ack,
    } = ack.message
    else {
        return Err(RemoteError::Handshake(format!(
            "期望 HelloAck，实得 {:?}",
            ack.message
        )));
    };
    if !accepted {
        return Err(RemoteError::Handshake(
            reason.unwrap_or_else(|| "被控端拒绝".to_owned()),
        ));
    }

    // 校验 HelloAck 的 MAC：证明被控端持有 token，且其临时公钥未被中继方替换。
    // 只构造不校验等于没做——这里必须真的比对。
    if !verify_ack_mac(
        &config.token,
        &config.session_id,
        &x25519_pub,
        &handshake.keypair.public_bytes(),
        &hmac_ack,
    ) {
        return Err(RemoteError::Handshake(
            "HelloAck 认证失败（token 不符或被中继方篡改）".to_owned(),
        ));
    }

    // 2) 派生密钥并装上加密（握手帧明文，此后全密文）。
    let shared = handshake.keypair.diffie_hellman(&x25519_pub)?;
    let responder_pub: [u8; 32] = x25519_pub
        .as_slice()
        .try_into()
        .map_err(|_| RemoteError::Auth("HelloAck 的 X25519 公钥长度非法".to_owned()))?;
    let keys = derive_session_keys(
        &config.token,
        &shared,
        &config.session_id,
        &handshake.keypair.public_bytes(),
        &responder_pub,
        true,
    );
    reader.decoder_mut().set_cipher(Cipher::new(keys.recv)?);
    writer.encoder_mut().set_cipher(Cipher::new(keys.send)?);
    debug!(session = %config.session_id, "控制器会话已加密");

    sink.on_displays(displays.clone());

    // 2.5) 编解码协商：先声明本端**能解码**的 codec 与本端的编码**请求**（优先 H.265 /
    // 文字优先 4:4:4），被控端据此（并与自己的编码能力、允许开关求交集）回一条 `CodecSelect`。
    // 必须在任何画面帧之前到达，故紧接握手发出。
    let offer = codec_offer(config);
    match send_cancellable(writer, cancel, SessionFrame::control(offer)).await {
        Ok(()) => {}
        Err(RemoteError::Cancelled) => return Ok(None),
        Err(err) => return Err(err),
    }

    // 当前观看的显示器：请求关键帧要指名道姓（被控端只认自己正在采集的那台）。
    // 初值与 UI 的选择器一致：优先主显示器，否则第一台。
    let selected_display = displays
        .iter()
        .find(|d| d.primary)
        .or_else(|| displays.first())
        .map_or(0, |d| d.id);
    Ok(Some(selected_display))
}

/// 会话收尾：尽力通知对端（限时，见 [`BYE_TIMEOUT`]），停止写任务与解码任务，最后 `on_closed`。
///
/// 这里**不必**回发 `abort_all` 的 `FileError`——`Bye` 马上就到，对端收尾时同样会清掉自己的
/// 在途传输。`Bye` 走 close 通道（写任务里最高优先级、不理会取消）；随后丢弃普通队列的发送端，
/// 写任务在写出 `Bye` 后自然退出。给它一个上界：写任务可能正卡在停读的对端上，超时即 abort。
pub(super) async fn finish_controller_session(
    queues: OutboundQueues,
    writer_task: tokio::task::JoinHandle<()>,
    decode_queue: &DecodeQueue,
    decode_task: tokio::task::JoinHandle<()>,
    transfer: &mut TransferHub,
    sink: &Arc<dyn FrameSink>,
    reason: &str,
) {
    let _ = transfer.abort_all(reason);
    queues.close(SessionFrame::control(SessionMessage::Bye {
        reason: reason.to_owned(),
    }));
    drop(queues);
    let mut writer_task = writer_task;
    let _ = timeout(BYE_TIMEOUT, &mut writer_task).await;
    writer_task.abort();
    // 解码任务持有 `sink`：必须先让它停下，`on_closed` 之后才不会有画面再投进来。
    // 关闭队列让解码任务的 `pop()` 返回 `None` 并退出（它会把已入队的载荷解完）。
    decode_queue.close();
    let mut decode_task = decode_task;
    let _ = timeout(BYE_TIMEOUT, &mut decode_task).await;
    decode_task.abort();
    sink.on_closed(reason.to_owned());
}

/// 主循环处理「收到一条画面消息」时需要的可变状态上下文（按分支临时借用）。
pub(super) struct IngestPipeline<'a> {
    /// 会话配置（统计上报、解码器工厂能力已确认）。
    pub(super) config: &'a ControllerConfig,
    /// 出站队列（控制/画面消息投递）。
    pub(super) queues: &'a mut OutboundQueues,
    /// 取消令牌。
    pub(super) cancel: &'a CancellationToken,
    /// 待解码队列。
    pub(super) decode_queue: &'a DecodeQueue,
    /// 主循环与解码任务共享的原子读数。
    pub(super) decode_shared: &'a DecodeShared,
    /// 无帧冻结看门狗。
    pub(super) freeze: &'a mut FreezeWatchdog,
    /// 最近一次收到画面帧的时刻。
    pub(super) last_frame_at: &'a mut Instant,
    /// 参考链闸门（主循环独占）。
    pub(super) chain: &'a mut ChainGate,
    /// 关键帧请求闸门（主循环独占）。
    pub(super) keyframe_gate: &'a mut KeyframeGate,
    /// 已上报给 UI 的编码尺寸（去重）。
    pub(super) reported_dims: &'a mut Option<(u32, u32)>,
    /// 当前已选 codec（仅在本条消息处理开始时快照）。
    pub(super) selected_codec: Option<CodecId>,
    /// QoS/带宽采样状态。
    pub(super) qos: &'a mut QosSampler,
    /// 视频暂停（会话窗口关闭/隐藏）：画面包与补丁只记到达统计，不入解码队列、不进 sink。
    pub(super) paused: bool,
}

impl IngestPipeline<'_> {
    /// 处理一个视频包：更新接收/QoS 统计、过参考链闸门、入解码队列，必要时请求关键帧或发即时反馈。
    #[expect(
        clippy::too_many_arguments,
        reason = "视频包字段来自协议变体解构，原样传入避免再包一层结构体"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "视频包到达后的收码率/带宽/抖动/闸门/入队/即时反馈是一条按序执行的热路径，拆散反而增加状态传递"
    )]
    pub(super) async fn on_video_packet(
        &mut self,
        display: u32,
        seq: u64,
        codec: CodecId,
        flags: u8,
        width: u32,
        height: u32,
        data: Vec<u8>,
        capture_ts_us: u64,
    ) -> RemoteResult<()> {
        // 只投递原始载荷；解码在独立任务里做（见 `decode_loop`）。
        // 同时记收码率窗口与「最近收帧时刻」（QoS 反馈 / 无帧看门狗用）。
        let data_len = u64::try_from(data.len()).unwrap_or(u64::MAX);
        self.qos.recv_bytes = self.qos.recv_bytes.saturating_add(data_len);
        self.qos.recv_bytes_total = self.qos.recv_bytes_total.saturating_add(data_len);
        // 带宽估计（v14）：**与收码率同一处**统计——所有收到的视频包（含后面
        // 等待 IDR 时被丢的 P 帧），口径是「链路送达了什么」而不是「解码了什么」。
        feed_bandwidth_sample(
            &mut self.qos.bw_estimator,
            &mut self.qos.bw_last_sample,
            &mut self.qos.bw_last_state,
            capture_ts_us,
            now_us(),
            data_len,
        );
        // 帧到了：看门狗若是「首次请求」路径，计数回到 0，下次仍只记 `debug`；
        // 分级自愈状态同样清零（恢复供帧后不会误升级到第 2/3 级）。
        // 注意 `last_frame_at` 衡量的是「收到包」，不是「解出帧」，故下面
        // 主动丢弃 P 帧时也要更新它。
        self.freeze.on_frame();
        *self.last_frame_at = Instant::now();
        self.qos.window_packets = self.qos.window_packets.saturating_add(1);
        // 帧到达抖动（A5）：相邻到达间隔的**二阶差分**，间隔 > 1s 的样本
        // 丢弃（那是「重新开始」，不是抖动）。
        if let Some(prev_at) = self.qos.last_packet_at.replace(Instant::now()) {
            let interval = prev_at.elapsed();
            if interval <= Duration::from_secs(1) {
                if let Some(prev_interval) = self.qos.prev_packet_interval {
                    let delta = interval.abs_diff(prev_interval);
                    self.qos.jitter_sum_us = self
                        .qos
                        .jitter_sum_us
                        .saturating_add(u64::try_from(delta.as_micros()).unwrap_or(u64::MAX));
                    self.qos.jitter_samples = self.qos.jitter_samples.saturating_add(1);
                }
                self.qos.prev_packet_interval = Some(interval);
            } else {
                self.qos.prev_packet_interval = None;
            }
        }
        // 编码尺寸（A2）：`ScreenConfig` 也会报，这里按包兜底去重。
        if *self.reported_dims != Some((width, height)) {
            *self.reported_dims = Some((width, height));
            self.config
                .stats
                .report(SessionStats::EncodeDims { width, height });
        }
        if self
            .selected_codec
            .is_some_and(|selected| selected != codec)
        {
            debug!(?codec, ?self.selected_codec, "视频包 codec 与已选 codec 不一致");
        }
        let keyframe = flags & VIDEO_FLAG_KEYFRAME != 0;
        // 视频暂停（窗口关闭/隐藏）：统计照常（收码率/带宽/抖动/看门狗「收到帧」），
        // 但不再入队解码——窗口不可见时解码与合成全是白做的。参考链标为断，恢复时由
        // `ControllerCommand::SetVideoPaused(false)` 请求一张关键帧重新起链。
        if self.paused {
            self.chain.on_drop();
            return Ok(());
        }
        // 第一道闸门：参考链断了、且还没有新的关键帧**入队** → P 帧不入队。
        //
        // 旧实现读的是解码任务共享的 `awaiting_keyframe`，而它在 **IDR 解码
        // 成功之后**才清；真机上一次 IDR 解码本身就可能 445 ms（DXVA 回读
        // 停顿，卷宗 §2.1），这段时间里到达的 2–5 张 P 帧全被丢掉 → 每张都让
        // 解码任务的序号出现断层 → 解码任务再重置一次、再请一张 IDR →
        // 一次事件换回 3 张 IDR（91 秒 27 张，39% 带宽）。
        //
        // 正确语义是「直到 IDR **已入队**」：IDR 一旦进入队列，它之后的 P 帧
        // 在队列里天然排在它后面、可以按序解码，闸门必须立刻打开；只有
        // 「请求已发出、IDR 还没到」期间到达的 P 帧才必须丢。清除点见下面
        // `chain.on_keyframe_enqueued()`。[`ChainGate`] 有单测锁住这一点。
        if self.chain.should_drop(keyframe) {
            self.qos.window_dropped = self.qos.window_dropped.saturating_add(1);
            self.qos.window_drop_awaiting = self.qos.window_drop_awaiting.saturating_add(1);
            if latency::enabled() {
                info!(
                    target: "latency",
                    "controller_drop seq={} reason=awaiting",
                    seq
                );
            }
            debug!("等待关键帧期间丢弃 P 帧（不让它占用解码队列）");
            return Ok(());
        }
        let backlog = self.decode_queue.backlog();
        // 队列满时**按参考链截断**（见 [`flush_keep`]）：留下最新关键帧及其
        // 之后的帧（参考链完好，不会花屏），丢掉它之前那段作废的链。
        match self.decode_queue.push(DecodeJob::Packet {
            display,
            seq,
            codec,
            flags,
            width,
            height,
            data,
            capture_ts_us,
            recv_us: now_us(),
        }) {
            PushOutcome::Queued => {
                // **闸门的清除点**：IDR 已入队，后面的 P 帧可以正常入队。
                if keyframe {
                    self.chain.on_keyframe_enqueued();
                }
            }
            PushOutcome::Flushed(report) => {
                // 本包被拒时它自己也算一帧丢弃。
                let dropped = report
                    .dropped_frames
                    .saturating_add(usize::from(!report.admitted));
                let dropped_u32 = u32::try_from(dropped).unwrap_or(u32::MAX);
                self.qos.window_dropped = self.qos.window_dropped.saturating_add(dropped_u32);
                self.qos.window_drop_queue_full =
                    self.qos.window_drop_queue_full.saturating_add(dropped_u32);
                self.qos.window_flushed = self.qos.window_flushed.saturating_add(dropped_u32);
                if latency::enabled() {
                    // `flushed=n` 是**截断丢掉**的旧帧数；`admitted=false`
                    // 表示本包也一起丢了（它与留下的链之间已断开）。
                    info!(
                        target: "latency",
                        "controller_drop seq={} reason=queue_full flushed={} patches={} kept_from_keyframe={} admitted={} backlog={}",
                        seq,
                        report.dropped_frames,
                        report.dropped_patches,
                        report.anchored,
                        report.admitted,
                        backlog
                    );
                }
                if report.admitted {
                    // 截断后队列里有关键帧基准：留下的帧与紧随其后的这一帧
                    // 都能按序解码，闸门打开、不必再请 IDR。
                    self.chain.on_keyframe_enqueued();
                } else {
                    // 参考链上留了缺口（大概率是整队清空）：关闸门并请求
                    // 一张 IDR，后续 P 帧一律不入队。
                    self.chain.on_drop();
                    if let Some(request) = self.keyframe_gate.on_break(
                        display,
                        KeyframeReason::QueueOverflow,
                        Instant::now(),
                    ) {
                        dispatch_keyframe_request(
                            &mut *self.queues,
                            self.cancel,
                            &self.config.stats,
                            request,
                        )
                        .await?;
                    }
                }
            }
            // 视频包永远可截断/可入队（见 `DecodeQueue::push`）。
            PushOutcome::Dropped => {
                debug!(seq, "视频包被解码队列拒绝（不应发生）");
            }
            PushOutcome::Closed => {
                return Err(RemoteError::Platform("画面解码任务已结束".to_owned()));
            }
        }
        // 积压达到门槛 → 不等 1 s 节拍，立即发一条 `QosFeedback` 让被控端
        // 提前刹车（见 [`URGENT_BACKLOG_FRAMES`]）。`backlog` 是入队前的深度。
        let backlog_after = self.decode_queue.backlog();
        if backlog.max(backlog_after) >= URGENT_BACKLOG_FRAMES {
            let now = Instant::now();
            let due = self
                .qos
                .last_urgent_feedback
                .is_none_or(|at| now.saturating_duration_since(at) >= URGENT_FEEDBACK_MIN_INTERVAL);
            if due {
                self.qos.last_urgent_feedback = Some(now);
                // 收码率按「上一条反馈 → 本条反馈」窗口算：被控端
                // `sent_kbps` 的窗口也是同一段（`advance_meter` 在每条
                // QosFeedback 上推进），两边口径一致才能比投递率/排空。
                let elapsed = self
                    .qos
                    .feedback_sent_at
                    .elapsed()
                    .as_secs_f64()
                    .max(f64::EPSILON);
                let bytes = self
                    .qos
                    .recv_bytes_total
                    .saturating_sub(self.qos.feedback_recv_bytes);
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    clippy::cast_precision_loss,
                    reason = "窗口字节数/收码率为有界非负值，取整后落在 u32 内"
                )]
                let recv_kbps = (bytes as f64 * 8.0 / 1000.0 / elapsed).round() as u32;
                self.qos.feedback_sent_at = Instant::now();
                self.qos.feedback_recv_bytes = self.qos.recv_bytes_total;
                let (bw_kbps, trend_permille, trend_state, loss_permille) =
                    feedback_bandwidth_fields(&self.qos.bw_estimator.estimate());
                let feedback = SessionMessage::QosFeedback {
                    rtt_ms: self.qos.last_rtt_ms.unwrap_or(0),
                    recv_kbps,
                    decode_ms: self.decode_shared.decode_ms.load(Ordering::Relaxed),
                    backlog: backlog_after,
                    bw_kbps,
                    trend_permille,
                    trend_state,
                    loss_permille,
                };
                self.queues
                    .enqueue_ctrl(self.cancel, SessionFrame::screen(feedback))
                    .await?;
                debug!(
                    backlog = backlog_after,
                    recv_kbps, "积压触发即时 QoS 反馈（不等 1 s 节拍）"
                );
            }
        }
        Ok(())
    }

    /// 处理一批脏矩形补丁：更新收帧/码率/带宽统计，几何校验后入解码队列，必要时请求关键帧。
    pub(super) async fn on_region_update(
        &mut self,
        monitor: u32,
        width: u32,
        height: u32,
        rects: Vec<RegionRect>,
        capture_ts_us: u64,
    ) -> RemoteResult<()> {
        // 补丁也是「收到画面帧」：它证明对端采集/编码还活着，「长时间无帧」
        // 看门狗必须因此保持安静（否则静止桌面在补丁模式下每 3s 白请 IDR），
        // 分级自愈的计数/级别也一并清零。
        self.freeze.on_frame();
        *self.last_frame_at = Instant::now();
        // 抖动读数跨模式切换不采样：补丁模式期间没有视频包，若沿用上一个
        // 视频包的到达时刻，模式切换那一刻会被算成一个巨大的「帧间隔」，
        // 把 A5 抖动读数冲高。补丁到达即视为序列中断，重新起算相邻视频包
        // 间隔——抖动的定义不变（仍是相邻视频包到达间隔的二阶差分）。
        self.qos.last_packet_at = None;
        self.qos.prev_packet_interval = None;
        // 空批 = 保活：不入队、不重绘，只让上面的看门狗计时生效。
        if rects.is_empty() {
            return Ok(());
        }
        // 视频暂停（窗口关闭/隐藏）：补丁不入队不应用；参考链/合成帧基底同样作废，
        // 恢复时由上层请求关键帧整帧重建（见 `SetVideoPaused(false)`）。
        if self.paused {
            self.chain.on_drop();
            return Ok(());
        }
        // 补丁载荷同样是接收码率的一部分：补丁模式下几乎没有全帧，
        // 只统计 `VideoPacket` 会让 `recv_kbps` 失真。
        let patch_bytes = rects.iter().fold(0_u64, |acc, rect| {
            acc.saturating_add(u64::try_from(rect.data.len()).unwrap_or(u64::MAX))
        });
        self.qos.recv_bytes = self.qos.recv_bytes.saturating_add(patch_bytes);
        self.qos.recv_bytes_total = self.qos.recv_bytes_total.saturating_add(patch_bytes);
        // 补丁批同样喂带宽估计（与 `recv_bytes_total` 同一处）：补丁模式下
        // 没有视频包，不喂就会让估计器窗口里没有到达样本（吞吐跌到 0/无样本）。
        feed_bandwidth_sample(
            &mut self.qos.bw_estimator,
            &mut self.qos.bw_last_sample,
            &mut self.qos.bw_last_state,
            capture_ts_us,
            now_us(),
            patch_bytes,
        );
        // 廉价校验放在主循环：畸形几何/超量矩形不该占用解码队列。
        // 补丁**不允许静默丢弃**——丢弃必须换回一个关键帧。
        if width == 0
            || height == 0
            || width > MAX_FRAME_DIM
            || height > MAX_FRAME_DIM
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
            || rects.len() > MAX_REGION_RECTS
        {
            debug!(
                monitor,
                width,
                height,
                rects = rects.len(),
                "补丁批的帧几何非法，丢弃并请求关键帧"
            );
            if let Some(request) =
                self.keyframe_gate
                    .on_break(monitor, KeyframeReason::DecodeError, Instant::now())
            {
                dispatch_keyframe_request(
                    &mut *self.queues,
                    self.cancel,
                    &self.config.stats,
                    request,
                )
                .await?;
            }
            return Ok(());
        }
        // 补丁入队同样**不阻塞**：队列满时拒绝本批（补丁不可淘汰，见
        // [`DecodeQueue`]），换一整帧重建合成帧。
        match self.decode_queue.push(DecodeJob::Region {
            display: monitor,
            width,
            height,
            rects,
            capture_ts_us,
            recv_us: now_us(),
        }) {
            // 补丁只会是 `Queued` 或 `Dropped`（截断只对视频包生效）。
            PushOutcome::Queued | PushOutcome::Flushed(_) => {}
            PushOutcome::Dropped => {
                // 补丁不是参考链上的帧，**不**动 [`ChainGate`]：丢一批补丁
                // 不会让后续 P 帧不可解码，只需要一张全帧把合成帧重建。
                if latency::enabled() {
                    // 补丁不计入 `window_drop_*`（那套计数器沿用视频包
                    // 口径，与 `SessionStats::Decode::dropped` 对齐）。
                    info!(
                        target: "latency",
                        "controller_drop seq=- reason=queue_full kind=patch monitor={}",
                        monitor
                    );
                }
                debug!(monitor, "解码队列已满，丢弃补丁批并请求关键帧");
                if let Some(request) = self.keyframe_gate.on_break(
                    monitor,
                    KeyframeReason::QueueOverflow,
                    Instant::now(),
                ) {
                    dispatch_keyframe_request(
                        &mut *self.queues,
                        self.cancel,
                        &self.config.stats,
                        request,
                    )
                    .await?;
                }
            }
            PushOutcome::Closed => {
                return Err(RemoteError::Platform("画面解码任务已结束".to_owned()));
            }
        }
        Ok(())
    }
}

/// 每秒节拍的 `QosFeedback` 发送、解码读数/延迟/可靠层上报与窗口清零。
#[expect(
    clippy::too_many_arguments,
    reason = "每秒节拍需要同时访问配置、出站队列、解码队列/共享读数、可靠层快照与 QoS 窗口状态"
)]
#[expect(
    clippy::too_many_lines,
    reason = "每秒反馈与解码读数共用同一统计窗口，按原顺序连续上报再统一清零，拆散会打乱窗口口径"
)]
pub(super) async fn publish_periodic_qos(
    config: &ControllerConfig,
    queues: &mut OutboundQueues,
    cancel: &CancellationToken,
    decode_queue: &DecodeQueue,
    decode_shared: &DecodeShared,
    reliable_metrics: Option<&Arc<ReliableMetrics>>,
    last_transport: &mut Option<ReliableSnapshot>,
    qos: &mut QosSampler,
) -> RemoteResult<()> {
    // 每秒一条 `QosFeedback`，驱动被控端 AIMD（见 [`crate::qos`]）。**不新增数据面
    // 变体**——`QosFeedback` 自阶段 2 起就在协议里，阶段 2 只是定义未消费。
    // 同一节拍顺带上报本端音频播放读数（进程内，不落线）。
    if let Some(audio) = config.audio.as_ref() {
        config
            .stats
            .report(SessionStats::AudioPlayback(audio.snapshot()));
    }
    let elapsed = qos
        .qos_window_start
        .elapsed()
        .as_secs_f64()
        .max(f64::EPSILON);
    let window_bytes = f64::from(u32::try_from(qos.recv_bytes).unwrap_or(u32::MAX));
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "收码率为有界非负值，取整后落在 u32 内"
    )]
    let window_recv_kbps = (window_bytes * 8.0 / 1000.0 / elapsed).round() as u32;
    // 反馈用的收码率按「上一条反馈 → 本条反馈」窗口算（与 sent_kbps 同口径）。
    let feedback_elapsed = qos
        .feedback_sent_at
        .elapsed()
        .as_secs_f64()
        .max(f64::EPSILON);
    let feedback_bytes = qos.recv_bytes_total.saturating_sub(qos.feedback_recv_bytes);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "窗口字节数/收码率为有界非负值，取整后落在 u32 内"
    )]
    let recv_kbps = (feedback_bytes as f64 * 8.0 / 1000.0 / feedback_elapsed).round() as u32;
    qos.feedback_sent_at = Instant::now();
    qos.feedback_recv_bytes = qos.recv_bytes_total;
    let decode_ms = decode_shared.decode_ms.load(Ordering::Relaxed);
    let backlog = decode_queue.backlog();
    // 链路丢包率反馈（P0-1）：把可靠层上一个统计窗口的**新增重传段 / 新增发送段**
    // 喂给 `BandwidthEstimator::on_loss`。只有直连/打洞路径有可靠层句柄；中继/直连 TCP
    // 没有应用层重传计数（`reliable_metrics == None`），保持 `loss_permille = 0`。
    //
    // 口径：`retransmitted_segments` 是 TLP / 快速重传 / RTO 批量重传实际重发的段数，
    // `sent_segments` 是新数据段数。重传一次说明对端大概率丢了一段，故
    // `loss ≈ 重传段 / (新发段 + 重传段)`；这个比值经 `on_loss` 写入
    // `BandwidthEstimate::loss_permille`，超过 10% 时估计器会把带宽估计钳到实测值
    // （见 `crate::bw::LOSS_CLAMP_PERMILLE`），并随 `QosFeedback.loss_permille` 上报。
    if let Some(metrics) = reliable_metrics {
        let now_snapshot = metrics.snapshot();
        let (lost, total) = match *last_transport {
            Some(prev) => loss_sample(prev, now_snapshot),
            // 会话首个窗口（或迁移切换后首窗）没有可比的上一份快照。
            None => (0, 0),
        };
        qos.bw_estimator.on_loss(lost, total);
    }
    let (bw_kbps, trend_permille, trend_state, loss_permille) =
        feedback_bandwidth_fields(&qos.bw_estimator.estimate());
    let feedback = SessionMessage::QosFeedback {
        rtt_ms: qos.last_rtt_ms.unwrap_or(0),
        recv_kbps,
        decode_ms,
        backlog,
        bw_kbps,
        trend_permille,
        trend_state,
        loss_permille,
    };
    // `QosFeedback` 在线上仍是 `Screen` lane，但内容只有几十字节且时延敏感，
    // 按 `outbound_class` 走控制队列（见 `OutboundClass`）。
    queues
        .enqueue_ctrl(cancel, SessionFrame::screen(feedback))
        .await?;
    // 同节拍把解码侧读数经进程内通道送到 UI（不落线）。`QosFeedback` 的字段
    // **不变**：收包/丢包/补丁/端到端/抖动只是本地观测，不进协议。
    let jitter_ms = if qos.jitter_samples == 0 {
        0
    } else {
        u32::try_from(qos.jitter_sum_us / u64::from(qos.jitter_samples) / 1000).unwrap_or(u32::MAX)
    };
    config.stats.report(SessionStats::Decode {
        decode_ms,
        recv_kbps: window_recv_kbps,
        frames: decode_shared.decoded_frames.swap(0, Ordering::Relaxed),
        packets: qos.window_packets,
        dropped: qos.window_dropped,
        patches: decode_shared.applied_patches.swap(0, Ordering::Relaxed),
        e2e_ms: decode_shared.e2e_ms.load(Ordering::Relaxed),
        backlog,
        jitter_ms,
        clock_offset_us: decode_shared.clock_offset_us.load(Ordering::Relaxed),
    });
    // 诊断：每秒一行分阶段延迟汇总（**只在延迟诊断打开时**）。
    // 与上面的 `SessionStats::Decode` 分开：那条是 UI 角标读数，这条是逐段拆解。
    if latency::enabled() {
        if let Some(report) = latency::take_report(&decode_shared.latency, Side::Controller) {
            // 全部信息塞进 message：GUI 日志面板 / 服务端日志只保留 `message` 字段。
            //
            // `flushed` 是 `queue_full` 的子集：队列满时被**按参考链截断**丢掉的
            // 旧帧数；两者之差是被拒绝的补丁批。`stale` 已随按年龄老化一起删除——
            // 截断点只看参考链（见 [`flush_keep`]），不看时间戳。
            info!(
                target: "latency",
                "controller packets={} dropped={} drop_split=awaiting:{} queue_full:{} flushed:{} rtt_ms={} {}",
                qos.window_packets,
                qos.window_dropped,
                qos.window_drop_awaiting,
                qos.window_drop_queue_full,
                qos.window_flushed,
                qos.last_rtt_ms.unwrap_or(0),
                report.summary()
            );
        }
    }
    // 可靠层每秒增量（A7）。只有打洞路径有句柄；直连/中继不发（见 `ControllerConfig`）。
    // 用局部句柄而不是 `config.reliable`：迁移成功后路径会变（见 `reliable_metrics`）。
    if let Some(metrics) = reliable_metrics {
        let now_snapshot = metrics.snapshot();
        if let Some(prev) = *last_transport {
            config
                .stats
                .report(SessionStats::Transport(transport_delta(prev, now_snapshot)));
        }
        *last_transport = Some(now_snapshot);
    }
    qos.recv_bytes = 0;
    qos.window_packets = 0;
    qos.window_dropped = 0;
    qos.window_drop_awaiting = 0;
    qos.window_drop_queue_full = 0;
    qos.window_flushed = 0;
    qos.jitter_sum_us = 0;
    qos.jitter_samples = 0;
    qos.qos_window_start = Instant::now();
    Ok(())
}

/// 「长时间无帧」看门狗的分级自愈一拍（方案 W7-2）。
///
/// 对端采集/编码挂住、解码器卡死、或中继半死时，画面会永久冻结且毫无报错。静止桌面
/// **合法地**不产新帧（被控端 memcmp 去重），故不是一上来就报错，而是按 [`FreezeWatchdog`]
/// 分级升级：
/// - 第 1 级（3 s）：请求一张关键帧（既有行为；常规情况只记 `debug`）；
/// - 第 2 级（6 s，上一次请求仍没换回任何帧）：重置解码链路 + 立即再请求关键帧；
/// - 第 3 级（10 s）：以 `deliberate: false` 收尾，交给上层自动重连。
///
/// 收到任何画面帧（视频包 / 补丁）都会把计数与级别清零（`FreezeWatchdog::on_frame`）。
#[expect(
    clippy::too_many_arguments,
    reason = "看门狗一拍需要按原顺序访问冻结状态、参考链/关键帧闸门、解码队列与出站队列"
)]
pub(super) async fn tick_freeze_watchdog(
    config: &ControllerConfig,
    queues: &mut OutboundQueues,
    cancel: &CancellationToken,
    decode_queue: &DecodeQueue,
    freeze: &mut FreezeWatchdog,
    last_frame_at: Instant,
    selected_display: u32,
    chain: &mut ChainGate,
    keyframe_gate: &mut KeyframeGate,
) -> RemoteResult<Option<SessionEnd>> {
    let now = Instant::now();
    match freeze.action(now, last_frame_at) {
        FreezeAction::None => {}
        FreezeAction::RequestKeyframe => {
            // **静止桌面上这条看门狗每 3s 必触发一次，且是假警报**：被控端的 memcmp 去重
            // 让静止画面合法地不产帧，关键帧请求会立刻换回一帧。所以常规情况只记 `debug`——
            // `warn` 会被 `ClientLogLayer` 批量上报到服务端并落 SQLite，一个静止会话就是
            // 1200 条/小时，既冲垮服务端日志库也淹没真正的告警。只有**上一次请求也没换回帧**
            // （对端采集/编码真的挂住）才升到 `warn`，那时它才是真信号。
            let since_ms = now.saturating_duration_since(last_frame_at).as_millis();
            let next = freeze.on_request(now);
            let level = freeze.level();
            if next == 1 {
                debug!(
                    since_ms,
                    stall_requests = next,
                    level,
                    "长时间未收到画面帧，请求关键帧"
                );
            } else {
                warn!(
                    since_ms,
                    stall_requests = next,
                    level,
                    "请求关键帧后仍无画面帧，对端采集或编码可能已挂住"
                );
            }
            let request = SessionMessage::RequestKeyframe {
                display: selected_display,
            };
            queues
                .enqueue_ctrl(cancel, SessionFrame::screen(request))
                .await?;
            config.stats.report(SessionStats::KeyframeRequest {
                reason: KeyframeReason::StalledNoFrame,
            });
        }
        FreezeAction::ResetDecode => {
            // 第 2 级：上一次关键帧请求已发满一个窗口仍无任何画面帧 —— 本地解码链路
            // （卡死的解码器 / 作废的参考链 / 积压的旧帧）也是嫌疑，先整条重置再请一张
            // IDR 起步。解码器对象归解码任务所有，故经既有解码队列递 `Reset` 命令，
            // 复用其「解码失败」的恢复路径（丢实例 + 清序号 + 等下一张关键帧）。
            let since_ms = now.saturating_duration_since(last_frame_at).as_millis();
            let next = freeze.on_decode_reset(now);
            let dropped = decode_queue.clear_pending();
            if matches!(decode_queue.push(DecodeJob::Reset), PushOutcome::Closed) {
                return Err(RemoteError::Platform("画面解码任务已结束".to_owned()));
            }
            // 参考链作废：解码器已丢弃，新 IDR 入队前不放行 P 帧（见 [`ChainGate`]）。
            chain.on_drop();
            // 立即再请求一次关键帧：绕开 [`KeyframeGate`] 的去重窗口与退避。
            let request =
                keyframe_gate.on_reset(selected_display, KeyframeReason::StalledNoFrame, now);
            warn!(
                since_ms,
                stall_requests = next,
                level = freeze.level(),
                dropped_jobs = dropped,
                "请求关键帧后仍无画面帧，重置解码链路并再次请求关键帧（第 2 级自愈）"
            );
            dispatch_keyframe_request(queues, cancel, &config.stats, request).await?;
        }
        FreezeAction::EndSession => {
            // 第 3 级：请求关键帧 + 重置解码链路都没能换回任何画面帧 —— 判定本端自愈
            // 手段已用尽，以非主动方式收尾（`deliberate: false`）交给上层自动重连。
            warn!(
                since_ms = now.saturating_duration_since(last_frame_at).as_millis(),
                stall_requests = freeze.stall_requests,
                level = 3_u8,
                reached_level = freeze.level(),
                "长时间无画面帧且分级自愈均未恢复，结束会话交给上层重连"
            );
            return Ok(Some(SessionEnd {
                reason: FREEZE_ABORT_REASON.to_owned(),
                deliberate: false,
            }));
        }
    }
    Ok(None)
}

/// 执行迁移状态机动作并收尾路径/可靠层指标（四个动作执行点共用）。
#[expect(
    clippy::too_many_arguments,
    reason = "迁移动作执行点共用同一组上下文（状态机运行时、写任务句柄、出站队列、路径与可靠层句柄）"
)]
pub(super) async fn run_migration_actions(
    actions: Vec<MigrateAction>,
    migration: Option<&Arc<MigrateRuntime>>,
    mig_handle: Option<&MigrateHandle>,
    mig_evt_tx: Option<&mpsc::UnboundedSender<MigrateEvent>>,
    queues: &mut OutboundQueues,
    cancel: &CancellationToken,
    current_path: &mut TransportPath,
    reliable_metrics: &mut Option<Arc<ReliableMetrics>>,
    last_transport: &mut Option<ReliableSnapshot>,
) -> RemoteResult<()> {
    if let (Some(rt), Some(tx)) = (migration, mig_evt_tx) {
        let (fatal, reported) =
            apply_migration_actions(actions, rt, mig_handle, tx, queues, cancel).await;
        apply_path_report(
            reported,
            mig_handle,
            current_path,
            reliable_metrics,
            last_transport,
        );
        if let Some(err) = fatal {
            return Err(err);
        }
    }
    Ok(())
}
