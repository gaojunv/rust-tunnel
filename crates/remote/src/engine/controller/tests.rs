use super::decode::*;
use super::keyframe::*;
use super::rate::*;
use super::*;
use crate::auth::ack_mac;
use crate::bw::{BandwidthEstimate, TrendState};
use crate::codec::{vp9_decoder_factory, VideoDecoderApi};
use crate::crypto::{derive_session_keys, Cipher, EphemeralKeyPair};
use crate::error::RemoteResult;
use crate::input_buffer::InputBuffer;
use crate::screen::{
    DecodedFrame, DecodedPatch, DisplayInfo, FrameSink, InputEvent, KeyEvent, ScreenPatch,
};
use crate::session::{
    plan_controller_handshake, ControllerHandshake, RegionRect, SessionCodec, SessionFrame,
    SessionMessage, LIVENESS_TIMEOUT, QOS_TREND_NORMAL, QOS_TREND_OVERUSE, QOS_TREND_UNDERUSE,
    REGION_FLAG_ZSTD, VIDEO_FLAG_KEYFRAME,
};
use crate::stats::KeyframeReason;
use crate::transfer::{TransferEvent, TransferHub};
use crate::transport::BoxDuplex;
// `.send(..)` 只有测试里的 peer writer 用得到（lib 层所有出站都走队列，不再直接写 writer），
// 故 `SinkExt` 只在测试模块引入。
use futures_util::SinkExt as _;
use rust_tunnel_common::protocol::RemoteMode;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{ReadHalf, WriteHalf};
use tokio::sync::{mpsc, Notify};
use tokio_util::codec::{FramedRead, FramedWrite};
use tokio_util::sync::CancellationToken;

/// 单条等待上限，避免测试挂死。
const WAIT: Duration = Duration::from_secs(5);

/// 取消 / 命令通道关闭**同时**就绪这一竞态的重复轮数（见用例 5）。
const RACE_ROUNDS: usize = 16;

type PeerRead = FramedRead<ReadHalf<BoxDuplex>, SessionCodec>;
type PeerWrite = FramedWrite<WriteHalf<BoxDuplex>, SessionCodec>;

/// 记录 `on_closed` 的假上报目标。
#[derive(Default)]
struct FakeSink {
    closed: Mutex<Option<String>>,
}

impl FrameSink for FakeSink {
    fn on_displays(&self, _displays: Vec<DisplayInfo>) {}
    fn on_frame(&self, _frame: DecodedFrame) {}
    fn on_closed(&self, reason: String) {
        if let Ok(mut guard) = self.closed.lock() {
            *guard = Some(reason);
        }
    }
}

/// 空闲的传输状态机（这些用例不测文件传输）。
fn transfer_hub() -> (TransferHub, mpsc::UnboundedReceiver<TransferEvent>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (TransferHub::new(None, std::env::temp_dir(), tx), rx)
}

/// 作为「被控端」完成握手：回一个合法的 `HelloAck`，返回装好加密的读写半边。
///
/// 会话循环不发 `Hello`（由建立阶段流水线写出），故这里直接用 `plan` 里的控制器临时公钥
/// 算 MAC，无需真的先读一帧。
async fn controlled_peer_handshake(
    stream: BoxDuplex,
    plan: &ControllerHandshake,
    token: &str,
    session_id: &str,
) -> (PeerRead, PeerWrite) {
    // 被测控制器引擎现在走 ChunkStream：对端替身需同层对讲（首写 HelloAck 保持原始帧）。
    let stream = crate::chunk_stream::wrap_test_peer_controlled(stream);
    let (read_half, write_half) = tokio::io::split(stream);
    let mut reader = FramedRead::new(read_half, SessionCodec::new());
    let mut writer = FramedWrite::new(write_half, SessionCodec::new());

    let responder = EphemeralKeyPair::generate();
    let responder_pub = responder.public_bytes();
    let initiator_pub = plan.keypair.public_bytes();
    let mac = ack_mac(token, session_id, &responder_pub, &initiator_pub);
    writer
        .send(SessionFrame::control(SessionMessage::HelloAck {
            accepted: true,
            reason: None,
            displays: Vec::new(),
            x25519_pub: responder_pub.to_vec(),
            hmac_ack: mac,
        }))
        .await
        .expect("回 HelloAck 应成功");

    let shared = responder
        .diffie_hellman(&initiator_pub)
        .expect("ECDH 应成功");
    // 本端扮演被控端（响应方）：`initiator=false`。
    let keys = derive_session_keys(
        token,
        &shared,
        session_id,
        &initiator_pub,
        &responder_pub,
        false,
    );
    reader
        .decoder_mut()
        .set_cipher(Cipher::new(keys.recv).expect("密钥长度合法"));
    writer
        .encoder_mut()
        .set_cipher(Cipher::new(keys.send).expect("密钥长度合法"));
    (reader, writer)
}

/// 后台把对端读端排空（用于让收尾的 `Bye` 能落地）。
fn spawn_drain(mut reader: PeerRead) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(item) = reader.next().await {
            if item.is_err() {
                break;
            }
        }
    })
}

fn config(session_id: &str, token: &str) -> ControllerConfig {
    ControllerConfig {
        session_id: session_id.to_owned(),
        token: token.to_owned(),
        local_name: "111111111".to_owned(),
        mode: RemoteMode::Control,
        stats: SessionStatsReporter::noop(),
        h264_decoder_factory: None,
        h265_decoder_factory: None,
        prefer_h265: true,
        prefer_444: false,
        audio: None,
        audio_enabled: false,
        reliable: None,
    }
}

fn controller_task(
    stream: BoxDuplex,
    plan: ControllerHandshake,
    cmd_rx: mpsc::Receiver<ControllerCommand>,
    sink: Arc<dyn FrameSink>,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<RemoteResult<SessionEnd>> {
    tokio::spawn(run_controller(
        stream,
        config("sess-1", "TOK"),
        plan,
        cmd_rx,
        transfer_hub().0,
        sink,
        cancel,
    ))
}

/// 1. 取消必须能打断「已阻塞在发送里」的会话循环（核心回归）。
///
/// 对端**完全不读**，先灌一条 1 MiB 的命令把写缓冲填满，使循环卡在 `send_cancellable`；
/// 此时 fire 取消，循环必须脱身并让整个 `run_controller` 返回。修复前该发送发生在 `select!`
/// 的 handler 内，取消分支得不到轮询，循环会一直阻塞到测试超时。
///
/// 注意**不能**在取消后再去读对端：读端一消费，被卡住的发送就能推进，连修复前的代码也会
/// 「自行恢复」，测试就测不到取消了。故这里对端自始至终不读，收尾的 `Bye` 只能等满
/// `BYE_TIMEOUT`（2s），返回时间以 3s 为上界。
#[tokio::test]
async fn cancel_interrupts_blocked_send() {
    // duplex 容量远小于要发的帧：写缓冲很快填满，`send` 必然挂起。
    let (a, b) = tokio::io::duplex(16 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    // 对端**完全不读**：读半边攥着不放（drop 掉会让控制器写拿到 broken pipe，就测不到阻塞了）。
    let (_peer_reader, _peer_writer) =
        controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;

    let sink = Arc::new(FakeSink::default());
    let (cmd_tx, cmd_rx) = mpsc::channel(4);
    let cancel = CancellationToken::new();
    let task = controller_task(Box::new(a), plan, cmd_rx, sink.clone(), cancel.clone());

    // 等握手进入主循环，再灌一条大命令把写缓冲填满。
    tokio::time::sleep(Duration::from_millis(100)).await;
    cmd_tx
        .send(ControllerCommand::Clipboard("x".repeat(1_000_000)))
        .await
        .expect("投递命令");
    tokio::time::sleep(Duration::from_millis(200)).await;

    // 此刻循环卡在 `send_cancellable` 里。fire 取消 → 必须脱身。
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("取消后应脱身并返回（修复前会永久阻塞在 handler 内的发送里）")
        .expect("任务不应 panic");
    assert!(result.is_ok(), "取消应正常收尾，实得 {result:?}");
}

/// 2. 取消后不能卡在收尾：即便对端**始终不读**，`Bye` 也会因限时而放弃，并在其后投递
///    `on_closed`（覆盖 `BYE_TIMEOUT`）。
#[tokio::test]
async fn cancel_does_not_block_teardown() {
    let (a, b) = tokio::io::duplex(16 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let (_peer_reader, _peer_writer) =
        controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;

    let sink = Arc::new(FakeSink::default());
    let (cmd_tx, cmd_rx) = mpsc::channel(4);
    let cancel = CancellationToken::new();
    let task = controller_task(Box::new(a), plan, cmd_rx, sink.clone(), cancel.clone());

    tokio::time::sleep(Duration::from_millis(100)).await;
    cmd_tx
        .send(ControllerCommand::Clipboard("x".repeat(1_000_000)))
        .await
        .expect("投递命令");
    tokio::time::sleep(Duration::from_millis(200)).await;

    // 对端**始终不读**：收尾 `Bye` 发不出去，只能等 `BYE_TIMEOUT`；但 teardown 必须继续，
    // `on_closed` 必须照投——限时失效会在这里超时。
    cancel.cancel();
    let result = tokio::time::timeout(WAIT, task)
        .await
        .expect("取消后整个 run_controller 应在有限时间内返回（Bye 限时失效会出现此超时）")
        .expect("任务不应 panic");
    assert!(result.is_ok(), "取消应正常收尾，实得 {result:?}");
    assert_eq!(
        sink.closed.lock().unwrap().as_deref(),
        Some("用户中断"),
        "收尾原因应为用户中断，说明 on_closed 在 Bye 限时后仍被投递"
    );
}

/// 3. 命令通道关闭时循环必须退出，而不是空转（`recv()` 对已关闭通道每次都 `Ready(None)`）。
#[tokio::test]
async fn closed_command_channel_exits_loop() {
    let (a, b) = tokio::io::duplex(64 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let (peer_reader, _peer_writer) =
        controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;
    let _drain = spawn_drain(peer_reader);

    let sink = Arc::new(FakeSink::default());
    let (cmd_tx, cmd_rx) = mpsc::channel::<ControllerCommand>(4);
    let cancel = CancellationToken::new();
    let task = controller_task(Box::new(a), plan, cmd_rx, sink.clone(), cancel);

    // 等进入主循环后 drop 命令发送端。
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(cmd_tx);

    let result = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("命令通道关闭后循环应立即退出，而不是空转")
        .expect("任务不应 panic");
    assert!(
        result.is_ok(),
        "命令通道关闭应按正常结束处理，实得 {result:?}"
    );
    assert_eq!(
        sink.closed.lock().unwrap().as_deref(),
        Some("会话命令通道已关闭"),
        "收尾原因应指明命令通道关闭"
    );
}

/// 4. 会话一建立就发一次心跳，往返被算成延迟样本上报。
///
/// UI 的「开窗即有读数」全靠这一点：心跳 interval 的起点写成 `now + HEARTBEAT_INTERVAL` 时，
/// 首个样本要等满一个周期才出现，用户开窗看到的是空白。所以这里用 **300ms** 的上限锁住
/// 「立即」——远小于 [`HEARTBEAT_INTERVAL`]（1s），写成延迟起点必然超时。
#[tokio::test]
async fn session_start_reports_rtt_immediately() {
    let (a, b) = tokio::io::duplex(64 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let (mut peer_reader, mut peer_writer) =
        controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;

    // 被控端：把收到的 `Heartbeat` 回一个 `HeartbeatAck`（其余帧不管）。
    let peer = tokio::spawn(async move {
        while let Some(Ok(frame)) = peer_reader.next().await {
            if matches!(frame.message, SessionMessage::Heartbeat { .. })
                && peer_writer
                    .send(SessionFrame::control(SessionMessage::HeartbeatAck {
                        t2_us: 1,
                        t3_us: 2,
                    }))
                    .await
                    .is_err()
            {
                break;
            }
        }
    });

    let sink = Arc::new(FakeSink::default());
    let (_cmd_tx, cmd_rx) = mpsc::channel(4);
    let cancel = CancellationToken::new();
    let (stats_tx, mut stats_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_controller(
        Box::new(a),
        ControllerConfig {
            stats: SessionStatsReporter::new(stats_tx),
            ..config("sess-1", "TOK")
        },
        plan,
        cmd_rx,
        transfer_hub().0,
        sink,
        cancel.clone(),
    ));

    // 首个样本应是 RTT（心跳的起点取 `now`，首个 tick 立即到期）；解码侧读数要等 1s 的
    // QoS 窗口，故这里跳过非 RTT 事件，直到拿到 RTT 或超时。
    let rtt = tokio::time::timeout(Duration::from_millis(300), async {
        loop {
            match stats_rx.recv().await {
                Some(SessionStats::Rtt(rtt)) => break rtt,
                // 解码侧读数（每秒一条）先于 RTT 到达时跳过它。
                Some(_) => {}
                None => panic!("统计通道不该被关闭"),
            }
        }
    })
    .await
    .expect("会话建立后 300ms 内就该有延迟样本（首个 tick 立即到期）");
    assert!(
        rtt < Duration::from_millis(300),
        "内存管道 RTT 不该是 {rtt:?}"
    );

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, task).await;
    peer.abort();
}

/// 6. 控制器每秒发一条 `QosFeedback`（阶段 3 闭环的输入端；不新增协议变体）。
///
/// 首个 QoS tick 在 `+1s`，故这里用 1.5s 的上限锁住「每秒一条」；写成「不发」必然超时。
#[tokio::test]
async fn controller_sends_qos_feedback_periodically() {
    let (a, b) = tokio::io::duplex(64 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let (mut peer_reader, _peer_writer) =
        controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;

    let sink = Arc::new(FakeSink::default());
    let (_cmd_tx, cmd_rx) = mpsc::channel(4);
    let cancel = CancellationToken::new();
    let task = controller_task(Box::new(a), plan, cmd_rx, sink, cancel.clone());

    let saw = tokio::time::timeout(Duration::from_millis(1500), async {
        while let Some(Ok(frame)) = peer_reader.next().await {
            if matches!(frame.message, SessionMessage::QosFeedback { .. }) {
                return true;
            }
        }
        false
    })
    .await
    .expect("1.5s 内应收到一条 QosFeedback（每秒一条）");
    assert!(saw, "被控端应收到 QosFeedback");

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, task).await;
}

/// 7. 对端不再回 `HeartbeatAck` 时，必须在 `LIVENESS_TIMEOUT` 附近以**非主动**方式结束。
///
/// 中继停转发但 TCP 不断（半开/零窗口）时，对端不会给我们任何错误——没有这个判据，会话会
/// 永久冻结而 UI 仍显示在线。用 `start_paused` 的虚拟时钟跳过真实的 4s 等待。
#[tokio::test(start_paused = true)]
async fn heartbeat_timeout_ends_session_as_link_failure() {
    let (a, b) = tokio::io::duplex(64 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let (mut peer_reader, peer_writer) =
        controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;

    // 对端只排空、**从不回 HeartbeatAck**。writer 必须攥在手里：drop 掉会让控制器读到
    // EOF，会话将以「对端已关闭连接」提前结束，测到的就不是超时判据了。
    let peer = tokio::spawn(async move {
        let _keep_writer = peer_writer;
        while let Some(Ok(_frame)) = peer_reader.next().await {}
    });

    let sink = Arc::new(FakeSink::default());
    let (_cmd_tx, cmd_rx) = mpsc::channel(4);
    let cancel = CancellationToken::new();
    let task = controller_task(Box::new(a), plan, cmd_rx, sink.clone(), cancel);

    // 首个心跳立即发出，此后每 `HEARTBEAT_INTERVAL` 一拍；队首变老到 `LIVENESS_TIMEOUT`
    // 的那一拍判定超时。外层上限留足收尾余量，绝不能退化成「等 WAIT 超时」。
    let end = tokio::time::timeout(LIVENESS_TIMEOUT + Duration::from_secs(3), task)
        .await
        .expect("心跳超时后应结束会话，而不是永久冻结")
        .expect("任务不应 panic")
        .expect("心跳超时属于正常收尾（不是 IO 错误）");
    assert_eq!(end.reason, "对端心跳超时（链路可能已中断）");
    assert!(
        !end.deliberate,
        "心跳超时是链路故障，deliberate 必须为 false，否则不会触发自动重连"
    );
    assert_eq!(
        sink.closed.lock().unwrap().as_deref(),
        Some("对端心跳超时（链路可能已中断）"),
        "on_closed 也应收到同一原因"
    );
    peer.abort();
}

/// 8. 外部输入缓冲的整批事件按入队顺序写出，且连续鼠标移动只发最后一条。
///
/// 这是「输入不丢 + 合并」的接线锁：只测 `InputBuffer` 的纯逻辑不够，还要证明会话循环
/// 真的用 `drain()` 的返回值、按顺序写进 `SessionMessage::Input`。
#[tokio::test]
async fn buffered_input_is_written_in_order_and_merged() {
    let (a, b) = tokio::io::duplex(64 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let (mut peer_reader, mut peer_writer) =
        controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;

    // 被控端：应答心跳，并把收到的输入事件按线上顺序转发出来。
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel::<InputEvent>();
    let peer = tokio::spawn(async move {
        while let Some(Ok(frame)) = peer_reader.next().await {
            match frame.message {
                SessionMessage::Heartbeat { .. } => {
                    if peer_writer
                        .send(SessionFrame::control(SessionMessage::HeartbeatAck {
                            t2_us: 1,
                            t3_us: 2,
                        }))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                SessionMessage::Input(event) => {
                    if seen_tx.send(event).is_err() {
                        break;
                    }
                }
                _ => {}
            }
        }
    });

    let input = Arc::new(InputBuffer::new());
    // 连续两条移动合并成最后一条；抬起事件必须原样排队。
    input.push(InputEvent::MouseMove {
        x: 1,
        y: 0,
        display: 0,
    });
    input.push(InputEvent::MouseMove {
        x: 2,
        y: 0,
        display: 0,
    });
    let key_up = InputEvent::Key(KeyEvent {
        code: 13,
        pressed: false,
        text: None,
        modifiers: 0,
    });
    input.push(key_up.clone());

    let sink = Arc::new(FakeSink::default());
    let (_cmd_tx, cmd_rx) = mpsc::channel(4);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(run_controller_with_input(
        Box::new(a),
        config("sess-1", "TOK"),
        plan,
        cmd_rx,
        Arc::clone(&input),
        transfer_hub().0,
        sink,
        cancel.clone(),
    ));

    let first = tokio::time::timeout(WAIT, seen_rx.recv())
        .await
        .expect("首个输入事件应及时写出")
        .expect("输入转发通道不应关闭");
    let second = tokio::time::timeout(WAIT, seen_rx.recv())
        .await
        .expect("抬起事件应及时写出")
        .expect("输入转发通道不应关闭");
    assert_eq!(
        first,
        InputEvent::MouseMove {
            x: 2,
            y: 0,
            display: 0
        },
        "连续移动应只发最后一条"
    );
    assert_eq!(second, key_up, "抬起事件必须原样送达且排在移动之后");

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, task).await;
    peer.abort();
}

/// 5. 取消与命令发送端**同时**失效时，必须判定为「用户中断」，而不是「命令通道已关闭」。
///
/// 这正是 `abort_active` 的真实时序：`conclude_session` 背靠背地 fire 取消、drop `cmd_tx`，
/// 本循环下一次轮询时两个分支同时就绪。没有 `biased` 时随机轮询会有一半概率走
/// `recv() == None` 分支，把一次「用户主动挂断」记成 `deliberate: false`——本端随即会去
/// **自动重连用户刚刚亲手结束的会话**，发给对端的 `Bye.reason` 也跟着变成错的。
///
/// 两个信号在测试任务里同步 fire（中间不让出执行权），故任务被轮询时二者必然同时就绪；
/// 单轮的「漏判」概率约 1/2，重复 [`RACE_ROUNDS`] 次把漏网概率压到可忽略——真按随机轮询
/// 跑的实现在这里必然失败。等待首个心跳（起点取 `now`，首个 tick 立即到期）作为「已进入
/// 主循环」的确定信号，比 sleep 一个猜出来的时长可靠。
#[tokio::test]
async fn cancel_wins_over_closed_command_channel() {
    for round in 0..RACE_ROUNDS {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
        let (mut peer_reader, _peer_writer) =
            controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;

        // 被控端只观察首个心跳并继续排空（让收尾的 `Bye` 能落地）。
        let ready = Arc::new(Notify::new());
        let peer_ready = ready.clone();
        tokio::spawn(async move {
            while let Some(Ok(frame)) = peer_reader.next().await {
                if matches!(frame.message, SessionMessage::Heartbeat { .. }) {
                    peer_ready.notify_one();
                }
            }
        });

        let sink = Arc::new(FakeSink::default());
        let (cmd_tx, cmd_rx) = mpsc::channel::<ControllerCommand>(4);
        let cancel = CancellationToken::new();
        let task = controller_task(Box::new(a), plan, cmd_rx, sink.clone(), cancel.clone());

        tokio::time::timeout(WAIT, ready.notified())
            .await
            .expect("会话应进入主循环并发出首个心跳");

        // 同步 fire：轮询时取消与命令通道关闭同时就绪。
        cancel.cancel();
        drop(cmd_tx);

        let end = tokio::time::timeout(WAIT, task)
            .await
            .expect("取消后循环必须退出")
            .expect("任务不应 panic")
            .expect("取消属正常收尾");
        assert_eq!(
            end.reason, "用户中断",
            "第 {round} 轮：取消应压过命令通道关闭"
        );
        assert!(
            end.deliberate,
            "第 {round} 轮：用户主动中断必须是 deliberate，否则会触发自动重连"
        );
        assert_eq!(
            sink.closed.lock().unwrap().as_deref(),
            Some("用户中断"),
            "第 {round} 轮：on_closed 的原因也应与之一致"
        );
    }
}

/// 声明支持 HEVC 4:4:4 的假解码器工厂（只用于验证 offer 判定）。
#[derive(Debug)]
struct Claim444DecoderFactory;

impl VideoDecoderFactory for Claim444DecoderFactory {
    fn codec(&self) -> CodecId {
        CodecId::H265
    }

    fn create(&self) -> RemoteResult<Box<dyn VideoDecoderApi>> {
        Err(RemoteError::Platform("仅用于能力判定测试".to_owned()))
    }

    fn supports_h265_444(&self) -> bool {
        true
    }
}

/// `CodecOffer.h265_444` 必须同时满足「H.265 偏好打开」与「解码器工厂声明支持 4:4:4」。
#[test]
fn h265_444_offer_requires_preference_and_factory_capability() {
    let capable: Arc<dyn VideoDecoderFactory> = Arc::new(Claim444DecoderFactory);
    let plain: Arc<dyn VideoDecoderFactory> = vp9_decoder_factory();
    assert!(offer_h265_444(true, Some(&capable)));
    assert!(
        !offer_h265_444(false, Some(&capable)),
        "偏好关闭时不得声明 HEVC 4:4:4"
    );
    assert!(
        !offer_h265_444(true, Some(&plain)),
        "默认工厂不支持 4:4:4（trait 默认值必须为 false）"
    );
    assert!(!offer_h265_444(true, None), "没有解码器工厂时不得声明");
}

/// 控制端 `CodecOffer.want_444` 是**请求偏好**的直通：由 [`ControllerConfig::prefer_444`]
/// 决定，与解码能力无关（是否采纳由被控端 `allow_444` 决定）。
#[test]
fn codec_offer_want_444_follows_controller_request_preference() {
    let mut cfg = config("sess-1", "TOK");
    cfg.prefer_444 = true;
    match codec_offer(&cfg) {
        SessionMessage::CodecOffer { want_444, .. } => {
            assert!(want_444, "prefer_444=true 时请求应经 want_444 上线");
        }
        other => panic!("应为 CodecOffer，实际 {other:?}"),
    }
    cfg.prefer_444 = false;
    match codec_offer(&cfg) {
        SessionMessage::CodecOffer { want_444, .. } => {
            assert!(!want_444, "prefer_444=false 时不得请求 4:4:4");
        }
        other => panic!("应为 CodecOffer，实际 {other:?}"),
    }
}

/// 控制端关闭「优先 H.265」后，`CodecOffer` 不得声明 H.265 / HEVC 4:4:4，只保留 H.264 + VP9；
/// 被控端据此经 `choose_codec` 回退选 H.264。重新打开偏好则恢复声明 H.265 与 4:4:4。
#[test]
fn codec_offer_h265_follows_preference_and_falls_back_to_h264() {
    /// 只声明 codec 能力的普通解码器工厂（不涉及 4:4:4）。
    #[derive(Debug)]
    struct PlainDecoderFactory(CodecId);
    impl VideoDecoderFactory for PlainDecoderFactory {
        fn codec(&self) -> CodecId {
            self.0
        }
        fn create(&self) -> RemoteResult<Box<dyn VideoDecoderApi>> {
            Err(RemoteError::Platform("仅用于能力判定测试".to_owned()))
        }
    }
    let mut cfg = config("sess-1", "TOK");
    cfg.h264_decoder_factory = Some(Arc::new(PlainDecoderFactory(CodecId::H264)));
    cfg.h265_decoder_factory = Some(Arc::new(Claim444DecoderFactory));
    cfg.prefer_h265 = false;
    cfg.prefer_444 = true;
    match codec_offer(&cfg) {
        SessionMessage::CodecOffer {
            h264,
            vp9,
            h265,
            h265_444,
            want_444,
        } => {
            assert!(h264 && vp9, "H.264 / VP9 能力不受 H.265 偏好影响");
            assert!(!h265, "关闭优先 H.265 后不得声明 H.265");
            assert!(!h265_444, "关闭优先 H.265 后不得声明 HEVC 4:4:4");
            assert!(
                want_444,
                "want_444 仍按 prefer_444 透传（由被控端决定是否允许）"
            );
        }
        other => panic!("应为 CodecOffer，实际 {other:?}"),
    }
    cfg.prefer_h265 = true;
    match codec_offer(&cfg) {
        SessionMessage::CodecOffer { h265, h265_444, .. } => {
            assert!(h265, "开启偏好时应声明 H.265");
            assert!(h265_444, "开启偏好且工厂支持 4:4:4 时应声明 HEVC 4:4:4");
        }
        other => panic!("应为 CodecOffer，实际 {other:?}"),
    }
}

/// 假解码器记录到的生命周期调用（按发生顺序）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum DecoderCall {
    /// `configure(width, height)`。
    Configure(u32, u32),
    /// `decode(..)`。
    Decode,
}

/// 记录创建次数与生命周期调用的假解码器工厂。
#[derive(Debug)]
struct RecordingDecoderFactory {
    codec: CodecId,
    created: Arc<std::sync::atomic::AtomicUsize>,
    calls: Arc<Mutex<Vec<DecoderCall>>>,
}

impl VideoDecoderFactory for RecordingDecoderFactory {
    fn codec(&self) -> CodecId {
        self.codec
    }

    fn create(&self) -> RemoteResult<Box<dyn VideoDecoderApi>> {
        self.created.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(RecordingDecoder {
            calls: Arc::clone(&self.calls),
        }))
    }
}

/// 假解码器：记录 `configure` / `decode` 顺序，固定返回一帧 2×2。
struct RecordingDecoder {
    calls: Arc<Mutex<Vec<DecoderCall>>>,
}

impl VideoDecoderApi for RecordingDecoder {
    fn configure(&mut self, width: u32, height: u32) -> RemoteResult<()> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(DecoderCall::Configure(width, height));
        Ok(())
    }

    fn decode(&mut self, _data: &[u8]) -> RemoteResult<Option<crate::video::DecodedVideoFrame>> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(DecoderCall::Decode);
        Ok(Some(crate::video::DecodedVideoFrame {
            width: 2,
            height: 2,
            rgba: vec![0u8; 2 * 2 * 4],
            nv12: None,
            surface_id: 0,
        }))
    }
}

/// 记录收到帧数的假上报目标。
#[derive(Default)]
struct CountingSink {
    frames: std::sync::atomic::AtomicUsize,
}

impl FrameSink for CountingSink {
    fn on_displays(&self, _displays: Vec<DisplayInfo>) {}
    fn on_frame(&self, _frame: DecodedFrame) {
        self.frames.fetch_add(1, Ordering::SeqCst);
    }
    fn on_closed(&self, _reason: String) {}
}

/// **协商不变量**：`CodecSelect{H264}` 必须让解码任务改用注入的 H.264 工厂建解码器。
///
/// 破坏它会怎样：控制器仍然建 VP9 解码器，H.264 字节流每帧解码失败 → 无限请求关键帧，
/// 画面永远黑屏。这里用记录创建次数的假工厂做机械断言。
#[tokio::test]
async fn codec_select_uses_injected_h264_decoder_factory() {
    let queue = Arc::new(DecodeQueue::new());
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<DecodeNotice>();
    let sink = Arc::new(CountingSink::default());
    let cancel = CancellationToken::new();
    let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
        codec: CodecId::H264,
        created: Arc::clone(&created),
        calls: Arc::clone(&calls),
    });
    let task = tokio::spawn(decode_loop(
        Arc::clone(&queue),
        notice_tx,
        sink.clone(),
        cancel.clone(),
        Arc::new(DecodeShared::new()),
        Some(factory),
        None,
        SessionStatsReporter::noop(),
    ));

    queue.push(DecodeJob::SelectCodec(CodecId::H264));
    queue.push(DecodeJob::Packet {
        display: 0,
        seq: 1,
        codec: CodecId::H264,
        flags: VIDEO_FLAG_KEYFRAME,
        width: 2,
        height: 2,
        data: vec![1, 2, 3],
        capture_ts_us: 0,
        recv_us: 0,
    });

    // 等解码任务真的建了解码器并投出一帧。
    let decoded = tokio::time::timeout(WAIT, async {
        for _ in 0..200 {
            if sink.frames.load(Ordering::SeqCst) >= 1 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    })
    .await
    .expect("解码任务应及时出帧");
    assert!(decoded, "应收到解码帧");
    assert_eq!(
        created.load(Ordering::SeqCst),
        1,
        "H.264 选择必须由注入的工厂创建解码器（且只建一次）"
    );
    assert_eq!(
        calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_slice(),
        &[DecoderCall::Configure(2, 2), DecoderCall::Decode],
        "首个包必须先 configure 编码尺寸再 decode"
    );

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, task).await;
}

/// **协商不变量（H.265）**：`CodecSelect{H265}` 必须让解码任务改用注入的 H.265 工厂。
///
/// 与 H.264 用例同构：破坏它会用 VP9 解码器去解 HEVC 码流，画面永远黑屏。这里用
/// 记录创建次数的假工厂做机械断言，并确认它**没有**误用 H.264 工厂。
#[tokio::test]
async fn codec_select_uses_injected_h265_decoder_factory() {
    let queue = Arc::new(DecodeQueue::new());
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<DecodeNotice>();
    let sink = Arc::new(CountingSink::default());
    let cancel = CancellationToken::new();
    let h265_created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let h264_created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let h265_factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
        codec: CodecId::H265,
        created: Arc::clone(&h265_created),
        calls: Arc::clone(&calls),
    });
    let h264_factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
        codec: CodecId::H264,
        created: Arc::clone(&h264_created),
        calls: Arc::clone(&calls),
    });
    let task = tokio::spawn(decode_loop(
        Arc::clone(&queue),
        notice_tx,
        sink.clone(),
        cancel.clone(),
        Arc::new(DecodeShared::new()),
        Some(h264_factory),
        Some(h265_factory),
        SessionStatsReporter::noop(),
    ));

    queue.push(DecodeJob::SelectCodec(CodecId::H265));
    queue.push(DecodeJob::Packet {
        display: 0,
        seq: 1,
        codec: CodecId::H265,
        flags: VIDEO_FLAG_KEYFRAME,
        width: 2,
        height: 2,
        data: vec![1, 2, 3],
        capture_ts_us: 0,
        recv_us: 0,
    });

    let decoded = tokio::time::timeout(WAIT, async {
        for _ in 0..200 {
            if sink.frames.load(Ordering::SeqCst) >= 1 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    })
    .await
    .expect("解码任务应及时出帧");
    assert!(decoded, "应收到解码帧");
    assert_eq!(
        h265_created.load(Ordering::SeqCst),
        1,
        "H.265 选择必须由注入的 H.265 工厂创建解码器（且只建一次）"
    );
    assert_eq!(
        h264_created.load(Ordering::SeqCst),
        0,
        "选择 H.265 时不得创建 H.264 解码器"
    );

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, task).await;
}

/// **解码器生命周期**：首个包先 `configure` 再 `decode`；尺寸不变不重复 configure；
/// 尺寸变化再次 configure。
///
/// 这是 H.264 硬件解码器的硬需求：MFT 必须在建/重建时知道 `MF_MT_FRAME_SIZE`，而尺寸只
/// 存在于 `VideoPacket` 里（`ScreenConfig` 不经过解码队列）。VP9 用默认空实现，不受影响。
#[tokio::test]
async fn decoder_configure_runs_on_first_packet_and_on_size_change_only() {
    let queue = Arc::new(DecodeQueue::new());
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<DecodeNotice>();
    let sink = Arc::new(CountingSink::default());
    let cancel = CancellationToken::new();
    let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
        codec: CodecId::H264,
        created: Arc::clone(&created),
        calls: Arc::clone(&calls),
    });
    let task = tokio::spawn(decode_loop(
        Arc::clone(&queue),
        notice_tx,
        sink.clone(),
        cancel.clone(),
        Arc::new(DecodeShared::new()),
        Some(factory),
        None,
        SessionStatsReporter::noop(),
    ));

    queue.push(DecodeJob::SelectCodec(CodecId::H264));

    let packet = |seq: u64, flags: u8, width: u32, height: u32| DecodeJob::Packet {
        display: 0,
        seq,
        codec: CodecId::H264,
        flags,
        width,
        height,
        data: vec![1, 2, 3],
        capture_ts_us: 0,
        recv_us: 0,
    };
    // 首包（关键帧）→ configure + decode。
    queue.push(packet(1, VIDEO_FLAG_KEYFRAME, 64, 48));
    // 同尺寸 → 只 decode，不重复 configure。
    queue.push(packet(2, 0, 64, 48));
    // 尺寸变化（关键帧）→ 再次 configure + decode。
    queue.push(packet(3, VIDEO_FLAG_KEYFRAME, 96, 64));

    let decoded = tokio::time::timeout(WAIT, async {
        for _ in 0..200 {
            if sink.frames.load(Ordering::SeqCst) >= 3 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    })
    .await
    .expect("解码任务应及时出帧");
    assert!(decoded, "应收到 3 帧");

    assert_eq!(
        calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_slice(),
        &[
            DecoderCall::Configure(64, 48),
            DecoderCall::Decode,
            DecoderCall::Decode,
            DecoderCall::Configure(96, 64),
            DecoderCall::Decode,
        ],
        "首个包先 configure；同尺寸不重复；尺寸变化再 configure"
    );
    assert_eq!(created.load(Ordering::SeqCst), 1, "尺寸变化不应重建解码器");

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, task).await;
}

// ── 协议 v5 脏矩形补丁（控制器侧）────────────────────────────────

/// 上报目标看到的事件（顺序即 [`FrameSink`] 的调用顺序）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum PatchEvent {
    /// 一帧全帧。
    Frame,
    /// 一批补丁。
    Patch(DecodedPatch),
}

/// 记录全帧/补丁及其**调用顺序**的假上报目标。
#[derive(Default)]
struct PatchSink {
    frames: std::sync::atomic::AtomicUsize,
    events: Mutex<Vec<PatchEvent>>,
}

impl FrameSink for PatchSink {
    fn on_displays(&self, _displays: Vec<DisplayInfo>) {}
    fn on_frame(&self, _frame: DecodedFrame) {
        self.frames.fetch_add(1, Ordering::SeqCst);
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(PatchEvent::Frame);
    }
    fn on_patch(&self, patch: DecodedPatch) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(PatchEvent::Patch(patch));
    }
    fn on_closed(&self, _reason: String) {}
}

impl PatchSink {
    fn frames(&self) -> usize {
        self.frames.load(Ordering::SeqCst)
    }

    /// 已上屏的补丁批（按到达顺序）。
    fn patches(&self) -> Vec<DecodedPatch> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(|event| match event {
                PatchEvent::Patch(patch) => Some(patch.clone()),
                PatchEvent::Frame => None,
            })
            .collect()
    }

    /// 取走最早一批尚未取走的补丁。
    fn take_next_patch(&self) -> Option<DecodedPatch> {
        let mut guard = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let index = guard
            .iter()
            .position(|event| matches!(event, PatchEvent::Patch(_)))?;
        match guard.remove(index) {
            PatchEvent::Patch(patch) => Some(patch),
            PatchEvent::Frame => None,
        }
    }
}

/// 解码任务测试装置：H.264 假工厂 + 记录型 sink + 通知接收端。
struct DecodeHarness {
    queue: Arc<DecodeQueue>,
    notices: mpsc::UnboundedReceiver<DecodeNotice>,
    sink: Arc<PatchSink>,
    created: Arc<std::sync::atomic::AtomicUsize>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl DecodeHarness {
    fn spawn() -> Self {
        let queue = Arc::new(DecodeQueue::new());
        let (notice_tx, notices) = mpsc::unbounded_channel::<DecodeNotice>();
        let sink = Arc::new(PatchSink::default());
        let cancel = CancellationToken::new();
        let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
            codec: CodecId::H264,
            created: Arc::clone(&created),
            calls: Arc::new(Mutex::new(Vec::new())),
        });
        let task = tokio::spawn(decode_loop(
            Arc::clone(&queue),
            notice_tx,
            sink.clone(),
            cancel.clone(),
            Arc::new(DecodeShared::new()),
            Some(factory),
            None,
            SessionStatsReporter::noop(),
        ));
        Self {
            queue,
            notices,
            sink,
            created,
            cancel,
            task,
        }
    }

    /// 走完「选 codec → 首帧关键帧」，让解码任务进入可应用补丁的状态。
    async fn prime(&self, width: u32, height: u32) {
        self.queue.push(DecodeJob::SelectCodec(CodecId::H264));
        self.queue.push(DecodeJob::Packet {
            display: 0,
            seq: 1,
            codec: CodecId::H264,
            flags: VIDEO_FLAG_KEYFRAME,
            width,
            height,
            data: vec![1, 2, 3],
            capture_ts_us: 0,
            recv_us: 0,
        });
        let decoded = tokio::time::timeout(WAIT, async {
            for _ in 0..200 {
                if self.sink.frames() >= 1 {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            false
        })
        .await
        .expect("解码任务应及时出帧");
        assert!(decoded, "prime 应解出一个全帧");
    }

    fn region(&self, width: u32, height: u32, rects: Vec<RegionRect>) {
        self.queue.push(DecodeJob::Region {
            display: 0,
            width,
            height,
            rects,
            capture_ts_us: 0,
            recv_us: 0,
        });
    }

    /// 等一批补丁上屏（解码是异步的）。
    async fn next_patch(&self) -> DecodedPatch {
        tokio::time::timeout(WAIT, async {
            loop {
                if let Some(patch) = self.sink.take_next_patch() {
                    return patch;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("应收到补丁批")
    }

    /// 等解码任务报告「参考链断了」；返回 `(显示器, 原因)`。
    async fn expect_keyframe(&mut self) -> (u32, KeyframeReason) {
        loop {
            match tokio::time::timeout(WAIT, self.notices.recv())
                .await
                .expect("补丁被丢弃时必须报告断链")
                .expect("通知通道不应关闭")
            {
                DecodeNotice::Broken { display, reason } => return (display, reason),
                // 只要解码成功就会有一条 `Satisfied`，跳过它继续等断链通知。
                DecodeNotice::Satisfied => {}
            }
        }
    }
}

impl Drop for DecodeHarness {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

/// 断言通知通道里没有「参考链断了」（`Satisfied` 忽略不计）。
fn assert_no_break(notices: &mut mpsc::UnboundedReceiver<DecodeNotice>) {
    while let Ok(notice) = notices.try_recv() {
        assert!(
            !matches!(notice, DecodeNotice::Broken { .. }),
            "不应报告断链，实得 {notice:?}"
        );
    }
}

/// **解压正确性**：zstd 矩形与原始矩形都要原样变成 [`ScreenPatch`] 交给 sink。
#[tokio::test]
async fn region_update_delivers_zstd_and_raw_rects() {
    let mut harness = DecodeHarness::spawn();
    harness.prime(8, 8).await;

    let zstd_nv12 = vec![0x11_u8; 4 * 4 * 3 / 2];
    let zstd_data = zstd::bulk::compress(&zstd_nv12, 1).expect("压缩应成功");
    let raw_nv12 = vec![0x22_u8; 2 * 2 * 3 / 2];
    harness.region(
        8,
        8,
        vec![
            RegionRect {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
                flags: REGION_FLAG_ZSTD,
                data: zstd_data,
            },
            RegionRect {
                x: 4,
                y: 4,
                width: 2,
                height: 2,
                flags: 0,
                data: raw_nv12.clone(),
            },
        ],
    );

    let patch = harness.next_patch().await;
    assert_eq!(patch.display, 0);
    assert_eq!((patch.width, patch.height), (8, 8));
    assert_eq!(
        patch.rects,
        vec![
            ScreenPatch {
                x: 0,
                y: 0,
                width: 4,
                height: 4,
                nv12: zstd_nv12,
            },
            ScreenPatch {
                x: 4,
                y: 4,
                width: 2,
                height: 2,
                nv12: raw_nv12,
            },
        ],
        "两种 flags 都应解成同一份紧包 NV12"
    );
    assert_no_break(&mut harness.notices);
}

/// **基底不存在**：首个全帧之前到达的补丁没有可应用的目标，必须丢弃并请求关键帧。
#[tokio::test]
async fn region_update_before_any_video_packet_drops_and_requests_keyframe() {
    let mut harness = DecodeHarness::spawn();
    // 只选 codec、不投视频包：`configured_dims` 仍为空。
    harness.queue.push(DecodeJob::SelectCodec(CodecId::H264));
    harness.region(
        8,
        8,
        vec![RegionRect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            flags: 0,
            data: vec![0_u8; 6],
        }],
    );

    assert_eq!(
        harness.expect_keyframe().await,
        (0, KeyframeReason::DecodeError)
    );
    assert!(
        harness.sink.patches().is_empty(),
        "没有全帧基底时补丁不得上屏"
    );
}

/// 起一个已 prime 的解码任务，投一批非法补丁，断言「丢弃 + 请求关键帧 + 零上屏」。
async fn assert_bad_region_requests_keyframe(rect: RegionRect) {
    let mut harness = DecodeHarness::spawn();
    harness.prime(8, 8).await;
    harness.region(8, 8, vec![rect]);
    assert_eq!(
        harness.expect_keyframe().await,
        (0, KeyframeReason::DecodeError)
    );
    assert!(harness.sink.patches().is_empty(), "非法补丁不得上屏");
}

/// **载荷损坏/长度不符**：解压失败与原始长度错误都必须整批丢弃并请求关键帧。
#[tokio::test]
async fn corrupt_or_mismatched_region_payload_requests_keyframe() {
    // 不是合法 zstd 帧（魔数都不对）。
    assert_bad_region_requests_keyframe(RegionRect {
        x: 0,
        y: 0,
        width: 2,
        height: 2,
        flags: REGION_FLAG_ZSTD,
        data: vec![0xFF, 0x00, 0x13],
    })
    .await;
    // 未压缩但长度不等于 2*2*3/2 = 6。
    assert_bad_region_requests_keyframe(RegionRect {
        x: 0,
        y: 0,
        width: 2,
        height: 2,
        flags: 0,
        data: vec![0_u8; 5],
    })
    .await;
}

/// **几何非法**：奇数坐标/奇数尺寸/越界都必须拒绝（否则 UV 会错位或写出缓冲）。
#[tokio::test]
async fn invalid_region_geometry_requests_keyframe() {
    // 奇数 X。
    assert_bad_region_requests_keyframe(RegionRect {
        x: 1,
        y: 0,
        width: 2,
        height: 2,
        flags: 0,
        data: vec![0_u8; 6],
    })
    .await;
    // 奇数高度。
    assert_bad_region_requests_keyframe(RegionRect {
        x: 0,
        y: 0,
        width: 2,
        height: 3,
        flags: 0,
        data: vec![0_u8; 9],
    })
    .await;
    // 越界：x + width = 10 > 8。
    assert_bad_region_requests_keyframe(RegionRect {
        x: 6,
        y: 0,
        width: 4,
        height: 2,
        flags: 0,
        data: vec![0_u8; 12],
    })
    .await;
}

/// **顺序保证**：全帧先于它的补丁到达 sink（同一条解码队列 ⇒ 调用顺序即线上顺序）。
///
/// 破坏它会怎样：UI 把补丁拼到一块还没建立的合成帧上（或拼到上一帧上），画面缺块。
#[tokio::test]
async fn patch_is_delivered_after_the_full_frame_it_builds_on() {
    let harness = DecodeHarness::spawn();
    harness.prime(8, 8).await;
    harness.region(
        8,
        8,
        vec![RegionRect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            flags: 0,
            data: vec![7_u8; 6],
        }],
    );
    // 等补丁上屏，但**不要取走**事件——下面要检查完整顺序。
    tokio::time::timeout(WAIT, async {
        loop {
            if !harness.sink.patches().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("应收到补丁批");

    let events = harness
        .sink
        .events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(events.len(), 2, "一次全帧 + 一批补丁只应产生两个事件");
    assert!(
        matches!(events.first(), Some(PatchEvent::Frame)),
        "首个事件必须是全帧"
    );
    assert!(
        matches!(events.get(1), Some(PatchEvent::Patch(_))),
        "补丁必须排在它的基底全帧之后"
    );
}

/// 造一条视频包（内容无所谓，解码器是假的）。
fn packet(seq: u64, keyframe: bool) -> DecodeJob {
    DecodeJob::Packet {
        display: 0,
        seq,
        codec: CodecId::H264,
        flags: if keyframe { VIDEO_FLAG_KEYFRAME } else { 0 },
        width: 2,
        height: 2,
        data: vec![1, 2, 3],
        capture_ts_us: 0,
        recv_us: 0,
    }
}

/// 造一批补丁。
fn patch_batch() -> DecodeJob {
    DecodeJob::Region {
        display: 0,
        width: 2,
        height: 2,
        rects: vec![RegionRect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            flags: 0,
            data: vec![0_u8; 6],
        }],
        capture_ts_us: 0,
        recv_us: 0,
    }
}

// ── W4-2 解码全部、呈现最新 / W4-3 慢解码健康兜底 ─────────────────────

/// 记录 `on_frame`（呈现）与 `on_frame_stale`（跳过呈现的零拷贝占位帧）序号的假上报目标。
#[derive(Default)]
struct SeqSink {
    presented: Mutex<Vec<u64>>,
    stale: Mutex<Vec<u64>>,
}

impl SeqSink {
    fn presented(&self) -> Vec<u64> {
        self.presented
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn stale(&self) -> Vec<u64> {
        self.stale
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl FrameSink for SeqSink {
    fn on_displays(&self, _displays: Vec<DisplayInfo>) {}
    fn on_frame(&self, frame: DecodedFrame) {
        self.presented
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(frame.seq);
    }
    fn on_frame_stale(&self, frame: DecodedFrame) {
        self.stale
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(frame.seq);
    }
    fn on_closed(&self, _reason: String) {}
}

/// 记录全帧（带序号）/ 补丁顺序的假上报目标（验证补丁永不被呈现节流）。
#[derive(Default)]
struct PatchSeqSink {
    events: Mutex<Vec<PatchSeqEvent>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PatchSeqEvent {
    Frame(u64),
    Patch,
}

impl FrameSink for PatchSeqSink {
    fn on_displays(&self, _displays: Vec<DisplayInfo>) {}
    fn on_frame(&self, frame: DecodedFrame) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(PatchSeqEvent::Frame(frame.seq));
    }
    fn on_patch(&self, _patch: DecodedPatch) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(PatchSeqEvent::Patch);
    }
    fn on_closed(&self, _reason: String) {}
}

/// 造一条带采集时间戳的视频包（W4-2 年龄陈旧 / W4-3 帧间隔估计用）。
fn packet_at(seq: u64, keyframe: bool, capture_ts_us: u64) -> DecodeJob {
    DecodeJob::Packet {
        display: 0,
        seq,
        codec: CodecId::H264,
        flags: if keyframe { VIDEO_FLAG_KEYFRAME } else { 0 },
        width: 2,
        height: 2,
        data: vec![1, 2, 3],
        capture_ts_us,
        recv_us: 0,
    }
}

/// 起一个 `decode_loop`（自定义 sink + 注入 H.264 工厂），返回测试所需句柄。
fn spawn_decode_loop<S: FrameSink>(
    sink: Arc<S>,
    factory: Arc<dyn VideoDecoderFactory>,
) -> (
    Arc<DecodeQueue>,
    mpsc::UnboundedReceiver<DecodeNotice>,
    Arc<DecodeShared>,
    CancellationToken,
    tokio::task::JoinHandle<()>,
) {
    let sink: Arc<dyn FrameSink> = sink;
    let queue = Arc::new(DecodeQueue::new());
    let (notice_tx, notices) = mpsc::unbounded_channel::<DecodeNotice>();
    let shared = Arc::new(DecodeShared::new());
    let cancel = CancellationToken::new();
    let task = tokio::spawn(decode_loop(
        Arc::clone(&queue),
        notice_tx,
        sink,
        cancel.clone(),
        Arc::clone(&shared),
        Some(factory),
        None,
        SessionStatsReporter::noop(),
    ));
    (queue, notices, shared, cancel, task)
}

/// 每次 `decode` 固定耗时 `sleep` 的假解码器工厂（W4-3 慢解码用例）。
#[derive(Debug)]
struct TimedDecoderFactory {
    sleep: Duration,
    created: Arc<std::sync::atomic::AtomicUsize>,
    dropped: Arc<std::sync::atomic::AtomicUsize>,
    decode_calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl VideoDecoderFactory for TimedDecoderFactory {
    fn codec(&self) -> CodecId {
        CodecId::H264
    }

    fn create(&self) -> RemoteResult<Box<dyn VideoDecoderApi>> {
        self.created.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(TimedDecoder {
            sleep: self.sleep,
            dropped: Arc::clone(&self.dropped),
            decode_calls: Arc::clone(&self.decode_calls),
        }))
    }
}

/// 固定耗时、丢弃时递增计数的假解码器。
#[derive(Debug)]
struct TimedDecoder {
    sleep: Duration,
    dropped: Arc<std::sync::atomic::AtomicUsize>,
    decode_calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl Drop for TimedDecoder {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

impl VideoDecoderApi for TimedDecoder {
    fn decode(&mut self, _data: &[u8]) -> RemoteResult<Option<crate::video::DecodedVideoFrame>> {
        self.decode_calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.sleep);
        Ok(Some(crate::video::DecodedVideoFrame {
            width: 2,
            height: 2,
            rgba: vec![0_u8; 2 * 2 * 4],
            nv12: None,
            surface_id: 0,
        }))
    }
}

/// **W4-2 纯状态机**：连续积压时每 ≤4 帧呈现一次（不冻结、不逐帧慢放）；
/// 追平后的最新帧立即呈现；IDR、补丁基底帧始终呈现并清零计数；`reset` 清连续计数。
#[test]
fn present_throttle_presents_at_least_once_per_four_stale_frames() {
    let ctx = |keyframe: bool, stale: bool, patch_pending: bool| PresentContext {
        keyframe,
        stale,
        patch_pending,
    };
    // 连续 20 帧积压：跳过 3 帧 → 第 4 帧强制呈现（呈现间隔 ≤ 4 帧）。
    let mut throttle = PresentThrottle::new();
    let outcomes: Vec<PresentOutcome> = (0..20)
        .map(|_| throttle.decide(ctx(false, true, false)))
        .collect();
    let mut skipped_run = 0_u32;
    for (index, outcome) in outcomes.iter().enumerate() {
        match outcome {
            PresentOutcome::Skipped => {
                skipped_run += 1;
                assert!(
                    skipped_run < STALE_PRESENT_EVERY,
                    "呈现间隔不得超过 {STALE_PRESENT_EVERY} 帧（index={index}）"
                );
            }
            PresentOutcome::ForcedStale => {
                skipped_run = 0;
                assert_eq!(index % 4, 3, "第 {} 帧应到期强制呈现", index + 1);
            }
            PresentOutcome::Fresh => panic!("积压的普通帧不应判为 Fresh"),
        }
    }

    // 按年龄陈旧与按积压陈旧同款节流；追平的下一帧（不陈旧）立即呈现并清零计数。
    let mut throttle = PresentThrottle::new();
    for _ in 0..3 {
        assert_eq!(
            throttle.decide(ctx(false, true, false)),
            PresentOutcome::Skipped
        );
    }
    assert_eq!(
        throttle.decide(ctx(false, false, false)),
        PresentOutcome::Fresh
    );
    // 清零后再来 3 帧陈旧才到期强制呈现（不是从旧计数继续）。
    for _ in 0..3 {
        assert_eq!(
            throttle.decide(ctx(false, true, false)),
            PresentOutcome::Skipped
        );
    }
    assert_eq!(
        throttle.decide(ctx(false, true, false)),
        PresentOutcome::ForcedStale
    );

    // IDR 始终呈现（即使积压/老化），并清零连续计数。
    let mut throttle = PresentThrottle::new();
    assert_eq!(
        throttle.decide(ctx(false, true, false)),
        PresentOutcome::Skipped
    );
    assert_eq!(
        throttle.decide(ctx(true, true, false)),
        PresentOutcome::Fresh
    );
    assert_eq!(
        throttle.decide(ctx(false, true, false)),
        PresentOutcome::Skipped
    );

    // 补丁基底帧始终呈现（补丁本身不经过节流）。
    let mut throttle = PresentThrottle::new();
    assert_eq!(
        throttle.decide(ctx(false, true, true)),
        PresentOutcome::Fresh
    );

    // reset（Reset / codec 切换 / 慢解码重建）清连续计数。
    let mut throttle = PresentThrottle::new();
    for _ in 0..2 {
        assert_eq!(
            throttle.decide(ctx(false, true, false)),
            PresentOutcome::Skipped
        );
    }
    throttle.reset();
    for _ in 0..3 {
        assert_eq!(
            throttle.decide(ctx(false, true, false)),
            PresentOutcome::Skipped
        );
    }
    assert_eq!(
        throttle.decide(ctx(false, true, false)),
        PresentOutcome::ForcedStale
    );
}

/// **W4-2 年龄陈旧**：只用同一被控端 `capture_ts_us` 时钟比较；缺少时间戳不参与判定；
/// 阈值边界为严格大于 [`STALE_AGE_US`]。
#[test]
fn present_context_age_uses_only_remote_capture_clock() {
    let view = |latest_capture_ts_us| PendingView {
        backlogged: false,
        patch_pending: false,
        latest_capture_ts_us,
    };
    assert!(!PresentContext::for_frame(false, 1_000_000, view(1_000_000 + STALE_AGE_US)).stale);
    assert!(PresentContext::for_frame(false, 1_000_000, view(1_000_000 + STALE_AGE_US + 1)).stale);
    // 时间戳缺失（0）不参与年龄判定。
    assert!(!PresentContext::for_frame(false, 0, view(1_000_000)).stale);
    assert!(!PresentContext::for_frame(false, 1_000_000, view(0)).stale);
    // 最新时间戳不晚于本帧（乱序/时钟重置）不算陈旧。
    assert!(!PresentContext::for_frame(false, 2_000_000, view(1_000_000)).stale);
}

/// **W4-3 不误触发**：正常 60 fps 解码（10–14 ms/帧）即使时间戳缺失走兜底帧间隔也绝不
/// 触发重建。
#[test]
fn slow_decode_watch_ignores_normal_60fps_decode() {
    let mut watch = SlowDecodeWatch::default();
    watch.on_new_decoder();
    let mut ts = 1_000_000_u64;
    // 关键帧即使偏慢也不算（并且不消耗预热）。
    assert!(!watch.observe(18_000, ts, true, 0));
    for index in 0..64_u64 {
        ts += 16_667;
        let dec_us = 10_000 + (index % 5) * 1_000; // 10–14 ms/帧
        assert!(
            !watch.observe(dec_us, ts, false, 1_000 + index * 16_667),
            "正常 60 fps 解码（10–14 ms/帧）不得触发慢解码重建（第 {index} 帧）"
        );
    }
    // 帧间隔缺失（capture_ts_us == 0）按 30 fps 兜底（阈值 66.7 ms），同样不触发。
    let mut watch = SlowDecodeWatch::default();
    watch.on_new_decoder();
    for index in 0..32_u64 {
        assert!(!watch.observe(14_000, 0, index == 0, 1_000 + index * 33_333));
    }
}

/// **W4-3 触发与限频**：连续 6 帧慢（> 2×帧间隔）才触发；关键帧与预热帧不计；单帧
/// >500 ms 立即触发；触发后 10 s 冷却内不重复触发，冷却到期仍慢才再触发。
#[test]
fn slow_decode_watch_triggers_on_streak_spike_and_is_rate_limited() {
    let mut watch = SlowDecodeWatch::default();
    watch.on_new_decoder();
    let mut ts = 0_u64;
    // 关键帧不计数（即使单帧 800 ms）。
    assert!(!watch.observe(800_000, 0, true, 0));
    // 预热 2 帧（慢也不计）。
    for _ in 0..2 {
        ts += 16_667;
        assert!(!watch.observe(50_000, ts, false, 100_000));
    }
    // 连续 5 帧慢不触发，第 6 帧触发。
    for index in 0..5_u64 {
        ts += 16_667;
        assert!(
            !watch.observe(50_000, ts, false, 100_000 + index),
            "连续慢解码未达阈值不应触发"
        );
    }
    ts += 16_667;
    assert!(watch.observe(50_000, ts, false, 100_000));
    // 触发后预热 2 帧不算；冷却期内即便再连续 6 帧慢也不重复触发。
    for _ in 0..2 {
        ts += 16_667;
        assert!(!watch.observe(50_000, ts, false, 200_000));
    }
    for index in 0..6_u64 {
        ts += 16_667;
        assert!(
            !watch.observe(50_000, ts, false, 200_000 + index),
            "冷却期内不得重复触发重建"
        );
    }
    // 冷却到期（≥10 s）且仍然连续慢 → 再触发一次。
    ts += 16_667;
    assert!(watch.observe(50_000, ts, false, 100_000 + SLOW_DECODE_REBUILD_COOLDOWN_US));

    // 单帧 >500 ms 立即触发；恰好 500 ms 只算一帧慢（不触发）。
    let mut watch = SlowDecodeWatch::default();
    watch.on_new_decoder();
    let mut ts = 0_u64;
    for _ in 0..SLOW_DECODE_WARMUP_FRAMES {
        ts += 16_667;
        assert!(!watch.observe(10_000, ts, false, 1_000));
    }
    ts += 16_667;
    assert!(
        !watch.observe(SLOW_DECODE_SPIKE_US, ts, false, 1_000),
        "恰好 500 ms 不算 spike（阈值是严格大于）"
    );
    ts += 16_667;
    assert!(
        watch.observe(SLOW_DECODE_SPIKE_US + 1, ts, false, 1_000),
        "单帧 >500 ms 应立即触发重建"
    );
}

/// **W4-2 集成（积压）**：一次性入队 20 帧（1 张 IDR + 19 张 P）后关闭队列。解码任务
/// 必须**逐帧解完**（参考链不断），呈现侧跳过陈旧帧但每 ≤4 帧呈现一次；IDR 始终呈现；
/// 队列排空后的最新帧立即呈现。
#[tokio::test]
async fn backlog_decodes_every_frame_but_presents_latest_with_pacing() {
    let sink = Arc::new(SeqSink::default());
    let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
        codec: CodecId::H264,
        created: Arc::clone(&created),
        calls: Arc::clone(&calls),
    });
    let (queue, _notices, shared, cancel, task) = spawn_decode_loop(Arc::clone(&sink), factory);

    queue.push(DecodeJob::SelectCodec(CodecId::H264));
    queue.push(packet(1, true));
    for seq in 2..=20 {
        queue.push(packet(seq, false));
    }
    // 关闭队列：解码任务把已入队的 20 帧全部解完后自行退出（确定性等待，不用轮询）。
    queue.close();
    tokio::time::timeout(WAIT, task)
        .await
        .expect("解码任务应排空并退出")
        .expect("解码任务不应 panic");

    // 参考链完整：每一帧都真的解码了（1 次 configure + 20 次 decode）。
    let calls = calls
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(calls.first(), Some(&DecoderCall::Configure(2, 2)));
    assert_eq!(
        calls
            .iter()
            .filter(|call| matches!(call, DecoderCall::Decode))
            .count(),
        20,
        "积压帧必须逐帧解码以维持参考链（不能跳过解码）"
    );
    assert_eq!(created.load(Ordering::SeqCst), 1, "不应重建解码器");
    assert!(
        sink.stale().is_empty(),
        "普通 CPU 帧被跳过时不应调用 on_frame_stale"
    );

    let presented = sink.presented();
    assert_eq!(
        presented,
        vec![1, 5, 9, 13, 17, 19, 20],
        "IDR 始终呈现；积压中每 4 帧强制呈现一次；队列排空后的最新帧立即呈现"
    );
    for pair in presented.windows(2) {
        assert!(
            pair[1] - pair[0] <= u64::from(STALE_PRESENT_EVERY),
            "任意两次呈现的间隔不得超过 {STALE_PRESENT_EVERY} 帧：{pair:?}"
        );
    }
    assert_eq!(
        shared.decoded_frames.load(Ordering::Relaxed),
        7,
        "decoded_frames 只统计真正呈现的帧"
    );
    assert_eq!(shared.stale_skipped.load(Ordering::Relaxed), 13);
    assert_eq!(shared.stale_presented.load(Ordering::Relaxed), 5);
    cancel.cancel();
}

/// **W4-2 集成（积压中的 IDR）**：积压队列中间的 keyframe（seq 10）必须始终呈现，
/// 不被陈旧节流跳过。
#[tokio::test]
async fn backlogged_keyframe_is_always_presented() {
    let sink = Arc::new(SeqSink::default());
    let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
        codec: CodecId::H264,
        created: Arc::clone(&created),
        calls: Arc::clone(&calls),
    });
    let (queue, _notices, _shared, cancel, task) = spawn_decode_loop(Arc::clone(&sink), factory);

    queue.push(DecodeJob::SelectCodec(CodecId::H264));
    queue.push(packet(1, true));
    for seq in 2..=20 {
        queue.push(packet(seq, seq == 10));
    }
    queue.close();
    tokio::time::timeout(WAIT, task)
        .await
        .expect("解码任务应排空并退出")
        .expect("解码任务不应 panic");

    assert_eq!(
        calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|call| matches!(call, DecoderCall::Decode))
            .count(),
        20,
        "中间 IDR 不改变「每帧都解码」"
    );
    let presented = sink.presented();
    assert!(
        presented.contains(&10),
        "积压中的 IDR 必须始终呈现：{presented:?}"
    );
    assert_eq!(presented, vec![1, 5, 9, 10, 14, 18, 19, 20]);
    cancel.cancel();
}

/// **W4-2 集成（补丁）**：补丁永不被呈现节流跳过；紧邻补丁之前的基底整帧（P6）即使在
/// 积压中也必须呈现，且补丁严格排在它的基底帧之后。
#[tokio::test]
async fn backlogged_patches_are_never_skipped_and_their_base_frame_is_presented() {
    let sink = Arc::new(PatchSeqSink::default());
    let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
        codec: CodecId::H264,
        created: Arc::clone(&created),
        calls: Arc::clone(&calls),
    });
    let (queue, _notices, _shared, cancel, task) = spawn_decode_loop(Arc::clone(&sink), factory);

    queue.push(DecodeJob::SelectCodec(CodecId::H264));
    queue.push(packet(1, true));
    for seq in 2..=6 {
        queue.push(packet(seq, false));
    }
    queue.push(patch_batch());
    queue.push(packet(7, false));
    queue.push(packet(8, false));
    queue.close();
    tokio::time::timeout(WAIT, task)
        .await
        .expect("解码任务应排空并退出")
        .expect("解码任务不应 panic");

    let events = sink
        .events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, PatchSeqEvent::Patch))
            .count(),
        1,
        "积压中补丁也必须全部 on_patch（不得被呈现节流跳过）：{events:?}"
    );
    let patch_index = events
        .iter()
        .position(|event| matches!(event, PatchSeqEvent::Patch))
        .expect("补丁应送达 sink");
    assert!(patch_index >= 1, "补丁前必须有它的基底整帧：{events:?}");
    assert_eq!(
        events.get(patch_index - 1),
        Some(&PatchSeqEvent::Frame(6)),
        "补丁的基底整帧（紧邻其前的 P6）必须呈现，且补丁严格排在其后：{events:?}"
    );
    cancel.cancel();
}

/// **W4-2 无积压回归**：逐帧到达（解码完成时队列为空）时每帧立即呈现，不触发任何节流。
#[tokio::test]
async fn steady_state_presents_every_frame_without_throttling() {
    let sink = Arc::new(SeqSink::default());
    let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let factory: Arc<dyn VideoDecoderFactory> = Arc::new(RecordingDecoderFactory {
        codec: CodecId::H264,
        created: Arc::clone(&created),
        calls: Arc::clone(&calls),
    });
    let (queue, _notices, shared, cancel, task) = spawn_decode_loop(Arc::clone(&sink), factory);

    queue.push(DecodeJob::SelectCodec(CodecId::H264));
    for seq in 1..=6_u64 {
        queue.push(packet_at(seq, seq == 1, 1_000_000 + (seq - 1) * 16_667));
        // 逐帧等待上一帧呈现后再投下一帧：解码完成时队列为空（正常 60 fps 稳态）。
        let expected = usize::try_from(seq).unwrap();
        let ok = tokio::time::timeout(WAIT, async {
            loop {
                if sink.presented().len() >= expected {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("解码任务应及时出帧");
        assert!(ok);
    }
    assert_eq!(sink.presented(), vec![1, 2, 3, 4, 5, 6]);
    assert_eq!(shared.stale_skipped.load(Ordering::Relaxed), 0);
    assert_eq!(shared.stale_presented.load(Ordering::Relaxed), 0);
    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, task).await;
}

/// **W4-3 集成**：连续慢解码（30 ms/帧、帧间隔 5 ms）在关键帧 + 预热后第 6 帧触发：
/// 丢弃旧实例、经既有通知通道报告断链（→ 主循环 KeyframeGate 请求 IDR），下一张关键帧
/// 到达才重建新实例。
#[tokio::test]
async fn slow_decode_streak_rebuilds_decoder_and_requests_keyframe() {
    let sink = Arc::new(SeqSink::default());
    let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let decode_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let factory: Arc<dyn VideoDecoderFactory> = Arc::new(TimedDecoderFactory {
        // 30 ms > max(2 × 5 ms, 20 ms) = 20 ms：每帧都算慢。9 帧 ≈ 300 ms。
        sleep: Duration::from_millis(30),
        created: Arc::clone(&created),
        dropped: Arc::clone(&dropped),
        decode_calls: Arc::clone(&decode_calls),
    });
    let (queue, mut notices, _shared, cancel, task) = spawn_decode_loop(Arc::clone(&sink), factory);

    queue.push(DecodeJob::SelectCodec(CodecId::H264));
    for seq in 1..=9_u64 {
        queue.push(packet_at(seq, seq == 1, 1_000_000 + (seq - 1) * 5_000));
    }

    // 第 9 帧（关键帧 + 2 帧预热 + 6 帧连续慢）触发：旧实例被丢弃。
    let dropped_ok = tokio::time::timeout(WAIT, async {
        loop {
            if dropped.load(Ordering::SeqCst) >= 1 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("慢解码应触发重建");
    assert!(dropped_ok);
    assert_eq!(decode_calls.load(Ordering::SeqCst), 9);

    // 通知里应出现一条 Broken(DecodeError)（此前的 Satisfied 跳过）。
    let mut broken = None;
    let deadline = tokio::time::Instant::now() + WAIT;
    while broken.is_none() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, notices.recv()).await {
            Ok(Some(DecodeNotice::Broken { display, reason })) => {
                broken = Some((display, reason));
            }
            Ok(Some(DecodeNotice::Satisfied)) => {}
            _ => break,
        }
    }
    assert_eq!(broken, Some((0, KeyframeReason::DecodeError)));
    assert_eq!(
        created.load(Ordering::SeqCst),
        1,
        "触发时只丢弃旧实例，等关键帧到达才重建"
    );

    // 新关键帧到达才重建解码器（created → 2）。
    queue.push(packet_at(10, true, 1_000_000 + 9 * 5_000));
    let rebuilt = tokio::time::timeout(WAIT, async {
        loop {
            if created.load(Ordering::SeqCst) >= 2 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("新关键帧应重建解码器");
    assert!(rebuilt);
    assert!(!task.is_finished(), "解码任务应继续运行");
    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, task).await;
}

/// **W4-3 集成（不误触发）**：正常 60 fps 解码（12 ms/帧、16.667 ms 帧间隔）即使连续
/// 处理一批帧也绝不触发重建、不报告断链。
#[tokio::test]
async fn normal_60fps_decode_does_not_trigger_slow_rebuild() {
    let sink = Arc::new(SeqSink::default());
    let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let decode_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let factory: Arc<dyn VideoDecoderFactory> = Arc::new(TimedDecoderFactory {
        sleep: Duration::from_millis(12),
        created: Arc::clone(&created),
        dropped: Arc::clone(&dropped),
        decode_calls: Arc::clone(&decode_calls),
    });
    let (queue, mut notices, _shared, cancel, task) = spawn_decode_loop(Arc::clone(&sink), factory);

    queue.push(DecodeJob::SelectCodec(CodecId::H264));
    for seq in 1..=11_u64 {
        queue.push(packet_at(seq, seq == 1, 1_000_000 + (seq - 1) * 16_667));
    }
    queue.close();
    tokio::time::timeout(WAIT, task)
        .await
        .expect("解码任务应排空并退出")
        .expect("解码任务不应 panic");

    assert_eq!(
        created.load(Ordering::SeqCst),
        1,
        "正常 60 fps 解码不得触发重建"
    );
    assert_eq!(
        decode_calls.load(Ordering::SeqCst),
        11,
        "全部帧都应正常解码"
    );
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        1,
        "只有任务退出时丢弃一次实例"
    );
    while let Ok(notice) = notices.try_recv() {
        assert!(
            !matches!(notice, DecodeNotice::Broken { .. }),
            "正常解码不得报告断链：{notice:?}"
        );
    }
    cancel.cancel();
}

/// **按参考链截断**：只保留最新关键帧及其之后的条目（`SelectCodec` 永远保留）。
///
/// H.264/VP9 的参考链是线性的：`P5` 依赖 `P4` 依赖 `P3`……单独丢一帧会让排在它后面的
/// 帧全部解出花屏。唯一安全的切点因此是关键帧。
#[test]
fn flush_keep_truncates_to_the_newest_keyframe() {
    use JobKind::{Codec, Frame, Keyframe, Patch};
    // 没有关键帧：一个都不留（整条链作废）。
    assert_eq!(flush_keep(&[Frame, Frame, Frame, Frame]), [false; 4]);
    // 关键帧在中间：丢掉它之前那段（它们排在关键帧之前，本来就会被跳过）。
    assert_eq!(
        flush_keep(&[Frame, Frame, Keyframe, Frame]),
        [false, false, true, true]
    );
    // 关键帧在队首：全都保留（参考链完好）。
    assert_eq!(
        flush_keep(&[Keyframe, Frame, Patch, Frame]),
        [true, true, true, true]
    );
    // 有多张关键帧：以**最新**那张为切点。
    assert_eq!(
        flush_keep(&[Keyframe, Frame, Keyframe, Frame]),
        [false, false, true, true]
    );
    // 控制项在任何位置都不丢。
    assert_eq!(
        flush_keep(&[Codec, Frame, Frame, Frame]),
        [true, false, false, false]
    );
    assert_eq!(flush_keep(&[]), Vec::<bool>::new());
}

/// `[P×N] + P` → **整队清空且本包不入队**（它引用的链全被丢了，留下只会花屏）。
#[test]
fn queue_flush_discards_everything_when_no_keyframe_is_queued() {
    assert_eq!(DECODE_QUEUE, 40, "40 帧 @60fps 约 660 ms 传输突发吸收容量");
    let depth = u64::try_from(DECODE_QUEUE).unwrap();
    let queue = DecodeQueue::new();
    for seq in 1..=depth {
        assert!(matches!(
            queue.push(packet(seq, false)),
            PushOutcome::Queued
        ));
    }
    match queue.push(packet(depth + 1, false)) {
        PushOutcome::Flushed(report) => {
            assert_eq!(
                report,
                FlushReport {
                    dropped_frames: DECODE_QUEUE,
                    dropped_patches: 0,
                    admitted: false,
                    anchored: false,
                },
                "没有关键帧基准时必须整队作废，且本包也一起丢"
            );
        }
        other => panic!("满队列应走截断路径，实得 {other:?}"),
    }
    assert_eq!(queue.backlog(), 0, "队列必须清空");
}

/// `[P,P,IDR,P…] + P` → 保留 `[IDR…]` 并收下本包（关键帧之后参考链完好，不花屏、不请 IDR）。
#[test]
fn queue_flush_keeps_frames_after_the_newest_keyframe() {
    let depth = u64::try_from(DECODE_QUEUE).unwrap();
    let queue = DecodeQueue::new();
    // 队列：P1, P2, IDR3, P4…P_N（满）。
    for seq in 1..=depth {
        queue.push(packet(seq, seq == 3));
    }
    match queue.push(packet(depth + 1, false)) {
        PushOutcome::Flushed(report) => {
            assert_eq!(
                report,
                FlushReport {
                    dropped_frames: 2,
                    dropped_patches: 0,
                    admitted: true,
                    anchored: true,
                }
            );
        }
        other => panic!("满队列应走截断路径，实得 {other:?}"),
    }
    let seqs = queue.lock().iter().map(DecodeJob::seq).collect::<Vec<_>>();
    let expected: Vec<Option<u64>> = (3..=depth + 1).map(Some).collect();
    assert_eq!(seqs, expected, "保留 IDR3 起的链 + 本包");
}

/// `[P×N] + IDR` → 只留 IDR（它就是新基准，旧链整体作废）。
#[test]
fn queue_flush_on_keyframe_keeps_only_the_keyframe() {
    let depth = u64::try_from(DECODE_QUEUE).unwrap();
    let queue = DecodeQueue::new();
    for seq in 1..=depth {
        queue.push(packet(seq, false));
    }
    match queue.push(packet(depth + 1, true)) {
        PushOutcome::Flushed(report) => {
            assert_eq!(
                report,
                FlushReport {
                    dropped_frames: DECODE_QUEUE,
                    dropped_patches: 0,
                    admitted: true,
                    anchored: true,
                }
            );
        }
        other => panic!("满队列 + 关键帧应走截断路径，实得 {other:?}"),
    }
    let seqs = queue.lock().iter().map(DecodeJob::seq).collect::<Vec<_>>();
    assert_eq!(
        seqs,
        vec![Some(depth + 1)],
        "关键帧永远进得去，且旧链整体作废"
    );
}

/// 控制项**永不丢弃**：满队列里 `SelectCodec` 必须活过截断。
#[test]
fn queue_flush_never_drops_control_items() {
    let queue = DecodeQueue::new();
    queue.push(DecodeJob::SelectCodec(CodecId::H264));
    for seq in 1..=u64::try_from(DECODE_QUEUE - 1).unwrap() {
        queue.push(packet(seq, false));
    }
    // 没有关键帧 → 载荷清空、控制项保留、本包被拒。
    assert!(matches!(
        queue.push(packet(u64::try_from(DECODE_QUEUE).unwrap() + 1, false)),
        PushOutcome::Flushed(FlushReport {
            admitted: false,
            anchored: false,
            ..
        })
    ));
    assert_eq!(queue.backlog(), 1, "只剩 SelectCodec");
    assert!(matches!(
        queue.lock().front().map(DecodeJob::kind),
        Some(JobKind::Codec)
    ));
}

/// 满队列 + 补丁 → **拒绝本批**（补丁是增量的，丢一批会在合成帧上永久缺块，
/// 只能换一整帧重建）。
#[test]
fn queue_rejects_patches_when_full() {
    let queue = DecodeQueue::new();
    for seq in 1..=u64::try_from(DECODE_QUEUE).unwrap() {
        queue.push(packet(seq, false));
    }
    assert!(matches!(queue.push(patch_batch()), PushOutcome::Dropped));
    assert_eq!(queue.backlog(), u32::try_from(DECODE_QUEUE).unwrap());
}

/// 空闲间隔：未解码过给 0（哨兵）、正常取整到毫秒、时钟倒退饱和为 0。
#[test]
fn idle_ms_handles_sentinel_truncates_and_saturates() {
    // 本会话还没解码过：不能用「进程启动至今」当空闲。
    assert_eq!(idle_ms(10_000_000, 0), 0);
    // 正常：上一帧解码完成于 600 ms 前。
    assert_eq!(idle_ms(10_000_000, 9_400_000), 600);
    // 亚毫秒截断，与日志里其余毫秒读数一致。
    assert_eq!(idle_ms(10_000_000, 9_999_500), 0);
    // 时间倒退（理论上不该发生）：饱和为 0，不出现天文数字。
    assert_eq!(idle_ms(1_000, 2_000), 0);
}

/// **闸门的清除点是「IDR 入队」，不是「IDR 解出」**（本次修复的核心不变量）。
///
/// 旧实现要等 IDR 解码成功才放行 P 帧，而真机上 IDR 解码本身可能 445 ms（DXVA 回读
/// 停顿）：这段时间里到达的 P 帧全被丢 → 每张都造成序号断层 → 再请一张 IDR →
/// 一次事件换回 3 张 IDR、63 帧连续 `reason=awaiting`。
///
/// 破坏它会怎样：把 `on_keyframe_enqueued` 挪回「解码成功之后」，本用例立刻失败。
#[test]
fn chain_gate_opens_when_the_keyframe_is_enqueued_not_decoded() {
    let mut gate = ChainGate::default();
    // 正常：全放行。
    assert!(!gate.should_drop(false));
    assert!(!gate.should_drop(true));
    assert!(!gate.is_broken());
    // 丢了一帧：P 帧被闸门挡下，关键帧仍放行（否则永远恢复不了）。
    gate.on_drop();
    assert!(gate.should_drop(false), "断链后 P 帧必须丢");
    assert!(!gate.should_drop(true), "关键帧永远放行");
    assert!(gate.is_broken(), "is_broken 必须如实反映闸门状态");
    // **IDR 入队**：紧跟着的 P 帧必须放行（它们排在 IDR 后面，可以正常解码）。
    gate.on_keyframe_enqueued();
    assert!(!gate.is_broken());
    assert!(
        !gate.should_drop(false),
        "IDR 一入队，后续 P 帧就必须放行——不能等它解码成功"
    );
}

/// 关键帧请求闸门：首个事件立刻发；窗口内的事件只去重不发；窗口过后按 tick 重试；
/// IDR 解出后清空（下一次断链立刻重发）。
#[test]
fn keyframe_gate_sends_now_dedupes_then_retries_until_satisfied() {
    let t0 = Instant::now();
    let mut gate = KeyframeGate::default();
    assert!(!gate.is_waiting());
    assert_eq!(gate.on_tick(t0), None, "没在等就不该有请求");

    // 首个断链事件立刻发一次。
    assert_eq!(
        gate.on_break(0, KeyframeReason::SeqGap, t0),
        Some((0, KeyframeReason::SeqGap))
    );
    assert!(gate.is_waiting());

    // 窗口内的事件只更新目标（按显示器/原因去重），不发第二次。
    let half = t0 + KEYFRAME_REQUEST_INTERVAL / 2;
    assert_eq!(gate.on_break(1, KeyframeReason::QueueOverflow, half), None);
    assert_eq!(gate.on_tick(half), None, "重试必须等满一个窗口");

    // 窗口边界：重试沿用**最新**的目标（去重后的那一条）。
    let due = t0 + KEYFRAME_REQUEST_INTERVAL;
    assert_eq!(
        gate.on_tick(due),
        Some((1, KeyframeReason::QueueOverflow)),
        "只要还在等，就一定有请求在路上"
    );
    // 重试也受同一窗口约束。
    assert_eq!(gate.on_tick(due), None);

    // IDR 解出且参考链已恢复：清空；下一次断链立刻重发（不残留节流状态）。
    gate.satisfied(false);
    assert!(!gate.is_waiting());
    assert_eq!(gate.on_tick(due), None);
    assert_eq!(
        gate.on_break(0, KeyframeReason::DecodeError, due),
        Some((0, KeyframeReason::DecodeError))
    );
}

/// **`Satisfied` 只结束等待的前提是参考链确实恢复。**
///
/// 旧实现无条件清 `waiting`：队列截断（`chain.on_drop()`）之后，闸门关闭之前就已取出的
/// 那张旧 IDR 一旦解码成功，就会把 `waiting` 清掉，而 `ChainGate` 仍关着 ——
/// `keyframe_tick` 的 `if is_waiting()` 守卫随之停止轮询，P 帧被无限丢弃直到 10 s
/// 周期 IDR。本机压测复现过 6–11 s 零帧（`reason=awaiting` 连丢、`max gap` 10997 ms）。
#[test]
fn satisfied_does_not_clear_waiting_while_chain_broken() {
    let t0 = Instant::now();
    let mut gate = KeyframeGate::default();
    assert!(gate
        .on_break(0, KeyframeReason::QueueOverflow, t0)
        .is_some());
    // 闸门关着时解出的那张 IDR：不是恢复信号。
    gate.satisfied(true);
    assert!(gate.is_waiting(), "链还断着就必须继续等");
    assert!(
        gate.on_tick(t0 + KEYFRAME_REQUEST_INTERVAL).is_some(),
        "必须继续重试——否则只剩 10 s 周期 IDR 兜底"
    );
    // 链真正恢复（新 IDR 已入队 → 随后解码成功）才结束本次等待。
    gate.satisfied(false);
    assert!(!gate.is_waiting(), "链恢复后等待才结束");
    assert_eq!(gate.on_tick(t0 + KEYFRAME_REQUEST_INTERVAL * 4), None);
}

/// **重试间隔指数退避**：400 → 800 → 1600 → 2400（封顶），首个断链事件不翻倍。
///
/// 实际发送时刻（相对 t0）：0、+400、+1200、+2800、+5200 ms。固定 400 ms 时 10 s 的
/// 等待会发 ~25 次、换回多张 IDR；退避后同样的等待只发 4–5 次（见
/// [`KEYFRAME_REQUEST_MAX_INTERVAL`] 的文档）。
#[test]
fn keyframe_retries_back_off_exponentially() {
    let base = KEYFRAME_REQUEST_INTERVAL;
    let t0 = Instant::now();
    let mut gate = KeyframeGate::default();
    let at = |millis: u64| t0 + Duration::from_millis(millis);

    assert!(gate
        .on_break(0, KeyframeReason::QueueOverflow, t0)
        .is_some());
    assert_eq!(gate.interval, base, "首发的间隔仍是基础值");
    // +400：第一次重试（之后间隔 800）。
    assert!(gate.on_tick(at(400)).is_some(), "+400 应重试");
    assert_eq!(gate.interval, base * 2);
    // +800：距上次仅 400 ms，未到 800。
    assert_eq!(gate.on_tick(at(800)), None, "+800 不应发（下次 +1200）");
    // +1200：距上次 800 → 发；间隔 1600。
    assert!(gate.on_tick(at(1200)).is_some(), "+1200 应重试");
    assert_eq!(gate.interval, base * 4);
    // +1600：距上次 400，未到 1600。
    assert_eq!(gate.on_tick(at(1600)), None, "+1600 不应发（下次 +2800）");
    // +2800：距上次 1600 → 发；间隔封顶 2400。
    assert!(gate.on_tick(at(2800)).is_some(), "+2800 应重试");
    assert_eq!(gate.interval, KEYFRAME_REQUEST_MAX_INTERVAL, "间隔封顶");
    // +3600：距上次 800，未到 2400。
    assert_eq!(gate.on_tick(at(3600)), None);
    // +5200：距上次 2400 → 再发，间隔保持封顶值。
    assert!(gate.on_tick(at(5200)).is_some());
    assert_eq!(gate.interval, KEYFRAME_REQUEST_MAX_INTERVAL);
}

/// 等待期间的重复 `on_break` **不得**重置退避（事件簇会连续报告断链，重置会让退避失效）；
/// 只有参考链恢复后的下一次断链才回到基础间隔。
#[test]
fn new_break_resets_backoff_only_when_not_waiting() {
    let base = KEYFRAME_REQUEST_INTERVAL;
    let t0 = Instant::now();
    let mut gate = KeyframeGate::default();
    assert!(gate.on_break(0, KeyframeReason::SeqGap, t0).is_some());
    assert!(gate.on_tick(t0 + base).is_some(), "第一次重试");
    assert_eq!(gate.interval, base * 2);
    // 仍在等待：重复断链事件不重置退避。
    assert_eq!(
        gate.on_break(0, KeyframeReason::QueueOverflow, t0 + base + base / 2),
        None
    );
    assert_eq!(gate.interval, base * 2, "等待中的 on_break 不得重置退避");
    // 参考链恢复：间隔回到基础值，下一次断链立刻发。
    gate.satisfied(false);
    assert_eq!(gate.interval, base);
    let later = t0 + Duration::from_secs(10);
    assert!(gate.on_break(0, KeyframeReason::SeqGap, later).is_some());
    assert_eq!(gate.interval, base);
}

/// 序号语义：**关键帧永远不算断层**（它本身就是新参考链的起点）。
///
/// 旧实现不区分，于是每次丢包之后到达的 IDR 都被判成断层 → 销毁解码器 + 再请求一张
/// IDR；这是「一次事件换回 3 张 IDR」的另一半来源。
#[test]
fn seq_gap_ignores_keyframes_and_first_packet() {
    // 首个包（没有期望值）不算断层。
    assert!(!seq_is_gap(None, 7, false));
    // 连续的两个 P 帧：没有断层。
    assert!(!seq_is_gap(Some(3), 3, false));
    // 跳号：真断层。
    assert!(seq_is_gap(Some(3), 5, false));
    // 跳号但来的是关键帧：正常（主循环丢过一批 P 帧之后 IDR 必然跳号）。
    assert!(!seq_is_gap(Some(3), 5, true));
}

/// **解码器不因丢包而重建**：丢了几帧之后来一张 IDR，解码器实例应原样继续用。
///
/// 破坏它会怎样：每次丢帧都销毁解码器 + 重新 `configure`，恢复更慢，且真机上每条重建
/// 路径都伴随一次多余的 IDR 请求。
#[tokio::test]
async fn keyframe_after_intentional_drops_resumes_without_rebuilding_decoder() {
    let mut harness = DecodeHarness::spawn();
    harness.prime(8, 8).await;
    assert_eq!(harness.created.load(Ordering::SeqCst), 1);

    // 主循环有意丢掉了 seq 2..=5（那些包根本不会到这里），然后补一张 IDR seq=6。
    harness.queue.push(packet(6, true));
    tokio::time::timeout(WAIT, async {
        loop {
            if harness.sink.frames() >= 2 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("IDR 应正常解出");

    assert_eq!(
        harness.created.load(Ordering::SeqCst),
        1,
        "参考链断掉不该重建解码器：喂一张 IDR 就够"
    );
    assert_no_break(&mut harness.notices);
}

/// 首次可用时自动请求一次；**静音后绝不因为对端回报 `enabled:false` 又自动打开**。
///
/// 真机回归：`audio_requested` 同时兼任「用户意图」与「已请求过」，静音把它置 false，
/// 被控端停采后回报 `enabled:false` 立刻命中自动请求条件，静音在一个来回后自行撤销，
/// 工具条图标闪一下就回到扬声器。
#[test]
fn audio_auto_request_is_one_shot_and_never_undoes_mute() {
    let full = RemoteMode::Control;

    // 会话开始（偏好开）：可用但还没发流 → 自动请求。
    assert!(should_auto_request_audio(true, false, true, false, full));
    // 已经请求过（无论结果如何）→ 不再重发。静音后 desired=false 且 sent=true。
    assert!(!should_auto_request_audio(true, false, true, true, full));
    // 用户点了静音 → 意图为 false，绝不能自动开回来。
    assert!(!should_auto_request_audio(true, false, false, true, full));
    assert!(!should_auto_request_audio(true, false, false, false, full));
    // 已经在转发 → 不需要请求。
    assert!(!should_auto_request_audio(true, true, true, false, full));
    // 对端不可用 → 不请求（置灰按钮不会发命令）。
    assert!(!should_auto_request_audio(false, false, true, false, full));
    // 仅文件传输不采集声音。
    assert!(!should_auto_request_audio(
        true,
        false,
        true,
        false,
        RemoteMode::FileTransfer
    ));
}

// ── 画面冻结分级自愈（方案 W7-2）──────────────────────────────────

/// 分级自愈（纯状态机）：3 s 第 1 级请求 → 6 s 第 2 级重置 → 9 s 再请求 → 10 s 第 3 级收尾；
/// 恢复供帧后计数与级别清零，下一次无帧从第 1 级重新起算（不会误升级）。
#[test]
fn freeze_watchdog_escalates_three_levels_within_ten_seconds() {
    let t0 = Instant::now();
    let at = |millis: u64| t0 + Duration::from_millis(millis);
    let frame_at = t0;
    let mut watchdog = FreezeWatchdog::default();
    assert_eq!(watchdog.level(), 0);

    // 正常收帧：无帧未满 3 s，看门狗不触发。
    assert_eq!(watchdog.action(at(2_000), frame_at), FreezeAction::None);

    // 第 1 级：无帧满 3 s → 请求关键帧；此后同一 3 s 窗口内限频。
    assert_eq!(
        watchdog.action(at(3_000), frame_at),
        FreezeAction::RequestKeyframe
    );
    assert_eq!(watchdog.on_request(at(3_000)), 1);
    assert_eq!(watchdog.level(), 1);
    assert_eq!(watchdog.action(at(4_000), frame_at), FreezeAction::None);
    assert_eq!(watchdog.action(at(5_999), frame_at), FreezeAction::None);

    // 第 2 级：上一次请求整窗口没换回任何帧（6 s）→ 重置解码链路；同一轮只重置一次。
    assert_eq!(
        watchdog.action(at(6_000), frame_at),
        FreezeAction::ResetDecode
    );
    assert_eq!(watchdog.on_decode_reset(at(6_000)), 2);
    assert_eq!(watchdog.level(), 2);
    assert_eq!(watchdog.action(at(7_000), frame_at), FreezeAction::None);
    assert_eq!(watchdog.action(at(8_999), frame_at), FreezeAction::None);

    // 第 2 级之后仍无帧：按窗口继续请求关键帧（不再重复重置）。
    assert_eq!(
        watchdog.action(at(9_000), frame_at),
        FreezeAction::RequestKeyframe
    );
    assert_eq!(watchdog.on_request(at(9_000)), 3);

    // 第 3 级：总无帧满 10 s → 结束会话（即便这一拍本来不欠新请求）。
    assert_eq!(
        watchdog.action(at(10_000), frame_at),
        FreezeAction::EndSession
    );
    assert_eq!(
        watchdog.action(at(11_500), frame_at),
        FreezeAction::EndSession
    );

    // 恢复供帧：计数与级别清零，下一次无帧从 3 s 的第 1 级重新起算。
    watchdog.on_frame();
    assert_eq!(watchdog.level(), 0);
    assert_eq!(watchdog.stall_requests, 0);
    let resumed = at(20_000);
    assert_eq!(watchdog.action(at(21_000), resumed), FreezeAction::None);
    assert_eq!(
        watchdog.action(at(23_000), resumed),
        FreezeAction::RequestKeyframe
    );
    assert_eq!(watchdog.on_request(at(23_000)), 1);
}

/// 第 2 级重置前必须丢弃积压：清掉旧 P 帧/补丁，但控制项（`SelectCodec` / `Reset`）保留。
#[test]
fn clear_pending_drops_backlog_but_keeps_control_items() {
    let queue = DecodeQueue::new();
    queue.push(DecodeJob::SelectCodec(CodecId::H264));
    queue.push(DecodeJob::Reset);
    for seq in 1..=5 {
        queue.push(packet(seq, false));
    }
    queue.push(patch_batch());
    assert_eq!(queue.clear_pending(), 6, "5 帧 + 1 批补丁都应被丢弃");
    assert_eq!(queue.backlog(), 2, "只留控制项");
    let kinds: Vec<JobKind> = queue.lock().iter().map(DecodeJob::kind).collect();
    assert_eq!(kinds, vec![JobKind::Codec, JobKind::Codec]);
}

/// 记录创建数与丢弃数的假解码器工厂（第 2 级自愈用例：验证 Reset 真的丢弃/重建实例）。
#[derive(Debug)]
struct DropCountingDecoderFactory {
    created: Arc<std::sync::atomic::AtomicUsize>,
    dropped: Arc<std::sync::atomic::AtomicUsize>,
}

impl VideoDecoderFactory for DropCountingDecoderFactory {
    fn codec(&self) -> CodecId {
        CodecId::H264
    }

    fn create(&self) -> RemoteResult<Box<dyn VideoDecoderApi>> {
        self.created.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(DropCountingDecoder {
            dropped: Arc::clone(&self.dropped),
        }))
    }
}

/// 丢弃时递增计数、固定解出一帧 2×2 的假解码器。
struct DropCountingDecoder {
    dropped: Arc<std::sync::atomic::AtomicUsize>,
}

impl Drop for DropCountingDecoder {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

impl VideoDecoderApi for DropCountingDecoder {
    fn decode(&mut self, _data: &[u8]) -> RemoteResult<Option<crate::video::DecodedVideoFrame>> {
        Ok(Some(crate::video::DecodedVideoFrame {
            width: 2,
            height: 2,
            rgba: vec![0_u8; 2 * 2 * 4],
            nv12: None,
            surface_id: 0,
        }))
    }
}

/// 等假解码器累计解出 `expected` 帧（真时钟短轮询，与既有解码用例同款）。
async fn wait_decoded_frames(sink: &CountingSink, expected: usize) {
    let ok = tokio::time::timeout(WAIT, async {
        for _ in 0..200 {
            if sink.frames.load(Ordering::SeqCst) >= expected {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    })
    .await
    .expect("解码任务应及时出帧");
    assert!(ok, "应累计解出 {expected} 帧");
}

/// 等原子计数达到 `expected`（真时钟短轮询，只用于非暂停时钟的用例）。
async fn wait_for_counter(counter: &std::sync::atomic::AtomicUsize, expected: usize) {
    let ok = tokio::time::timeout(WAIT, async {
        for _ in 0..200 {
            if counter.load(Ordering::SeqCst) >= expected {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    })
    .await
    .expect("计数应在限定时间内达到期望值");
    assert!(ok, "计数应达到 {expected}");
}

/// 第 2 级重置的解码任务侧：`DecodeJob::Reset` 必须丢弃解码器实例并清参考链/序号状态；
/// 之后到达的 P 帧被挡下，下一张关键帧才重建新实例（与解码失败同一条恢复路径）。
#[tokio::test]
async fn reset_job_drops_decoder_and_waits_for_next_keyframe() {
    let queue = Arc::new(DecodeQueue::new());
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<DecodeNotice>();
    let sink = Arc::new(CountingSink::default());
    let cancel = CancellationToken::new();
    let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let factory: Arc<dyn VideoDecoderFactory> = Arc::new(DropCountingDecoderFactory {
        created: Arc::clone(&created),
        dropped: Arc::clone(&dropped),
    });
    let task = tokio::spawn(decode_loop(
        Arc::clone(&queue),
        notice_tx,
        sink.clone(),
        cancel.clone(),
        Arc::new(DecodeShared::new()),
        Some(factory),
        None,
        SessionStatsReporter::noop(),
    ));

    queue.push(DecodeJob::SelectCodec(CodecId::H264));
    queue.push(packet(1, true));
    wait_decoded_frames(&sink, 1).await;
    assert_eq!(created.load(Ordering::SeqCst), 1);
    assert_eq!(dropped.load(Ordering::SeqCst), 0);

    // 第 2 级重置：旧实例被丢弃，解码任务回到「等关键帧」。
    queue.push(DecodeJob::Reset);
    wait_for_counter(&dropped, 1).await;
    assert_eq!(
        created.load(Ordering::SeqCst),
        1,
        "Reset 不应立刻新建解码器"
    );

    // 重置后先到的 P 帧不能解码（没有参考帧），也不重建实例。
    queue.push(packet(2, false));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        sink.frames.load(Ordering::SeqCst),
        1,
        "重置后的 P 帧必须被丢弃"
    );
    assert_eq!(created.load(Ordering::SeqCst), 1);

    // 下一张关键帧：按需重建并配置新实例。
    queue.push(packet(3, true));
    wait_decoded_frames(&sink, 2).await;
    assert_eq!(
        created.load(Ordering::SeqCst),
        2,
        "关键帧到达后才重建解码器"
    );
    assert_eq!(dropped.load(Ordering::SeqCst), 1);

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, task).await;
}

/// 无帧看门狗用例里测试任务投递给被控端替身的命令。
enum WatchdogPeerCmd {
    /// 发一个视频包（H.264、2×2，载荷无所谓——解码器是假的）。
    Packet { seq: u64, keyframe: bool },
}

/// 无帧看门狗用例的被控端替身：持续应答心跳（否则 4 s 的 `LIVENESS_TIMEOUT` 会先结束会话），
/// 把收到的每个 `RequestKeyframe` 的（虚拟）时刻送进 `requests`，并按命令投递视频包。
fn spawn_watchdog_peer(
    mut reader: PeerRead,
    mut writer: PeerWrite,
    mut cmd_rx: mpsc::UnboundedReceiver<WatchdogPeerCmd>,
    requests: mpsc::UnboundedSender<Instant>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut cmd_open = true;
        loop {
            tokio::select! {
                frame = reader.next() => match frame {
                    Some(Ok(frame)) => match frame.message {
                        SessionMessage::Heartbeat { .. } => {
                            let ack = SessionFrame::control(SessionMessage::HeartbeatAck {
                                t2_us: 1,
                                t3_us: 2,
                            });
                            if writer.send(ack).await.is_err() {
                                break;
                            }
                        }
                        SessionMessage::RequestKeyframe { .. }
                            if requests.send(Instant::now()).is_err() =>
                        {
                            break;
                        }
                        _ => {}
                    },
                    _ => break,
                },
                cmd = cmd_rx.recv(), if cmd_open => match cmd {
                    Some(WatchdogPeerCmd::Packet { seq, keyframe }) => {
                        let msg = SessionMessage::VideoPacket {
                            display: 0,
                            seq,
                            codec: CodecId::H264,
                            flags: if keyframe { VIDEO_FLAG_KEYFRAME } else { 0 },
                            width: 2,
                            height: 2,
                            data: vec![1, 2, 3],
                            capture_ts_us: 0,
                        };
                        if writer.send(SessionFrame::screen(msg)).await.is_err() {
                            break;
                        }
                    }
                    None => cmd_open = false,
                },
            }
        }
    })
}

/// 正常收帧期间看门狗完全安静：每秒一帧的持续供帧（间隔 1 s ≪ 3 s）不触发任何关键帧请求。
#[tokio::test(start_paused = true)]
async fn frames_keep_arriving_never_trigger_watchdog() {
    let (a, b) = tokio::io::duplex(64 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let (peer_reader, peer_writer) =
        controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;
    let (peer_cmd_tx, peer_cmd_rx) = mpsc::unbounded_channel();
    let (req_tx, mut req_rx) = mpsc::unbounded_channel();
    let peer = spawn_watchdog_peer(peer_reader, peer_writer, peer_cmd_rx, req_tx);

    let factory: Arc<dyn VideoDecoderFactory> = Arc::new(DropCountingDecoderFactory {
        created: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        dropped: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    });
    let sink = Arc::new(FakeSink::default());
    let (_cmd_tx, cmd_rx) = mpsc::channel(4);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(run_controller(
        Box::new(a),
        ControllerConfig {
            h264_decoder_factory: Some(factory),
            ..config("sess-1", "TOK")
        },
        plan,
        cmd_rx,
        transfer_hub().0,
        sink,
        cancel.clone(),
    ));

    // 首帧是关键帧（新解码器必须从关键帧起步），此后每秒一帧 P，持续 8 s。
    peer_cmd_tx
        .send(WatchdogPeerCmd::Packet {
            seq: 1,
            keyframe: true,
        })
        .expect("投递首帧");
    for seq in 2..=9 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        peer_cmd_tx
            .send(WatchdogPeerCmd::Packet {
                seq,
                keyframe: false,
            })
            .expect("投递 P 帧");
    }

    assert!(
        req_rx.try_recv().is_err(),
        "持续收帧期间不该请求关键帧（看门狗不应触发）"
    );
    assert!(!task.is_finished(), "收帧期间会话必须仍在运行");

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, task).await;
    peer.abort();
}

/// 无帧 3 s 发一次关键帧请求；对端补一帧后计数与级别清零，不会继续请求或升级；
/// 再次静止时仍从第 1 级（3 s 只请求关键帧，不重置解码器）重新起算。
#[tokio::test(start_paused = true)]
async fn stall_requests_once_then_recovers_without_escalation() {
    let (a, b) = tokio::io::duplex(64 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let (peer_reader, peer_writer) =
        controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;
    let (peer_cmd_tx, peer_cmd_rx) = mpsc::unbounded_channel();
    let (req_tx, mut req_rx) = mpsc::unbounded_channel();
    let peer = spawn_watchdog_peer(peer_reader, peer_writer, peer_cmd_rx, req_tx);

    let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let factory: Arc<dyn VideoDecoderFactory> = Arc::new(DropCountingDecoderFactory {
        created: Arc::clone(&created),
        dropped: Arc::clone(&dropped),
    });
    let sink = Arc::new(FakeSink::default());
    let (_cmd_tx, cmd_rx) = mpsc::channel(4);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(run_controller(
        Box::new(a),
        ControllerConfig {
            h264_decoder_factory: Some(factory),
            ..config("sess-1", "TOK")
        },
        plan,
        cmd_rx,
        transfer_hub().0,
        sink,
        cancel.clone(),
    ));
    let started = Instant::now();

    // 首帧关键帧：看门狗从此刻起算。
    peer_cmd_tx
        .send(WatchdogPeerCmd::Packet {
            seq: 1,
            keyframe: true,
        })
        .expect("投递首帧");

    // 3 s 无帧 → 第 1 级只请求一次关键帧（不动解码器）。
    let first = tokio::time::timeout(NO_FRAME_TIMEOUT + Duration::from_secs(2), req_rx.recv())
        .await
        .expect("3 s 无帧后应请求关键帧")
        .expect("关键帧请求通道不应关闭");
    let first_after = first.saturating_duration_since(started);
    assert!(
        first_after >= NO_FRAME_TIMEOUT && first_after < NO_FRAME_TIMEOUT + QOS_INTERVAL,
        "首次请求应在 3~4 s 之间，实得 {first_after:?}"
    );
    assert_eq!(created.load(Ordering::SeqCst), 1);
    assert_eq!(dropped.load(Ordering::SeqCst), 0, "第 1 级不得重置解码器");

    // 对端回应请求补一张关键帧，随后每秒一帧 P 持续 4 s：计数清零，不再请求也不升级。
    peer_cmd_tx
        .send(WatchdogPeerCmd::Packet {
            seq: 2,
            keyframe: true,
        })
        .expect("投递恢复关键帧");
    for seq in 3..=6 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        peer_cmd_tx
            .send(WatchdogPeerCmd::Packet {
                seq,
                keyframe: false,
            })
            .expect("投递 P 帧");
    }
    let last_frame_sent = Instant::now();
    assert!(req_rx.try_recv().is_err(), "恢复供帧后不该再请求关键帧");
    assert!(!task.is_finished(), "恢复供帧后会话必须继续");

    // 再次停止供帧：仍从第 1 级（3 s 后首次请求）重新起算，而不是立刻升级重置解码器。
    let second = tokio::time::timeout(NO_FRAME_TIMEOUT + Duration::from_secs(2), req_rx.recv())
        .await
        .expect("再次 3 s 无帧应请求关键帧")
        .expect("关键帧请求通道不应关闭");
    let second_after = second.saturating_duration_since(last_frame_sent);
    assert!(
        second_after >= NO_FRAME_TIMEOUT && second_after < NO_FRAME_TIMEOUT + QOS_INTERVAL,
        "恢复后的下一轮无帧仍应在 3~4 s 才首次请求，实得 {second_after:?}"
    );
    // 给第 2 级（若被误触发）足够时间执行：解码器不应被丢弃/重建，会话也不该结束。
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        0,
        "恢复供帧后计数清零，不得误升级到第 2 级"
    );
    assert_eq!(created.load(Ordering::SeqCst), 1, "解码器应保持原实例");
    assert!(!task.is_finished());

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, task).await;
    peer.abort();
}

/// 方案 W7-2 第 2/3 级：请求关键帧后持续无帧 → 约 6 s 重置解码链路（旧解码器实例被丢弃）
/// 并立即再请求一次关键帧 → 10 s 仍无帧则以 `deliberate: false` 收尾交给上层自动重连；
/// 请求总数受退避与 10 s 上界约束（不是无限刷请求）。
#[tokio::test(start_paused = true)]
async fn persistent_stall_resets_decoder_then_ends_session_for_reconnect() {
    let (a, b) = tokio::io::duplex(64 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let (peer_reader, peer_writer) =
        controlled_peer_handshake(Box::new(b), &plan, "TOK", "sess-1").await;
    let (peer_cmd_tx, peer_cmd_rx) = mpsc::unbounded_channel();
    let (req_tx, mut req_rx) = mpsc::unbounded_channel();
    let peer = spawn_watchdog_peer(peer_reader, peer_writer, peer_cmd_rx, req_tx);

    let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let factory: Arc<dyn VideoDecoderFactory> = Arc::new(DropCountingDecoderFactory {
        created: Arc::clone(&created),
        dropped: Arc::clone(&dropped),
    });
    let sink = Arc::new(FakeSink::default());
    let (_cmd_tx, cmd_rx) = mpsc::channel(4);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(run_controller(
        Box::new(a),
        ControllerConfig {
            h264_decoder_factory: Some(factory),
            ..config("sess-1", "TOK")
        },
        plan,
        cmd_rx,
        transfer_hub().0,
        sink.clone(),
        cancel.clone(),
    ));
    let started = Instant::now();

    // 先供一张关键帧让解码器实例建起来（之后才能观察第 2 级把它丢弃），随后彻底停供。
    peer_cmd_tx
        .send(WatchdogPeerCmd::Packet {
            seq: 1,
            keyframe: true,
        })
        .expect("投递首帧");

    let end = tokio::time::timeout(FREEZE_ABORT_TIMEOUT + Duration::from_secs(3), task)
        .await
        .expect("持续无帧应在第 3 级阈值附近结束会话，而不是无限重复请求")
        .expect("任务不应 panic")
        .expect("冻结自愈失败属于正常收尾（不是 IO 错误）");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= FREEZE_ABORT_TIMEOUT && elapsed < FREEZE_ABORT_TIMEOUT + Duration::from_secs(2),
        "第 3 级应在总无帧约 {FREEZE_ABORT_TIMEOUT:?} 时触发，实得 {elapsed:?}"
    );
    assert_eq!(end.reason, FREEZE_ABORT_REASON);
    assert!(
        !end.deliberate,
        "冻结自愈失败必须 deliberate:false 才会触发自动重连"
    );
    assert_eq!(
        sink.closed.lock().unwrap().as_deref(),
        Some(FREEZE_ABORT_REASON),
        "on_closed 也应收到同一原因"
    );

    // 第 2 级已生效：旧解码器实例被丢弃（新关键帧未到，不会提前重建）。
    assert_eq!(
        created.load(Ordering::SeqCst),
        1,
        "只在首帧关键帧创建过一次解码器"
    );
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        1,
        "第 2 级必须丢弃旧解码器实例"
    );

    // 请求序列：第 1 次在 ~3 s，第 2 次（第 2 级重置后的立即请求）在 ~6 s；总数有界。
    let mut requests = Vec::new();
    while let Ok(at) = req_rx.try_recv() {
        requests.push(at.saturating_duration_since(started));
    }
    assert!(
        requests.len() >= 2,
        "至少应有第 1 级请求与第 2 级重置后的立即请求，实得 {requests:?}"
    );
    assert!(
        requests.len() <= 10,
        "请求总数必须有界（不是无限刷请求），实得 {} 次：{requests:?}",
        requests.len()
    );
    let first = requests[0];
    assert!(
        first >= NO_FRAME_TIMEOUT && first < NO_FRAME_TIMEOUT + QOS_INTERVAL,
        "第 1 级应在 3~4 s 触发，实得 {first:?}"
    );
    let reset_at = requests[1];
    let expected_reset = NO_FRAME_TIMEOUT * FREEZE_RESET_AFTER_REQUESTS;
    assert!(
        reset_at >= expected_reset && reset_at < expected_reset + QOS_INTERVAL,
        "第 2 级（第 {FREEZE_RESET_AFTER_REQUESTS} 次请求同拍重置并立即再请求）应在约 {expected_reset:?} 触发，实得 {reset_at:?}"
    );

    peer.abort();
}

// ───────────────── v14：传输层带宽估计采样与上报字段 ─────────────────

/// 采样时间戳防护：`capture_ts_us == 0` 跳过且不建基准；两时钟起点相差数天仍正常
/// （只依赖差值）；单次相对漂移超 600 s 只跳过该包并把基准挪过去（下一包恢复）。
#[test]
fn bandwidth_sample_guard_handles_independent_clocks_and_drift() {
    let mut last = None;
    assert_eq!(bandwidth_sample(0, 1_000_000, &mut last), None);
    assert_eq!(last, None, "0 时间戳不得成为基准");

    let peer_base: u64 = 1_000_000_000_000; // 对端进程已跑 ~11.6 天
    let local_base: u64 = 10_000; // 本端进程刚启动
    assert_eq!(
        bandwidth_sample(peer_base, local_base, &mut last),
        Some((1_000_000_000_000, 10_000)),
        "两端时钟起点相差数天不影响采样（趋势线只看差值）"
    );

    // 正常下一包：对端 +10 ms、本端 +12 ms（排队 +2 ms）。
    let second_send = peer_base + 10_000;
    let second_recv = local_base + 12_000;
    assert_eq!(
        bandwidth_sample(second_send, second_recv, &mut last),
        Some((1_000_000_010_000, 22_000))
    );

    // 异常：本端间隔比对端间隔多 600.002 s（时钟重置/单位错位）→ 跳过本包，基准已挪过去。
    let drifted_send = peer_base + 20_000;
    let drifted_recv = local_base + 602_022_000;
    assert_eq!(
        bandwidth_sample(drifted_send, drifted_recv, &mut last),
        None
    );
    assert_eq!(
        last,
        Some((1_000_000_020_000, 602_032_000)),
        "异常样本仍要推进基准，否则后续正常样本会被同一跳变一直拒绝"
    );

    // 下一包恢复正常间隔 → 重新采信。
    assert_eq!(
        bandwidth_sample(drifted_send + 10_000, drifted_recv + 10_000, &mut last),
        Some((1_000_000_030_000, 602_042_000))
    );
}

/// 上报字段映射：状态三值对应线上常量，`trend × 1000` 四舍五入并钳在 ±1000；
/// 无样本（默认快照）映射为全零。
#[test]
fn feedback_bandwidth_fields_map_state_and_clamp_trend() {
    assert_eq!(
        feedback_bandwidth_fields(&BandwidthEstimate::default()),
        (0, 0, QOS_TREND_NORMAL, 0)
    );
    let over = feedback_bandwidth_fields(&BandwidthEstimate {
        kbps: 8_000,
        trend: 0.123_45,
        state: TrendState::Overuse,
        loss_permille: 37,
    });
    assert_eq!(over, (8_000, 123, QOS_TREND_OVERUSE, 37));
    let under = feedback_bandwidth_fields(&BandwidthEstimate {
        kbps: 12_000,
        trend: -0.5,
        state: TrendState::Underuse,
        loss_permille: 0,
    });
    assert_eq!(under, (12_000, -500, QOS_TREND_UNDERUSE, 0));
    // 越界 trend（bw.rs 不会产生，防御性钳制）：钳在 ±1000。
    let clamp_hi = feedback_bandwidth_fields(&BandwidthEstimate {
        kbps: 1,
        trend: 9.0,
        state: TrendState::Overuse,
        loss_permille: 0,
    });
    assert_eq!(clamp_hi.1, 1_000);
    let clamp_lo = feedback_bandwidth_fields(&BandwidthEstimate {
        kbps: 1,
        trend: -9.0,
        state: TrendState::Underuse,
        loss_permille: 0,
    });
    assert_eq!(clamp_lo.1, -1_000);
}

/// 可靠层快照增量 → 丢包率样本：重传段计入丢失、新发段+重传段计入总量；
/// 首个窗口（`None` 由调用方给 (0,0)）、零增量与字段回退都不能 panic 或产生负值。
#[test]
fn loss_sample_from_reliable_snapshot_delta() {
    let base = ReliableSnapshot {
        sent_segments: 100,
        retransmitted_segments: 4,
        ..ReliableSnapshot::default()
    };
    // 一个 RTT 窗口内新发 100 段、重传 8 段 → 丢包率样本 8 / 108。
    let next = ReliableSnapshot {
        sent_segments: 200,
        retransmitted_segments: 12,
        ..base
    };
    assert_eq!(loss_sample(base, next), (8, 108));
    // 无流量（两份快照相同）：total=0，调用方喂 on_loss 后丢包率归零。
    assert_eq!(loss_sample(next, next), (0, 0));
    // 只有重传没有新数据（窗口内纯恢复）：仍能反映丢包，且 lost ≤ total。
    let retx_only = ReliableSnapshot {
        sent_segments: 200,
        retransmitted_segments: 14,
        ..next
    };
    assert_eq!(loss_sample(next, retx_only), (2, 2));
    // 字段「倒退」（Relaxed 独立读取或切换后第一份）不能 panic。
    let regressed = ReliableSnapshot {
        sent_segments: 50,
        retransmitted_segments: 1,
        ..base
    };
    assert_eq!(loss_sample(next, regressed), (0, 0));
}

// ───────────────── 常驻解码线程 rt-decode（P1-4） ─────────────────

/// 假解码器记录的 `(线程 ID, 线程名)` 列表类型。
type DecodeThreadRecords = Arc<Mutex<Vec<(std::thread::ThreadId, Option<String>)>>>;

/// 记录每次 `decode` 所在线程（`ThreadId` + 线程名）的假解码器工厂。
///
/// `panic_at` 为 `Some(n)` 时第 n 次（全局计数、0 起算）`decode` 调用 panic，模拟平台解码器。
#[derive(Debug)]
struct DecodeThreadProbeFactory {
    records: DecodeThreadRecords,
    decode_calls: Arc<std::sync::atomic::AtomicUsize>,
    panic_at: Option<usize>,
    created: Arc<std::sync::atomic::AtomicUsize>,
}

impl VideoDecoderFactory for DecodeThreadProbeFactory {
    fn codec(&self) -> CodecId {
        CodecId::H264
    }

    fn create(&self) -> RemoteResult<Box<dyn VideoDecoderApi>> {
        self.created.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(DecodeThreadProbeDecoder {
            records: Arc::clone(&self.records),
            decode_calls: Arc::clone(&self.decode_calls),
            panic_at: self.panic_at,
        }))
    }
}

/// 记录调用线程、可按需 panic 的假解码器。
struct DecodeThreadProbeDecoder {
    records: DecodeThreadRecords,
    decode_calls: Arc<std::sync::atomic::AtomicUsize>,
    panic_at: Option<usize>,
}

impl VideoDecoderApi for DecodeThreadProbeDecoder {
    fn decode(&mut self, _data: &[u8]) -> RemoteResult<Option<crate::video::DecodedVideoFrame>> {
        let call = self.decode_calls.fetch_add(1, Ordering::SeqCst);
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((
                std::thread::current().id(),
                std::thread::current().name().map(str::to_owned),
            ));
        assert!(
            self.panic_at != Some(call),
            "模拟平台解码器在 rt-decode 线程内 panic（第 {call} 次 decode）"
        );
        Ok(Some(crate::video::DecodedVideoFrame {
            width: 2,
            height: 2,
            rgba: vec![0_u8; 2 * 2 * 4],
            nv12: None,
            surface_id: 0,
        }))
    }
}

/// 多帧解码始终落在同一条具名 `rt-decode` 常驻 OS 线程上，绝不在 tokio/测试线程执行。
#[tokio::test]
async fn decode_runs_on_one_dedicated_rt_decode_thread_across_frames() {
    let sink = Arc::new(SeqSink::default());
    let records = Arc::new(Mutex::new(Vec::new()));
    let decode_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let factory: Arc<dyn VideoDecoderFactory> = Arc::new(DecodeThreadProbeFactory {
        records: Arc::clone(&records),
        decode_calls: Arc::clone(&decode_calls),
        panic_at: None,
        created: Arc::clone(&created),
    });
    let (queue, _notices, _shared, cancel, task) = spawn_decode_loop(Arc::clone(&sink), factory);
    let caller_thread = std::thread::current().id();

    queue.push(DecodeJob::SelectCodec(CodecId::H264));
    queue.push(packet(1, true));
    for seq in 2..=5_u64 {
        queue.push(packet(seq, false));
    }
    // 关闭队列：解码任务把 5 帧全部解完后自行退出（确定性等待，无需轮询呈现节流）。
    queue.close();
    tokio::time::timeout(WAIT, task)
        .await
        .expect("解码任务应及时排空并退出")
        .expect("解码任务不应 panic");
    cancel.cancel();

    assert_eq!(decode_calls.load(Ordering::SeqCst), 5);
    assert_eq!(
        created.load(Ordering::SeqCst),
        1,
        "多帧复用同一个解码器实例（不因线程归属变化而重建）"
    );
    let records = records
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(records.len(), 5, "每次 decode 都应记录到调用线程");
    let decode_thread = records[0].0;
    for (id, name) in &records {
        assert_eq!(*id, decode_thread, "多帧 decode 必须在同一条常驻线程上");
        assert_eq!(name.as_deref(), Some("rt-decode"));
        assert_ne!(*id, caller_thread, "解码不得在 tokio/测试线程上执行");
    }
}

/// `decode` 在线程内 panic：`catch_unwind` 兜住并回传失败，走既有「解码失败重建」路径
/// （解码器丢弃、上报断链等下一张关键帧）；线程保持存活，重建后仍在这条 `rt-decode` 线程解码。
#[tokio::test]
async fn decode_panic_rebuilds_decoder_and_keeps_rt_decode_thread() {
    let sink = Arc::new(SeqSink::default());
    let records = Arc::new(Mutex::new(Vec::new()));
    let decode_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let factory: Arc<dyn VideoDecoderFactory> = Arc::new(DecodeThreadProbeFactory {
        records: Arc::clone(&records),
        decode_calls: Arc::clone(&decode_calls),
        panic_at: Some(0),
        created: Arc::clone(&created),
    });
    let (queue, mut notices, _shared, cancel, task) = spawn_decode_loop(Arc::clone(&sink), factory);

    queue.push(DecodeJob::SelectCodec(CodecId::H264));
    queue.push(packet(1, true));
    let broken = tokio::time::timeout(WAIT, async {
        loop {
            match notices.recv().await {
                Some(DecodeNotice::Broken { display, reason }) => return (display, reason),
                Some(DecodeNotice::Satisfied) => {}
                None => panic!("通知通道不应关闭"),
            }
        }
    })
    .await
    .expect("panic 应经解码失败路径上报断链");
    assert_eq!(broken, (0, KeyframeReason::DecodeError));
    assert_eq!(
        created.load(Ordering::SeqCst),
        1,
        "panic 后不立刻重建实例，等下一张关键帧"
    );
    assert!(sink.presented().is_empty(), "panic 的帧不得上屏");

    // 下一张关键帧：重建解码器并正常解码（线程仍是 panic 前那一条）。
    queue.push(packet(2, true));
    let ok = tokio::time::timeout(WAIT, async {
        loop {
            if !sink.presented().is_empty() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("关键帧应重建解码器并出帧");
    assert!(ok);
    assert_eq!(sink.presented(), vec![2], "恢复后只呈现新关键帧");
    assert_eq!(
        created.load(Ordering::SeqCst),
        2,
        "关键帧到达后才重建解码器实例"
    );
    let records = records
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(records.len(), 2, "一次 panic 调用 + 一次成功调用");
    assert_eq!(
        records[0].0, records[1].0,
        "panic 后 rt-decode 线程必须存活并继续接单"
    );
    assert_eq!(records[0].1.as_deref(), Some("rt-decode"));
    assert_eq!(records[1].1.as_deref(), Some("rt-decode"));

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, task).await;
}

/// 常驻解码线程的收尾与通道断开恢复：`shutdown` 能 join 回收空闲的 `rt-decode` 线程；
/// 投递端断开后再次 `submit` 会自动重建新线程并成功解码（不会卡在已死的通道上）。
#[tokio::test]
async fn decode_worker_shutdown_joins_idle_thread_and_resubmits_after_disconnect() {
    let records = Arc::new(Mutex::new(Vec::new()));
    let decode_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let created = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let factory = DecodeThreadProbeFactory {
        records: Arc::clone(&records),
        decode_calls: Arc::clone(&decode_calls),
        panic_at: None,
        created: Arc::clone(&created),
    };

    // ① 首次投递按需起线程；单次调用成功后 shutdown 应能 join 回收（空闲线程立即退出）。
    let mut worker = DecodeWorker::new();
    let rx = worker
        .submit(factory.create().expect("应能创建解码器"), vec![1, 2, 3])
        .expect("应能投递到 rt-decode");
    match rx.await.expect("应收到回执") {
        DecodeReply::Done {
            decoder, result, ..
        } => {
            assert!(result.is_ok(), "正常 decode 应成功");
            drop(decoder);
        }
        DecodeReply::Failed(err) => panic!("不应失败：{err}"),
    }
    assert!(
        worker.shutdown(),
        "会话收尾应能 join 回收空闲的 rt-decode 线程"
    );

    // ② 模拟投递通道断开（线程随之退出）：再次投递必须自动重建新线程并成功解码。
    let mut detached = DecodeWorker::new();
    let rx = detached
        .submit(factory.create().expect("应能创建解码器"), vec![4, 5, 6])
        .expect("应能投递到 rt-decode");
    match rx.await.expect("应收到回执") {
        DecodeReply::Done { result, .. } => assert!(result.is_ok()),
        DecodeReply::Failed(err) => panic!("不应失败：{err}"),
    }
    detached.tx = None; // 丢弃投递端 = 关闭通道，旧线程退出
    let rx = detached
        .submit(factory.create().expect("应能创建解码器"), vec![7, 8, 9])
        .expect("通道断开后应自动重建线程");
    match rx.await.expect("应收到回执") {
        DecodeReply::Done { result, .. } => assert!(result.is_ok()),
        DecodeReply::Failed(err) => panic!("重建后的线程不应失败：{err}"),
    }
    assert!(detached.shutdown(), "重建的线程同样应被 join 回收");

    let records = records
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(records.len(), 3);
    for (_, name) in &records {
        assert_eq!(name.as_deref(), Some("rt-decode"));
    }
    assert_ne!(
        records[1].0, records[2].0,
        "通道断开重建后应是一条新的常驻线程（旧线程已退出）"
    );
}
