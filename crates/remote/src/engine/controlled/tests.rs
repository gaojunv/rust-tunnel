use super::*;
use crate::auth::{PendingSession, PendingSessions};
use crate::crypto::{derive_session_keys, Cipher};
use crate::error::RemoteResult;
use crate::outbound::*;
use crate::screen::{
    CapturedPatches, Clipboard, DisplayInfo, EncodeOptions, EncodeRates, GpuFrame, InputEvent,
    InputSink, KeyEvent, MouseButton, RawFrame, ScreenPatch, ScreenSource,
};
use crate::session::{
    plan_controller_handshake, ControllerHandshake, Lane, SessionCodec, SessionFrame,
    SessionMessage, LIVENESS_TIMEOUT,
};
use crate::transfer::{TransferEvent, TransferHub};
use crate::transport::BoxDuplex;
use rust_tunnel_common::protocol::RemoteMode;
use std::fmt::Write as _;
use std::pin::Pin;
use std::sync::atomic::{AtomicU16, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt as _;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf, ReadHalf, WriteHalf};
use tokio::sync::mpsc;
use tokio_util::codec::{FramedRead, FramedWrite};
use tokio_util::sync::CancellationToken;

/// 单条等待上限，避免测试挂死。
const WAIT: Duration = Duration::from_secs(5);

type PeerRead = FramedRead<ReadHalf<BoxDuplex>, SessionCodec>;
type PeerWrite = FramedWrite<WriteHalf<BoxDuplex>, SessionCodec>;

/// 造一帧纯色 RGBA。
fn solid(display: u32, w: u32, h: u32) -> RawFrame {
    RawFrame {
        display,
        width: w,
        height: h,
        rgba: [40u8, 80, 120, 255].repeat((w * h) as usize),
        gpu: None,
        changed: true,
        changed_permille: 1000,
    }
}

/// 采集开始即报信、随后阻塞 `delay` 的假采集源（模拟 Wayland portal 的慢采集）。
struct SlowScreen {
    started: mpsc::UnboundedSender<()>,
    delay: Duration,
}

impl ScreenSource for SlowScreen {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![DisplayInfo {
            id: 0,
            width: 32,
            height: 24,
            name: "slow".into(),
            primary: true,
        }]
    }

    fn capture(&self, display: u32) -> RemoteResult<RawFrame> {
        let _ = self.started.send(());
        std::thread::sleep(self.delay);
        Ok(solid(display, 32, 24))
    }
}

/// 大分辨率**噪声**帧：VP9 关键帧远大于小容量 duplex，首帧发送必然阻塞。
struct NoiseScreen;

impl ScreenSource for NoiseScreen {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![DisplayInfo {
            id: 0,
            width: 800,
            height: 600,
            name: "noise".into(),
            primary: true,
        }]
    }

    fn capture(&self, display: u32) -> RemoteResult<RawFrame> {
        let (w, h) = (800u32, 600u32);
        // 确定性伪随机（LCG），避免引额外依赖。
        let mut x: u32 = 0x1234_5678;
        let mut rgba = Vec::with_capacity((w * h) as usize * 4);
        for _ in 0..(w * h) {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            rgba.push(u8::try_from(x >> 24).unwrap_or(0));
            rgba.push(u8::try_from((x >> 16) & 0xff).unwrap_or(0));
            rgba.push(u8::try_from((x >> 8) & 0xff).unwrap_or(0));
            rgba.push(255);
        }
        Ok(RawFrame {
            display,
            width: w,
            height: h,
            rgba,
            gpu: None,
            changed: true,
            changed_permille: 1000,
        })
    }
}

/// 首次采集 panic、之后正常的假采集源：模拟平台抓屏代码崩溃。
struct PanicOnceScreen {
    calls: AtomicUsize,
}

impl PanicOnceScreen {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ScreenSource for PanicOnceScreen {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![DisplayInfo {
            id: 0,
            width: 8,
            height: 8,
            name: "panic-once".into(),
            primary: true,
        }]
    }

    fn capture(&self, display: u32) -> RemoteResult<RawFrame> {
        // 第一次采集即 panic（模拟平台抓屏崩溃），之后正常出帧。
        assert!(
            self.calls.fetch_add(1, Ordering::SeqCst) != 0,
            "模拟抓屏崩溃"
        );
        Ok(solid(display, 8, 8))
    }
}

/// 每次采集都「慢过看门狗」的假采集源：模拟真正挂死的采集侧。
struct HangingScreen {
    calls: AtomicUsize,
}

impl HangingScreen {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ScreenSource for HangingScreen {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![DisplayInfo {
            id: 0,
            width: 8,
            height: 8,
            name: "hanging".into(),
            primary: true,
        }]
    }

    fn capture(&self, _display: u32) -> RemoteResult<RawFrame> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(400));
        Err(RemoteError::Platform("挂死的采集".to_owned()))
    }
}

/// 显示器列表会变的假采集源：前 `stable_calls` 次返回旧列表，之后返回新列表。
struct ShiftingScreen {
    calls: AtomicUsize,
    old: Vec<DisplayInfo>,
    new: Vec<DisplayInfo>,
    stable_calls: usize,
}

impl ScreenSource for ShiftingScreen {
    fn displays(&self) -> Vec<DisplayInfo> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call < self.stable_calls {
            self.old.clone()
        } else {
            self.new.clone()
        }
    }

    fn capture(&self, _display: u32) -> RemoteResult<RawFrame> {
        Err(RemoteError::Platform("测试不采集".to_owned()))
    }
}

/// 读取剪贴板会长时间阻塞的假实现（X11 下别的进程持有 selection 的真实情形）。
struct SlowClipboard {
    delay: Duration,
}

impl Clipboard for SlowClipboard {
    fn get(&self) -> RemoteResult<String> {
        std::thread::sleep(self.delay);
        Ok("慢".to_owned())
    }

    fn set(&self, _text: &str) -> RemoteResult<()> {
        Ok(())
    }
}

/// 记录注入事件（并经通道转发，供时序断言）。
struct RecordingInput {
    notify: Mutex<Option<mpsc::UnboundedSender<InputEvent>>>,
    /// 锁屏调用次数（`Insert` 之外的 `InputSink::lock_screen`）。
    locks: AtomicU32,
}

impl RecordingInput {
    fn with_notify() -> (Arc<Self>, mpsc::UnboundedReceiver<InputEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                notify: Mutex::new(Some(tx)),
                locks: AtomicU32::new(0),
            }),
            rx,
        )
    }

    /// 本端被请求锁屏的次数。
    fn lock_count(&self) -> u32 {
        self.locks.load(Ordering::SeqCst)
    }

    fn record(&self, event: InputEvent) {
        if let Ok(guard) = self.notify.lock() {
            if let Some(tx) = guard.as_ref() {
                let _ = tx.send(event);
            }
        }
    }
}

impl InputSink for RecordingInput {
    fn mouse_move(&self, x: i32, y: i32, display: u32) -> RemoteResult<()> {
        self.record(InputEvent::MouseMove { x, y, display });
        Ok(())
    }
    fn mouse_button(&self, button: MouseButton, pressed: bool) -> RemoteResult<()> {
        self.record(InputEvent::MouseButton { button, pressed });
        Ok(())
    }
    fn wheel(&self, dx: i32, dy: i32) -> RemoteResult<()> {
        self.record(InputEvent::Wheel { dx, dy });
        Ok(())
    }
    fn key(&self, event: KeyEvent) -> RemoteResult<()> {
        self.record(InputEvent::Key(event));
        Ok(())
    }
    fn lock_screen(&self) -> RemoteResult<()> {
        self.locks.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// 空闲的传输状态机（这些用例不测文件传输）。
fn transfer_hub() -> (TransferHub, mpsc::UnboundedReceiver<TransferEvent>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (TransferHub::new(None, std::env::temp_dir(), tx), rx)
}

fn config(pending: Arc<PendingSessions>, mode: RemoteMode) -> ControlledConfig {
    config_with(pending, mode, CAPTURE_WATCHDOG)
}

/// 同 [`config`]，但可指定采集看门狗时限（看门狗用例需要极短的值，否则测试要等满 10s）。
fn config_with(
    pending: Arc<PendingSessions>,
    mode: RemoteMode,
    capture_watchdog: Duration,
) -> ControlledConfig {
    ControlledConfig {
        session_id: "sess-1".to_owned(),
        local_name: "222222222".to_owned(),
        mode,
        pending,
        encode: EncodeOptions::default(),
        allow_native_resolution: false,
        capture_watchdog,
        unchanged_resend: UNCHANGED_RESEND_INTERVAL,
        stats: SessionStatsReporter::noop(),
        h264_encoder_factory: None,
        h265_encoder_factory: None,
        allow_444: false,
        lock_on_disconnect: Arc::new(AtomicBool::new(false)),
        audio: None,
        audio_allowed: Arc::new(AtomicBool::new(true)),
    }
}

/// 无回退的编码任务参数（大多数用例只关心正常路径）。
fn no_fallback(codec: CodecId) -> EncodeFallback {
    EncodeFallback {
        h264: None,
        vp9: vp9_encoder_factory(),
        vp9_attempted: false,
        codec_state: Arc::new(AtomicU8::new(codec_to_u8(codec))),
    }
}

/// 可切换成功/失败的假编码器工厂：运行时回退测试用。
#[derive(Debug)]
struct FakeCodecFactory {
    codec: CodecId,
    fail: Arc<AtomicBool>,
}

impl FakeCodecFactory {
    /// 总是创建成功的工厂。
    fn ok(codec: CodecId) -> Arc<Self> {
        Arc::new(Self {
            codec,
            fail: Arc::new(AtomicBool::new(false)),
        })
    }

    /// 总是创建失败的工厂。
    fn failing(codec: CodecId) -> Arc<Self> {
        Arc::new(Self {
            codec,
            fail: Arc::new(AtomicBool::new(true)),
        })
    }

    /// 初始成功的工厂 + 一个可切换失败位的句柄（模拟「先成功、后几何重建失败」）。
    fn switchable(codec: CodecId) -> (Arc<Self>, Arc<AtomicBool>) {
        let fail = Arc::new(AtomicBool::new(false));
        (
            Arc::new(Self {
                codec,
                fail: Arc::clone(&fail),
            }),
            fail,
        )
    }
}

impl VideoEncoderFactory for FakeCodecFactory {
    fn codec(&self) -> CodecId {
        self.codec
    }

    fn create(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        if self.fail.load(Ordering::Relaxed) {
            return Err(RemoteError::Platform("假编码器创建失败".to_owned()));
        }
        Ok(Box::new(FakeH264Encoder {
            width,
            height,
            bitrate: target_bitrate_kbps,
            fps: u32::from(max_fps),
            log: None,
        }))
    }
}

/// 用指定 codec / 工厂 / 回退链起一个编码任务（其余接线与生产一致）。
fn spawn_encode(
    codec: CodecId,
    factory: Arc<dyn VideoEncoderFactory>,
    fallback: EncodeFallback,
    out_tx: mpsc::Sender<SessionFrame>,
    job_rx: mpsc::Receiver<EncodeJob>,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    spawn_encode_with(
        ENCODE_REPLY_TIMEOUT,
        IdrTracker::new(),
        codec,
        factory,
        fallback,
        out_tx,
        job_rx,
        cancel,
    )
}

/// 同 [`spawn_encode`]，但可注入看门狗时限与 IDR 在途跟踪点（看门狗用例需要短时限与观测）。
#[expect(
    clippy::too_many_arguments,
    reason = "测试接线要同时注入看门狗时限、IDR 跟踪点与常规编码依赖，打包成结构体反而多一层"
)]
fn spawn_encode_with(
    encode_reply_timeout: Duration,
    idr_tracker: Arc<IdrTracker>,
    codec: CodecId,
    factory: Arc<dyn VideoEncoderFactory>,
    fallback: EncodeFallback,
    out_tx: mpsc::Sender<SessionFrame>,
    job_rx: mpsc::Receiver<EncodeJob>,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(encode_loop(
        job_rx,
        out_tx,
        cancel,
        Some(encode_reply_timeout),
        SessionStatsReporter::noop(),
        codec,
        factory,
        UNCHANGED_RESEND_INTERVAL,
        // 测试：无输入活动（代次恒 0）。
        Arc::new(AtomicU64::new(0)),
        Arc::new(ScreenSendMeter::new()),
        Arc::new(EncodeBudget::new()),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
        // 升级信号：测试里默认不置位（需要时各自构造并传入）。
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU32::new(MAX_ENCODE_WIDTH)),
        Arc::new(std::sync::Mutex::new(None)),
        Arc::new(std::sync::Mutex::new(latency::LatencyWindow::new())),
        idr_tracker,
        fallback,
    ))
}

/// 造一个编码任务（默认档位、可选强制关键帧）。
fn encode_job(frame: RawFrame, force_keyframe: bool) -> EncodeJob {
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    EncodeJob {
        display: 0,
        rates,
        keyframe_bitrate_kbps: rates.bitrate_kbps,
        force_keyframe,
        force_encode: false,
        capture_us: 0,
        capture_wait_us: None,
        capture_ts_us: 0,
        input_to_capture_us: None,
        input_to_change_us: None,
        frame,
    }
}

fn pending_with(token: &str) -> Arc<PendingSessions> {
    let pending = Arc::new(PendingSessions::new());
    pending.insert(PendingSession::new(
        "sess-1".to_owned(),
        token.to_owned(),
        "home-nas".to_owned(),
        RemoteMode::Control,
    ));
    pending
}

/// 普通（4:2:0）协商矩阵：是否优先 H.265 由**控制端请求**（`offer.h265`）表达，
/// 被控端只按本端编码能力接受；其次 H.264，最后 VP9。
///
/// `offer` 是 `(h264, vp9, h265, h265_444, want_444)`；这里没有 4:4:4（`want_444=false`）。
#[test]
fn choose_codec_prefers_h265_then_h264_then_vp9() {
    // 全支持 + 控制端请求 H.265 + 本端有 H.265 编码器 → H.265。
    assert_eq!(
        choose_codec(
            Some((true, true, true, false, false)),
            true,
            true,
            false,
            false
        ),
        CodecChoice::plain(CodecId::H265)
    );
    // 本端没有 H.265 编码器 → 退回 H.264（H.264 编码器与对端声明都在）。
    assert_eq!(
        choose_codec(
            Some((true, true, true, false, false)),
            true,
            false,
            false,
            false
        ),
        CodecChoice::plain(CodecId::H264)
    );
    // 控制端没请求/没声明 H.265 → H.264。
    assert_eq!(
        choose_codec(
            Some((true, true, false, false, false)),
            true,
            true,
            false,
            false
        ),
        CodecChoice::plain(CodecId::H264)
    );
    // 控制端没请求 H.265（`offer.h265=false`，即便 `h265_444` 位为真）→ 不选 H.265，回 H.264。
    assert_eq!(
        choose_codec(
            Some((true, true, false, true, false)),
            true,
            true,
            false,
            false
        ),
        CodecChoice::plain(CodecId::H264)
    );
    // 只有 H.265 能力、控制端没请求 H.265、本端无 H.264 编码器 → VP9。
    assert_eq!(
        choose_codec(
            Some((false, true, false, false, false)),
            false,
            true,
            false,
            false
        ),
        CodecChoice::plain(CodecId::Vp9)
    );
    // 对端只声明 H.264、控制端没请求 H.265，本端无 H.264 编码器 → VP9（不降级）。
    assert_eq!(
        choose_codec(
            Some((true, true, false, false, false)),
            false,
            true,
            false,
            false
        ),
        CodecChoice::plain(CodecId::Vp9)
    );
    // 本端没有 H.264 编码器：即便对端支持也不能选 H.264。
    assert_eq!(
        choose_codec(
            Some((true, true, false, false, false)),
            false,
            false,
            false,
            false
        ),
        CodecChoice::plain(CodecId::Vp9)
    );
    // 对端不支持 H.264：本端有编码器也不选。
    assert_eq!(
        choose_codec(
            Some((false, true, false, false, false)),
            true,
            false,
            false,
            false
        ),
        CodecChoice::plain(CodecId::Vp9)
    );
    // 超时/关闭（None）一律回退 VP9。
    assert_eq!(
        choose_codec(None, true, true, true, false),
        CodecChoice::plain(CodecId::Vp9)
    );
    assert_eq!(
        choose_codec(None, false, false, false, false),
        CodecChoice::plain(CodecId::Vp9)
    );
}

/// 文字优先（4:4:4）：控制端请求（`want_444`）且被控端允许（`allow_444`）时才启用；
/// 有 HEVC 4:4:4 硬件能力时优先它，否则回退 VP9 软件 4:4:4。HEVC 必须由控制端同时
/// 声明（`h265`），否则不选 HEVC 4:4:4。
#[expect(
    clippy::too_many_lines,
    reason = "4:4:4 协商真值表逐条断言（请求/允许/能力/VP9 组合），拆开反而要重复同一套构造"
)]
#[test]
fn choose_codec_prefer_444_prefers_h265_444_then_vp9() {
    let h265_444 = CodecChoice {
        codec: CodecId::H265,
        h265_444: true,
    };
    // 控制端请求 4:4:4 + 被控端允许 + 双方都有 HEVC 4:4:4：选 H.265 4:4:4，压过软件 VP9
    // 与 4:2:0 H.264/H.265。
    assert_eq!(
        choose_codec(Some((true, true, true, true, true)), true, true, true, true),
        h265_444
    );
    // 控制器不提供 VP9：仍选 H.265 4:4:4。
    assert_eq!(
        choose_codec(
            Some((true, false, true, true, true)),
            true,
            true,
            true,
            true
        ),
        h265_444
    );
    // 控制器声明 4:4:4，但本端没有 4:4:4 编码器 → 回退 VP9（软件 4:4:4 兜底）。
    assert_eq!(
        choose_codec(
            Some((true, true, true, true, true)),
            true,
            true,
            false,
            true
        ),
        CodecChoice::plain(CodecId::Vp9)
    );
    // 控制端没请求 H.265（`h265=false`，`h265_444=false`）：不能选 HEVC 4:4:4，回 VP9。
    assert_eq!(
        choose_codec(
            Some((true, true, false, false, true)),
            true,
            true,
            true,
            true
        ),
        CodecChoice::plain(CodecId::Vp9)
    );
    // 控制器没声明 4:4:4 能力：`want_444` 仍按原规则选 VP9（文字优先）。
    assert_eq!(
        choose_codec(
            Some((true, true, true, false, true)),
            true,
            true,
            true,
            true
        ),
        CodecChoice::plain(CodecId::Vp9)
    );
    // 只有 H.264 可用时同样选 VP9。
    assert_eq!(
        choose_codec(
            Some((true, true, false, false, true)),
            true,
            false,
            false,
            true
        ),
        CodecChoice::plain(CodecId::Vp9)
    );
    // 控制器不提供 VP9 且没声明 H.265：`want_444` 按原规则回落 H.264——
    // 4:4:4 是偏好不是硬要求，不能把会话逼死。
    assert_eq!(
        choose_codec(
            Some((true, false, false, false, true)),
            true,
            true,
            false,
            true
        ),
        CodecChoice::plain(CodecId::H264)
    );
    // 控制器不提供 VP9 且本端只有 H.265 编码器、没有 4:4:4 编码器 → H.265（4:2:0）。
    assert_eq!(
        choose_codec(
            Some((false, false, true, true, true)),
            false,
            true,
            false,
            true
        ),
        CodecChoice::plain(CodecId::H265)
    );
    // 控制端没请求 4:4:4（`want_444 = false`）同一 offer 回到普通 H.265（4:2:0）：VP9 不被优先。
    assert_eq!(
        choose_codec(
            Some((true, true, true, true, false)),
            true,
            true,
            true,
            true
        ),
        CodecChoice::plain(CodecId::H265)
    );
    // 被控端不允许 4:4:4（`allow_444 = false`）：即便控制端请求且能力齐全也回普通 H.265；
    // 没有 H.265 编码器时回 H.264。
    assert_eq!(
        choose_codec(
            Some((true, true, true, true, true)),
            true,
            true,
            true,
            false
        ),
        CodecChoice::plain(CodecId::H265)
    );
    assert_eq!(
        choose_codec(
            Some((true, true, true, true, true)),
            true,
            false,
            true,
            false
        ),
        CodecChoice::plain(CodecId::H264)
    );
    // 控制端请求 4:4:4 但本端不具备 VP9 且没有可用 HEVC（`h265=false`）→ 回退 H.264，
    // 不把会话逼死。
    assert_eq!(
        choose_codec(
            Some((true, false, false, false, true)),
            true,
            true,
            false,
            true
        ),
        CodecChoice::plain(CodecId::H264)
    );
    // 超时/关闭同样回退 VP9（默认 codec）。
    assert_eq!(
        choose_codec(None, true, true, true, true),
        CodecChoice::plain(CodecId::Vp9)
    );
}

/// 旧用例（保留其语义）：H.264 需要「本端有编码器」且「控制器声明支持」。
#[test]
fn choose_codec_requires_both_sides_to_support_h264() {
    // 对端不支持 H.265 + 本端只有 H.264 → H.264。
    assert_eq!(
        choose_codec(
            Some((true, true, false, false, false)),
            true,
            false,
            false,
            false
        ),
        CodecChoice::plain(CodecId::H264)
    );
}

/// `codec_to_u8` / `codec_from_u8` 必须互逆；未知值按兜底 codec（VP9）处理。
#[test]
fn codec_u8_roundtrip() {
    for codec in [CodecId::Vp9, CodecId::H264, CodecId::H265] {
        assert_eq!(codec_from_u8(codec_to_u8(codec)), codec);
    }
    assert_eq!(codec_from_u8(200), CodecId::Vp9, "未知值应兜底到 VP9");
}

/// 回退链 `H265 → H264 → Vp9`：每级只消费一次，Vp9 之后不再回退。
#[test]
fn encode_fallback_chain_is_h265_h264_vp9_each_once() {
    let h264: Arc<dyn VideoEncoderFactory> = FakeCodecFactory::ok(CodecId::H264);
    let vp9: Arc<dyn VideoEncoderFactory> = FakeCodecFactory::ok(CodecId::Vp9);
    let mut fb = EncodeFallback {
        h264: Some(Arc::clone(&h264)),
        vp9: Arc::clone(&vp9),
        vp9_attempted: false,
        codec_state: Arc::new(AtomicU8::new(codec_to_u8(CodecId::H265))),
    };

    let (codec, factory) = fb.next(CodecId::H265).expect("H265 应先落到 H264");
    assert_eq!(codec, CodecId::H264);
    assert!(Arc::ptr_eq(&factory, &h264), "必须交出注入的 H.264 工厂");

    let (codec, factory) = fb.next(CodecId::H264).expect("H264 应再落到 VP9");
    assert_eq!(codec, CodecId::Vp9);
    assert!(Arc::ptr_eq(&factory, &vp9), "必须交出注入的 VP9 工厂");

    assert!(fb.next(CodecId::Vp9).is_none(), "VP9 之后没有下一级");
    assert!(fb.next(CodecId::H264).is_none(), "VP9 已经尝试过，不再回退");
    assert!(fb.next(CodecId::H265).is_none(), "H.264 与 VP9 都已消费完");
}

/// 没有可用的 H.264 时，H265 直接落 VP9；VP9 自身没有下一级。
#[test]
fn encode_fallback_h265_goes_straight_to_vp9_without_h264() {
    let vp9: Arc<dyn VideoEncoderFactory> = FakeCodecFactory::ok(CodecId::Vp9);
    let mut fb = EncodeFallback {
        h264: None,
        vp9,
        vp9_attempted: false,
        codec_state: Arc::new(AtomicU8::new(codec_to_u8(CodecId::H265))),
    };
    assert_eq!(fb.next(CodecId::H265).map(|(c, _)| c), Some(CodecId::Vp9));
    assert!(fb.next(CodecId::Vp9).is_none(), "VP9 之后没有下一级");
}

/// 显示器签名：与枚举顺序无关、空列表为空签名、尺寸/编号变化看得出来。
#[test]
fn display_signature_is_order_independent_and_tracks_geometry() {
    fn display(id: u32, width: u32, height: u32, name: &str, primary: bool) -> DisplayInfo {
        DisplayInfo {
            id,
            width,
            height,
            name: name.to_owned(),
            primary,
        }
    }
    let a = display(0, 1920, 1080, "内置", true);
    let b = display(1, 2560, 1440, "外接", false);

    // 枚举顺序不保证稳定：顺序不同但内容相同必须视为同一个签名。
    assert_eq!(
        display_signature(&[a.clone(), b.clone()]),
        display_signature(&[b.clone(), a.clone()])
    );
    // 空列表：空签名（调用方据此判定「枚举失败/没有显示器」）。
    assert_eq!(display_signature(&[]).len(), 0);
    // 尺寸变化必须改变签名（分辨率变化要重建编码器）。
    let resized = display(1, 1920, 1080, "外接", false);
    assert_ne!(
        display_signature(&[a.clone(), b.clone()]),
        display_signature(&[a.clone(), resized])
    );
    // 编号变化也必须改变签名（换了一块屏）。
    let renumbered = display(2, 2560, 1440, "外接", false);
    assert_ne!(
        display_signature(&[a.clone(), b.clone()]),
        display_signature(&[a.clone(), renumbered])
    );
    // name/primary 不参与签名：它们不影响采集几何，不该触发重建/IDR。
    let renamed = display(1, 2560, 1440, "改了个名", true);
    assert_eq!(
        display_signature(&[a, b]),
        display_signature(&[renamed, display(0, 1920, 1080, "x", false)])
    );
}

/// 协商读取器应返回控制器声明的能力，并在窗口内正常应答心跳。
#[tokio::test]
async fn codec_offer_is_read_and_heartbeat_answered_during_negotiation() {
    let (peer, us) = tokio::io::duplex(4096);
    let (read_half, _write_half) = tokio::io::split(Box::new(us) as BoxDuplex);
    let mut reader = FramedRead::new(read_half, SessionCodec::new());
    let mut peer_writer = FramedWrite::new(Box::new(peer) as BoxDuplex, SessionCodec::new());
    let (queues, mut rx) = OutboundQueues::new();
    let cancel = CancellationToken::new();

    // 控制器：先一条心跳（协商窗口内要应答），再发 offer。
    peer_writer
        .send(SessionFrame::control(SessionMessage::Heartbeat {
            t1_us: 0,
        }))
        .await
        .expect("发心跳");
    peer_writer
        .send(SessionFrame::control(SessionMessage::CodecOffer {
            h264: true,
            vp9: true,
            h265: false,
            h265_444: false,
            want_444: true,
        }))
        .await
        .expect("发 offer");

    let outcome = read_codec_offer(&mut reader, &queues, &cancel, WAIT)
        .await
        .expect("读 offer 应成功");
    match outcome {
        CodecOfferOutcome::Offer {
            h264,
            vp9,
            h265,
            h265_444,
            want_444,
        } => {
            assert!(
                h264 && vp9 && !h265 && !h265_444,
                "应原样带回控制器的能力声明"
            );
            assert!(want_444, "应原样带回控制器的 4:4:4 请求偏好");
        }
        _ => panic!("应收到 CodecOffer"),
    }
    // 心跳必须在协商阶段就被应答，否则控制器首个 RTT 样本会凭空消失。
    assert!(
        matches!(
            rx.ctrl.recv().await,
            Some(SessionFrame {
                message: SessionMessage::HeartbeatAck { .. },
                ..
            })
        ),
        "协商阶段收到 Heartbeat 必须回 HeartbeatAck"
    );
}

/// 对端不发 offer 时必须超时回退，而不是永久卡住。
#[tokio::test]
async fn codec_offer_timeout_is_reported() {
    let (peer, us) = tokio::io::duplex(1024);
    let (read_half, _write_half) = tokio::io::split(Box::new(us) as BoxDuplex);
    let mut reader = FramedRead::new(read_half, SessionCodec::new());
    let (queues, _rx) = OutboundQueues::new();
    let cancel = CancellationToken::new();

    let started = Instant::now();
    let outcome = read_codec_offer(&mut reader, &queues, &cancel, Duration::from_millis(30))
        .await
        .expect("超时不是错误");
    assert!(
        matches!(outcome, CodecOfferOutcome::Timeout),
        "应为 Timeout"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "超时路径应立即返回，实得 {:?}",
        started.elapsed()
    );
    // 对端保持存活但没有发任何消息。
    drop(peer);
}

/// 端到端：对端完成握手却**不发** `CodecOffer`，被控端必须超时回退 VP9 并继续会话。
///
/// 用 `start_paused` 的虚拟时钟跳过真实的 5s 等待；断言的是「超时之后真的发出
/// `CodecSelect{Vp9}`」这一接线，而不只是「一个纯函数返回了 Timeout」。
#[tokio::test(start_paused = true)]
async fn missing_codec_offer_falls_back_to_vp9_end_to_end() {
    let (a, b) = tokio::io::duplex(64 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let (input, _input_rx) = RecordingInput::with_notify();
    let cancel = CancellationToken::new();
    let ctld = tokio::spawn(run_controlled(
        Box::new(b),
        config(pending_with("TOK"), RemoteMode::Control),
        Arc::new(EmptyScreenSource),
        input,
        None,
        transfer_hub().0,
        cancel.clone(),
    ));
    let (mut peer_reader, _peer_writer) =
        controller_peer_handshake_with(Box::new(a), &plan, "TOK", "sess-1", None).await;

    // 虚拟时钟会推进到 `CODEC_OFFER_TIMEOUT`；外层给一个远大于它的上限以免误判。
    let frame = tokio::time::timeout(Duration::from_secs(60), peer_reader.next())
        .await
        .expect("协商超时后应继续会话并发出 CodecSelect")
        .expect("流不应关闭")
        .expect("CodecSelect 应可解码");
    match frame.message {
        SessionMessage::CodecSelect { codec } => assert_eq!(codec, CodecId::Vp9),
        other => panic!("应收到 CodecSelect，实得 {other:?}"),
    }

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, ctld).await;
}

/// 显示器热插拔：会话中途列表变化时，被控端必须主动推 `DisplayList`（此前从未发送过）。
///
/// 用 `start_paused` 跳过真实的 5s 复查间隔；控制器对端在循环里应答心跳，避免
/// [`LIVENESS_TIMEOUT`] 先把会话结束掉。`FileTransfer` 模式不采集，排除画面路径的干扰。
#[tokio::test(start_paused = true)]
async fn display_hotplug_pushes_display_list_to_controller() {
    let (a, b) = tokio::io::duplex(64 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let screen = Arc::new(ShiftingScreen {
        calls: AtomicUsize::new(0),
        old: vec![DisplayInfo {
            id: 0,
            width: 1920,
            height: 1080,
            name: "内置".into(),
            primary: true,
        }],
        new: vec![
            DisplayInfo {
                id: 0,
                width: 1920,
                height: 1080,
                name: "内置".into(),
                primary: false,
            },
            DisplayInfo {
                id: 1,
                width: 2560,
                height: 1440,
                name: "外接".into(),
                primary: true,
            },
        ],
        stable_calls: 1,
    });
    let cancel = CancellationToken::new();
    let ctld = tokio::spawn(run_controlled(
        Box::new(b),
        config(pending_with("TOK"), RemoteMode::FileTransfer),
        screen,
        Arc::new(NullInputSink),
        None,
        transfer_hub().0,
        cancel.clone(),
    ));
    let (mut peer_reader, mut peer_writer) =
        controller_peer_handshake(Box::new(a), &plan, "TOK", "sess-1").await;

    // 会话开始时的 `HelloAck` 已带旧列表；这里等中途那条 `DisplayList`。
    let displays = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match peer_reader.next().await {
                Some(Ok(frame)) => match frame.message {
                    SessionMessage::Heartbeat { .. } => {
                        peer_writer
                            .send(SessionFrame::control(SessionMessage::HeartbeatAck {
                                t2_us: 1,
                                t3_us: 2,
                            }))
                            .await
                            .expect("回应心跳");
                    }
                    SessionMessage::DisplayList(list) => return list,
                    _ => {}
                },
                other => panic!("会话意外结束: {other:?}"),
            }
        }
    })
    .await
    .expect("5s 复查后应主动推送 DisplayList");

    assert_eq!(
        displays
            .iter()
            .map(|d| (d.id, d.width, d.height))
            .collect::<Vec<_>>(),
        vec![(0, 1920, 1080), (1, 2560, 1440)],
        "DisplayList 必须是新列表（含新插入的显示器）"
    );

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, ctld).await;
}

/// 被控端侧心跳存活检测：控制器只读帧、**从不回 `HeartbeatAck`** 时，被控端必须在
/// [`LIVENESS_TIMEOUT`] 附近以 `deliberate: false` 结束（与控制器侧对称）。
///
/// 中继停转发但 TCP 不断时，被控端同样收不到任何错误；没有这道判据，采集/编码会继续
/// 空转、UI 仍显示在线。用 `start_paused` 跳过真实的 4s 等待。
#[tokio::test(start_paused = true)]
async fn heartbeat_timeout_ends_controlled_session_as_link_failure() {
    let (a, b) = tokio::io::duplex(64 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let (input, _input_rx) = RecordingInput::with_notify();
    let cancel = CancellationToken::new();
    let ctld = tokio::spawn(run_controlled(
        Box::new(b),
        config(pending_with("TOK"), RemoteMode::Control),
        Arc::new(EmptyScreenSource),
        input,
        None,
        transfer_hub().0,
        cancel.clone(),
    ));
    let (mut peer_reader, peer_writer) =
        controller_peer_handshake(Box::new(a), &plan, "TOK", "sess-1").await;

    // 控制器只排空、**从不回 HeartbeatAck**。writer 必须攥在手里：drop 掉会让被控端读到
    // EOF，会话将以「对端已关闭连接」提前结束，测到的就不是超时判据了。
    let peer = tokio::spawn(async move {
        let _keep_writer = peer_writer;
        while let Some(Ok(_frame)) = peer_reader.next().await {}
    });

    let end = tokio::time::timeout(LIVENESS_TIMEOUT + Duration::from_secs(3), ctld)
        .await
        .expect("心跳超时后应结束会话，而不是永久冻结")
        .expect("任务不应 panic")
        .expect("心跳超时属于正常收尾（不是 IO 错误）");
    assert_eq!(end.reason, "对端心跳超时（链路可能已中断）");
    assert!(
        !end.deliberate,
        "心跳超时是链路故障，deliberate 必须为 false"
    );
    peer.abort();
}

/// 作为「控制器」完成握手：写 `Hello`、读 `HelloAck`、装上加密，返回读写半边。
async fn controller_peer_handshake(
    stream: BoxDuplex,
    plan: &ControllerHandshake,
    token: &str,
    session_id: &str,
) -> (PeerRead, PeerWrite) {
    controller_peer_handshake_with(stream, plan, token, session_id, Some((false, true))).await
}

/// 同 [`controller_peer_handshake`]，但可控制是否发送 `CodecOffer`
/// （`None` 用于验证「对端不发 offer」的超时回退路径）。
async fn controller_peer_handshake_with(
    stream: BoxDuplex,
    plan: &ControllerHandshake,
    token: &str,
    session_id: &str,
    offer: Option<(bool, bool)>,
) -> (PeerRead, PeerWrite) {
    // 被测被控端引擎现在走 ChunkStream：对端替身需同层对讲（读写首帧均为原始会话帧）。
    let stream = crate::chunk_stream::wrap_test_peer_controller(stream);
    let (read_half, write_half) = tokio::io::split(stream);
    let mut reader = FramedRead::new(read_half, SessionCodec::new());
    let mut writer = FramedWrite::new(write_half, SessionCodec::new());

    // 会话循环先等 `Hello`（模拟建立阶段的流水线写出）。
    writer
        .get_mut()
        .write_all(&plan.hello_frame)
        .await
        .expect("写 Hello 应成功");
    writer.get_mut().flush().await.expect("flush Hello 应成功");

    let ack = reader
        .next()
        .await
        .expect("应有 HelloAck")
        .expect("HelloAck 可解码");
    let responder_pub = match ack.message {
        SessionMessage::HelloAck { x25519_pub, .. } => x25519_pub,
        other => panic!("期望 HelloAck，实得 {other:?}"),
    };
    let initiator_pub = plan.keypair.public_bytes();
    let responder_arr: [u8; 32] = responder_pub
        .as_slice()
        .try_into()
        .expect("公钥应为 32 字节");
    let shared = plan
        .keypair
        .diffie_hellman(&responder_pub)
        .expect("ECDH 应成功");
    // 本端扮演控制器（发起方）：`initiator=true`。
    let keys = derive_session_keys(
        token,
        &shared,
        session_id,
        &initiator_pub,
        &responder_arr,
        true,
    );
    reader
        .decoder_mut()
        .set_cipher(Cipher::new(keys.recv).expect("密钥长度合法"));
    writer
        .encoder_mut()
        .set_cipher(Cipher::new(keys.send).expect("密钥长度合法"));
    // 真实控制器在握手后立刻发 `CodecOffer`；协商窗口有超时，但测试不该为此等满 5s。
    // 默认声明「只支持 VP9 / H.264」，需要测 H.265 的用例另行构造 offer。
    if let Some((h264, vp9)) = offer {
        writer
            .send(SessionFrame::control(SessionMessage::CodecOffer {
                h264,
                vp9,
                h265: false,
                h265_444: false,
                want_444: false,
            }))
            .await
            .expect("发送 CodecOffer 应成功");
    }
    (reader, writer)
}

/// 协议版本不匹配必须**明文干净拒绝**，而不是 bincode 解码失败导致的硬断链。
///
/// 锁的不变量（见 `SESSION_PROTO_VERSION` 的文档与计划「硬约束 1」）：被控端要能先解出
/// `Hello`、读到 `proto_version`、回一个 `HelloAck { accepted: false, reason }`。这条路径成立
/// 的前提是 `Hello`/`HelloAck` 的字节形状**逐字节不变**（由 `session::tests` 的两条机械锁守着）
/// ——改坏它们，混合版本就会退化成「连接被莫名断开」。
///
/// 这里手工造一个 `proto_version` 不匹配的 `Hello` 喂给被控端：版本校验在鉴权**之前**，故
/// `hmac` 填垃圾也无妨（校验根本走不到那一步）。
#[tokio::test]
async fn mismatched_proto_version_is_rejected_cleanly() {
    // 两个方向都要拒绝：v4（上一版）与 v6（未来版本）。v4↔v5 正是本次抬版本后真实会遇到的
    // 混合部署场景——两端都必须在握手阶段干净拒绝，而不是等 bincode 解码新变体时炸掉。
    assert_proto_version_rejected(SESSION_PROTO_VERSION.wrapping_sub(1)).await;
    assert_proto_version_rejected(SESSION_PROTO_VERSION.wrapping_add(1)).await;
}

/// 用给定的 `proto_version` 造 `Hello`，断言被控端回明文 `HelloAck{accepted:false}` 并以握手错误收场。
async fn assert_proto_version_rejected(version: u16) {
    let (a, b) = tokio::io::duplex(64 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let bad_hello = SessionMessage::Hello {
        session_id: "sess-1".to_owned(),
        proto_version: version,
        controller_name: "111111111".to_owned(),
        nonce: plan.nonce.clone(),
        hmac: vec![0u8; 32],
        x25519_pub: plan.keypair.public_bytes().to_vec(),
    };

    let (input, _input_rx) = RecordingInput::with_notify();
    let cancel = CancellationToken::new();
    let ctld = tokio::spawn(run_controlled(
        Box::new(b),
        config(pending_with("TOK"), RemoteMode::Control),
        Arc::new(EmptyScreenSource),
        input,
        None,
        transfer_hub().0,
        cancel.clone(),
    ));

    // 手工写 Hello（明文），随后读回明文 HelloAck。
    let (read_half, write_half) = tokio::io::split(Box::new(a));
    let mut reader = FramedRead::new(read_half, SessionCodec::new());
    let mut writer = FramedWrite::new(write_half, SessionCodec::new());
    let mut codec = SessionCodec::new();
    let hello_bytes = codec
        .encode_frame_bytes(&SessionFrame::control(bad_hello))
        .expect("编码 Hello");
    writer
        .get_mut()
        .write_all(&hello_bytes)
        .await
        .expect("写 Hello");
    writer.get_mut().flush().await.expect("flush Hello");

    // 关键断言①：对端回的是一个**明文可解**的 HelloAck（干净拒绝），不是解码失败。
    let ack = tokio::time::timeout(WAIT, reader.next())
        .await
        .expect("应收到 HelloAck（干净拒绝）")
        .expect("HelloAck 必须能明文解码")
        .expect("HelloAck 解码不应出错");
    match ack.message {
        SessionMessage::HelloAck {
            accepted, reason, ..
        } => {
            assert!(!accepted, "版本不匹配必须拒绝");
            let reason = reason.unwrap_or_default();
            assert!(
                reason.contains("proto"),
                "拒绝原因应点名版本，实得 {reason}"
            );
        }
        other => panic!("期望 HelloAck，实得 {other:?}"),
    }

    // 关键断言②：被控端以握手错误收场（而不是 panic / IO 错误）。
    let result = tokio::time::timeout(WAIT, ctld)
        .await
        .expect("被控端应结束")
        .expect("任务不应 panic");
    assert!(
        matches!(result, Err(RemoteError::Handshake(_))),
        "应为握手错误，实得 {result:?}"
    );
}

/// 造一帧带明暗的 RGBA（内容随 `shade` 变化，用于制造「画面有变化」）。
fn shaded(display: u32, w: u32, h: u32, shade: u8) -> RawFrame {
    let mut rgba = Vec::with_capacity((w * h) as usize * 4);
    for i in 0..(w * h) as usize {
        rgba.extend_from_slice(&[shade, u8::try_from(i % 251).unwrap_or(0), 40, 255]);
    }
    RawFrame {
        display,
        width: w,
        height: h,
        rgba,
        gpu: None,
        changed: true,
        changed_permille: 1000,
    }
}

/// 一条出站消息是否为关键帧视频包。
fn is_keyframe(frame: &SessionFrame) -> bool {
    matches!(
        frame,
        SessionFrame {
            message: SessionMessage::VideoPacket { flags, .. },
            ..
        } if flags & VIDEO_FLAG_KEYFRAME != 0
    )
}

/// 轮询等待条件成立（有界；超时即断言失败）。
async fn wait_for(mut cond: impl FnMut() -> bool) {
    for _ in 0..200 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(cond(), "等待条件超时");
}

/// 取出下一个视频包（跳过 `ScreenConfig` 等非画面帧），返回 `(flags, width, height)`。
async fn next_video(out_rx: &mut mpsc::Receiver<SessionFrame>) -> (u8, u32, u32) {
    loop {
        match out_rx.recv().await {
            Some(SessionFrame {
                message:
                    SessionMessage::VideoPacket {
                        flags,
                        width,
                        height,
                        ..
                    },
                ..
            }) => return (flags, width, height),
            Some(_) => {}
            None => panic!("出站队列已关闭"),
        }
    }
}

/// **阶段 3 关键不变量**：码率/帧率变化必须**在线重配置**——不重建编码器、不插 IDR。
///
/// 锁住本阶段最容易踩的坑：把码率放进「重建键」会让 AIMD 每秒插一个关键帧，正好把阶段 2
/// 消掉的带宽尖峰引回来。几何不变时 `encode_loop` 只能走 `set_bitrate` / `set_fps`（补丁 6）。
#[tokio::test]
async fn rate_change_reconfigures_online_without_idr() {
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(4);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(encode_loop(
        job_rx,
        out_tx,
        cancel.clone(),
        Some(ENCODE_REPLY_TIMEOUT),
        SessionStatsReporter::noop(),
        CodecId::Vp9,
        vp9_encoder_factory(),
        UNCHANGED_RESEND_INTERVAL,
        // 测试：无输入活动（代次恒 0）。
        Arc::new(AtomicU64::new(0)),
        Arc::new(ScreenSendMeter::new()),
        Arc::new(EncodeBudget::new()),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
        // 升级信号：测试里默认不置位（需要时各自构造并传入）。
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU32::new(MAX_ENCODE_WIDTH)),
        Arc::new(std::sync::Mutex::new(None)),
        Arc::new(std::sync::Mutex::new(latency::LatencyWindow::new())),
        IdrTracker::new(),
        no_fallback(CodecId::Vp9),
    ));

    let hi = EncodeRates::ceiling(EncodeOptions::default());
    let lo = EncodeRates {
        bitrate_kbps: 500,
        fps: 8,
        ..hi
    };

    // 首帧：强制关键帧（建立参考链）。
    job_tx
        .send(EncodeJob {
            display: 0,
            rates: hi,
            keyframe_bitrate_kbps: hi.bitrate_kbps,
            force_keyframe: true,
            force_encode: false,
            capture_us: 0,
            capture_wait_us: None,
            capture_ts_us: 0,
            input_to_capture_us: None,
            input_to_change_us: None,
            frame: shaded(0, 64, 48, 10),
        })
        .await
        .expect("投递首帧");
    let (flags, w0, h0) = next_video(&mut out_rx).await;
    assert!(flags & VIDEO_FLAG_KEYFRAME != 0, "首帧应是关键帧");

    // 同几何、改码率与帧率、内容变化：必须是 P 帧（在线重配置，不插 IDR）。
    job_tx
        .send(EncodeJob {
            display: 0,
            rates: lo,
            keyframe_bitrate_kbps: hi.bitrate_kbps,
            force_keyframe: false,
            force_encode: false,
            capture_us: 0,
            capture_wait_us: None,
            capture_ts_us: 0,
            input_to_capture_us: None,
            input_to_change_us: None,
            frame: shaded(0, 64, 48, 40),
        })
        .await
        .expect("投递改码率帧");
    let (flags, w1, h1) = next_video(&mut out_rx).await;
    assert_eq!(
        flags & VIDEO_FLAG_KEYFRAME,
        0,
        "改码率/帧率不得插 IDR（否则闭环每秒一个关键帧）"
    );
    assert_eq!(
        flags & VIDEO_FLAG_CONFIG,
        0,
        "码率/帧率变化不是几何变化，不应带 CONFIG 标志"
    );
    assert_eq!((w1, h1), (w0, h0), "码率变化不应改变编码尺寸");

    drop(job_tx);
    let _ = tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应结束");
}

/// **阶段 3 关键不变量**：降编码分辨率（几何变化）必须**重建 + 重发 ScreenConfig + 强制 IDR**。
///
/// 与上一条相对：这是唯一允许插 IDR 的路径（AIMD 的「大幅下调」）。
#[tokio::test]
async fn resolution_change_rebuilds_and_forces_keyframe() {
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(4);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(encode_loop(
        job_rx,
        out_tx,
        cancel.clone(),
        Some(ENCODE_REPLY_TIMEOUT),
        SessionStatsReporter::noop(),
        CodecId::Vp9,
        vp9_encoder_factory(),
        UNCHANGED_RESEND_INTERVAL,
        // 测试：无输入活动（代次恒 0）。
        Arc::new(AtomicU64::new(0)),
        Arc::new(ScreenSendMeter::new()),
        Arc::new(EncodeBudget::new()),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
        // 升级信号：测试里默认不置位（需要时各自构造并传入）。
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU32::new(MAX_ENCODE_WIDTH)),
        Arc::new(std::sync::Mutex::new(None)),
        Arc::new(std::sync::Mutex::new(latency::LatencyWindow::new())),
        IdrTracker::new(),
        no_fallback(CodecId::Vp9),
    ));

    let hi = EncodeRates::ceiling(EncodeOptions::default());
    // scale 减半 → 编码尺寸减半（几何变化）。
    let half = EncodeRates { scale: 0.5, ..hi };

    job_tx
        .send(EncodeJob {
            display: 0,
            rates: hi,
            keyframe_bitrate_kbps: hi.bitrate_kbps,
            force_keyframe: true,
            force_encode: false,
            capture_us: 0,
            capture_wait_us: None,
            capture_ts_us: 0,
            input_to_capture_us: None,
            input_to_change_us: None,
            frame: shaded(0, 64, 48, 10),
        })
        .await
        .expect("投递首帧");
    let (_, w0, h0) = next_video(&mut out_rx).await;
    assert_eq!((w0, h0), (64, 48));

    job_tx
        .send(EncodeJob {
            display: 0,
            rates: half,
            keyframe_bitrate_kbps: hi.bitrate_kbps,
            force_keyframe: false,
            force_encode: false,
            capture_us: 0,
            capture_wait_us: None,
            capture_ts_us: 0,
            input_to_capture_us: None,
            input_to_change_us: None,
            frame: shaded(0, 64, 48, 40),
        })
        .await
        .expect("投递降分辨率帧");
    // 先应收到新的 `ScreenConfig`（32×24），再是关键帧。
    let (flags, w1, h1) = next_video(&mut out_rx).await;
    assert_eq!((w1, h1), (32, 24), "降分辨率应改变编码尺寸");
    assert!(
        flags & VIDEO_FLAG_KEYFRAME != 0,
        "降分辨率（几何变化）必须强制关键帧"
    );

    drop(job_tx);
    let _ = tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应结束");
}

/// 假的编码记录：每次 `encode` 压入 `(当时的编码码率, 当时的帧率, 是否关键帧)`。
type EncodeLog = Arc<std::sync::Mutex<Vec<(u32, u32, bool)>>>;

/// 假 H.264 编码器工厂：不产出真码流，只用于锁定「按协商 codec 建编码器」的接线。
#[derive(Debug, Default)]
struct FakeH264EncoderFactory {
    /// 可选记录器。`None` = 不记录（大多数用例只关心产物形状）。
    log: Option<EncodeLog>,
}

impl VideoEncoderFactory for FakeH264EncoderFactory {
    fn codec(&self) -> CodecId {
        CodecId::H264
    }

    fn create(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        Ok(Box::new(FakeH264Encoder {
            width,
            height,
            bitrate: target_bitrate_kbps,
            fps: u32::from(max_fps),
            log: self.log.clone(),
        }))
    }
}

/// 假 H.264 编码器：每帧固定吐 4 字节「码流」。
struct FakeH264Encoder {
    width: u32,
    height: u32,
    bitrate: u32,
    fps: u32,
    log: Option<EncodeLog>,
}

impl VideoEncoderApi for FakeH264Encoder {
    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }
    fn bitrate_kbps(&self) -> u32 {
        self.bitrate
    }
    fn fps(&self) -> u32 {
        self.fps
    }
    fn set_bitrate(&mut self, kbps: u32) -> RemoteResult<()> {
        self.bitrate = kbps;
        Ok(())
    }
    fn set_fps(&mut self, fps: u8) -> RemoteResult<()> {
        self.fps = u32::from(fps);
        Ok(())
    }
    fn encode(
        &mut self,
        _rgba: &[u8],
        _src_width: u32,
        _src_height: u32,
        force_keyframe: bool,
    ) -> RemoteResult<EncodedVideo> {
        if let Some(log) = &self.log {
            log.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((self.bitrate, self.fps, force_keyframe));
        }
        Ok(EncodedVideo {
            data: vec![0, 0, 0, 1, 0x42],
            keyframe: force_keyframe,
        })
    }
}

/// 假编码器工厂：首个强制关键帧调用返回空包（模拟 MFT lookahead / 跨会话复用后的
/// 首包延迟），之后正常出包并遵循 `force_keyframe`。
#[derive(Debug)]
struct EmptyFirstKeyframeFactory;
struct EmptyFirstKeyframeEncoder {
    width: u32,
    height: u32,
    emitted: bool,
}

impl VideoEncoderApi for EmptyFirstKeyframeEncoder {
    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }
    fn bitrate_kbps(&self) -> u32 {
        2000
    }
    fn fps(&self) -> u32 {
        30
    }
    fn set_bitrate(&mut self, _kbps: u32) -> RemoteResult<()> {
        Ok(())
    }
    fn set_fps(&mut self, _fps: u8) -> RemoteResult<()> {
        Ok(())
    }
    fn encode(
        &mut self,
        _rgba: &[u8],
        _src_width: u32,
        _src_height: u32,
        force_keyframe: bool,
    ) -> RemoteResult<EncodedVideo> {
        if !self.emitted {
            self.emitted = true;
            return Ok(EncodedVideo {
                data: Vec::new(),
                keyframe: false,
            });
        }
        Ok(EncodedVideo {
            data: vec![0, 0, 0, 1, 0x65],
            keyframe: force_keyframe,
        })
    }
}

impl VideoEncoderFactory for EmptyFirstKeyframeFactory {
    fn codec(&self) -> CodecId {
        CodecId::H264
    }
    fn create(
        &self,
        width: u32,
        height: u32,
        _target_bitrate_kbps: u32,
        _max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        Ok(Box::new(EmptyFirstKeyframeEncoder {
            width,
            height,
            emitted: false,
        }))
    }
}

/// **回归锁（重连画面冻结）**：强制关键帧的编码调用返回空包（MFT lookahead / 复用首包
/// 延迟）时，`pending_keyframe` 必须保留；下一帧即使作业本身不再带 `force_keyframe`，
/// 也必须继续请求 IDR 并产出真正关键帧。旧代码在空包分支提前清掉 pending，复用编码器
/// 重连后首张 IDR 永远丢失，新控制器停在 `awaiting_keyframe`，画面只剩上一场最后一帧。
#[tokio::test]
async fn empty_packet_does_not_consume_forced_keyframe() {
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(4);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(encode_loop(
        job_rx,
        out_tx,
        cancel.clone(),
        Some(ENCODE_REPLY_TIMEOUT),
        SessionStatsReporter::noop(),
        CodecId::H264,
        Arc::new(EmptyFirstKeyframeFactory),
        Duration::from_secs(3600),
        // 测试：无输入活动（代次恒 0）。
        Arc::new(AtomicU64::new(0)),
        Arc::new(ScreenSendMeter::new()),
        Arc::new(EncodeBudget::new()),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU32::new(MAX_ENCODE_WIDTH)),
        Arc::new(std::sync::Mutex::new(None)),
        Arc::new(std::sync::Mutex::new(latency::LatencyWindow::new())),
        IdrTracker::new(),
        no_fallback(CodecId::H264),
    ));
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    let job = |force_keyframe: bool| EncodeJob {
        display: 0,
        rates,
        keyframe_bitrate_kbps: rates.bitrate_kbps,
        force_keyframe,
        force_encode: false,
        capture_us: 0,
        capture_wait_us: None,
        capture_ts_us: 0,
        input_to_capture_us: None,
        input_to_change_us: None,
        frame: shaded(0, 64, 48, 1),
    };

    job_tx.send(job(true)).await.expect("投递首帧强制关键帧");
    assert!(
        matches!(
            out_rx.recv().await,
            Some(SessionFrame {
                message: SessionMessage::ScreenConfig { .. },
                ..
            })
        ),
        "首帧前应先下发 ScreenConfig"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), out_rx.recv())
            .await
            .is_err(),
        "空包不应产出 VideoPacket"
    );

    // 第二帧作业不再带 force_keyframe，且与上一帧像素相同；pending_keyframe 必须
    // 让编码循环跳过静止/去重闸门并继续产出关键帧。
    job_tx.send(job(false)).await.expect("投递第二帧");
    let (flags, ..) = next_video(&mut out_rx).await;
    assert!(
        flags & VIDEO_FLAG_KEYFRAME != 0,
        "空包之后必须保留未兑现的强制关键帧请求并最终产出 IDR"
    );

    drop(job_tx);
    let _ = tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应结束");
}

/// **回归锁**：编码器在强制关键帧请求上产出了**非空但非关键帧**的包（首次连接时
/// 复用编码器 / 异步适配器可能如此）时，`pending_keyframe` 必须保留到真正产出 IDR。
/// 否则控制器停在 `awaiting_keyframe` 丢弃后续 P 帧，画面冻结在上一帧而输入仍工作。
#[expect(
    clippy::too_many_lines,
    reason = "完整编码任务回归场景，拆开反而要把同一组通道/工厂反复传参"
)]
#[tokio::test]
async fn non_key_packet_does_not_consume_forced_keyframe() {
    use std::sync::atomic::AtomicU32;

    struct NonKeyFirstFactory {
        calls: Arc<AtomicU32>,
    }
    impl std::fmt::Debug for NonKeyFirstFactory {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("NonKeyFirstFactory")
        }
    }
    struct NonKeyFirstEncoder {
        width: u32,
        height: u32,
        calls: Arc<AtomicU32>,
    }
    impl VideoEncoderFactory for NonKeyFirstFactory {
        fn codec(&self) -> CodecId {
            CodecId::H264
        }
        fn create(
            &self,
            width: u32,
            height: u32,
            _target_bitrate_kbps: u32,
            _max_fps: u8,
        ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
            Ok(Box::new(NonKeyFirstEncoder {
                width,
                height,
                calls: Arc::clone(&self.calls),
            }))
        }
    }
    impl VideoEncoderApi for NonKeyFirstEncoder {
        fn dimensions(&self) -> (u32, u32) {
            (self.width, self.height)
        }
        fn bitrate_kbps(&self) -> u32 {
            2000
        }
        fn fps(&self) -> u32 {
            30
        }
        fn set_bitrate(&mut self, _kbps: u32) -> RemoteResult<()> {
            Ok(())
        }
        fn set_fps(&mut self, _fps: u8) -> RemoteResult<()> {
            Ok(())
        }
        fn encode(
            &mut self,
            _rgba: &[u8],
            _src_width: u32,
            _src_height: u32,
            force_keyframe: bool,
        ) -> RemoteResult<EncodedVideo> {
            // 第一次调用无视 force_keyframe，先吐一张非关键帧（模拟复用/异步首包）。
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(EncodedVideo {
                data: vec![0, 0, 0, 1, 0x41],
                keyframe: call > 0 && force_keyframe,
            })
        }
    }

    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(4);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(encode_loop(
        job_rx,
        out_tx,
        cancel.clone(),
        Some(ENCODE_REPLY_TIMEOUT),
        SessionStatsReporter::noop(),
        CodecId::H264,
        Arc::new(NonKeyFirstFactory {
            calls: Arc::new(AtomicU32::new(0)),
        }),
        Duration::from_secs(3600),
        Arc::new(AtomicU64::new(0)),
        Arc::new(ScreenSendMeter::new()),
        Arc::new(EncodeBudget::new()),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU32::new(MAX_ENCODE_WIDTH)),
        Arc::new(std::sync::Mutex::new(None)),
        Arc::new(std::sync::Mutex::new(latency::LatencyWindow::new())),
        IdrTracker::new(),
        no_fallback(CodecId::H264),
    ));
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    let job = |force_keyframe: bool| EncodeJob {
        display: 0,
        rates,
        keyframe_bitrate_kbps: rates.bitrate_kbps,
        force_keyframe,
        force_encode: false,
        capture_us: 0,
        capture_wait_us: None,
        capture_ts_us: 0,
        input_to_capture_us: None,
        input_to_change_us: None,
        frame: shaded(0, 64, 48, 1),
    };

    job_tx.send(job(true)).await.expect("投递首帧");
    let (flags, ..) = next_video(&mut out_rx).await;
    assert_eq!(
        flags & VIDEO_FLAG_KEYFRAME,
        0,
        "第一次编码器未按请求出关键帧（模拟器行为）"
    );

    // 第二帧作业不再带 force_keyframe 且像素相同：pending_keyframe 必须让它继续强制
    // 关键帧，直到编码器真正交出 IDR。
    job_tx.send(job(false)).await.expect("投递第二帧");
    let (flags, ..) = next_video(&mut out_rx).await;
    assert!(
        flags & VIDEO_FLAG_KEYFRAME != 0,
        "未兑现的强制关键帧请求必须保留到真正产出 IDR"
    );

    drop(job_tx);
    let _ = tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应结束");
}

/// **关键帧码率不随内容上限收紧**（回归锁）。
///
/// 被控端在 UI 档会把 P 帧的生效码率压到 1.2 Mbps；关键帧必须改用作业携带的 AIMD
/// 码率（这里 6 Mbps），否则 1080p 的 IDR 只有几 KB，整屏文本糊掉且静态画面不会自愈。
/// 编码器的**创建**码率也必须是关键帧码率：MFT 的峰值与 VBV 只在创建时设定。
#[tokio::test]
async fn encode_loop_uses_keyframe_bitrate_for_idr() {
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(4);
    let cancel = CancellationToken::new();
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let factory = FakeH264EncoderFactory {
        log: Some(Arc::clone(&log)),
    };
    let task = tokio::spawn(encode_loop(
        job_rx,
        out_tx,
        cancel.clone(),
        Some(ENCODE_REPLY_TIMEOUT),
        SessionStatsReporter::noop(),
        CodecId::H264,
        Arc::new(factory),
        UNCHANGED_RESEND_INTERVAL,
        // 测试：无输入活动（代次恒 0）。
        Arc::new(AtomicU64::new(0)),
        Arc::new(ScreenSendMeter::new()),
        Arc::new(EncodeBudget::new()),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
        // 升级信号：测试里默认不置位（需要时各自构造并传入）。
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU32::new(MAX_ENCODE_WIDTH)),
        Arc::new(std::sync::Mutex::new(None)),
        Arc::new(std::sync::Mutex::new(latency::LatencyWindow::new())),
        IdrTracker::new(),
        no_fallback(CodecId::H264),
    ));
    // 内容上限把 P 帧压到 1.2 Mbps；关键帧仍应按 6 Mbps 编码。
    let capped = EncodeRates {
        bitrate_kbps: 1200,
        fps: 30,
        scale: 1.0,
    };
    let job = |force_keyframe: bool, salt: u8| EncodeJob {
        display: 0,
        rates: capped,
        keyframe_bitrate_kbps: 6000,
        force_keyframe,
        force_encode: false,
        capture_us: 0,
        capture_wait_us: None,
        capture_ts_us: 0,
        input_to_capture_us: None,
        input_to_change_us: None,
        frame: shaded(0, 64, 48, salt),
    };

    job_tx.send(job(true, 10)).await.expect("投递关键帧");
    let (flags, _, _) = next_video(&mut out_rx).await;
    assert!(flags & VIDEO_FLAG_KEYFRAME != 0);
    job_tx.send(job(false, 40)).await.expect("投递 P 帧");
    let (flags, _, _) = next_video(&mut out_rx).await;
    assert_eq!(flags & VIDEO_FLAG_KEYFRAME, 0);

    // 守卫的作用域必须结束在后面的 `await` 之前（clippy::await_holding_lock）。
    {
        let recorded = log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            recorded
                .first()
                .map(|&(bitrate, _, keyframe)| (bitrate, keyframe)),
            Some((6000, true)),
            "关键帧必须用 AIMD 码率编码（不是内容上限的 1200）"
        );
        assert_eq!(
            recorded
                .get(1)
                .map(|&(bitrate, _, keyframe)| (bitrate, keyframe)),
            Some((1200, false)),
            "P 帧仍用内容上限收紧后的生效码率"
        );
    }

    drop(job_tx);
    let _ = tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应结束");
}

/// **协商不变量**：编码任务必须用协商选定的 codec 工厂，并在 `ScreenConfig` /
/// `VideoPacket` 里填**实际** codec（不是写死 VP9）。
#[tokio::test]
async fn encode_loop_uses_selected_codec_in_config_and_packets() {
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(4);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(encode_loop(
        job_rx,
        out_tx,
        cancel.clone(),
        Some(ENCODE_REPLY_TIMEOUT),
        SessionStatsReporter::noop(),
        CodecId::H264,
        Arc::new(FakeH264EncoderFactory::default()),
        UNCHANGED_RESEND_INTERVAL,
        // 测试：无输入活动（代次恒 0）。
        Arc::new(AtomicU64::new(0)),
        Arc::new(ScreenSendMeter::new()),
        Arc::new(EncodeBudget::new()),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
        // 升级信号：测试里默认不置位（需要时各自构造并传入）。
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU32::new(MAX_ENCODE_WIDTH)),
        Arc::new(std::sync::Mutex::new(None)),
        Arc::new(std::sync::Mutex::new(latency::LatencyWindow::new())),
        IdrTracker::new(),
        no_fallback(CodecId::H264),
    ));

    job_tx
        .send(EncodeJob {
            display: 0,
            rates: EncodeRates::ceiling(EncodeOptions::default()),
            keyframe_bitrate_kbps: EncodeOptions::default().target_bitrate_kbps,
            force_keyframe: true,
            force_encode: false,
            capture_us: 0,
            capture_wait_us: None,
            capture_ts_us: 0,
            input_to_capture_us: None,
            input_to_change_us: None,
            frame: shaded(0, 64, 48, 10),
        })
        .await
        .expect("投递首帧");

    // 首帧前必须先声明 `ScreenConfig`，且 codec 是协商选定的 H.264。
    match out_rx.recv().await {
        Some(SessionFrame {
            message: SessionMessage::ScreenConfig { codec, .. },
            ..
        }) => assert_eq!(codec, CodecId::H264, "ScreenConfig 必须填实际 codec"),
        _ => panic!("首个出站帧应为 ScreenConfig"),
    }
    match out_rx.recv().await {
        Some(SessionFrame {
            message: SessionMessage::VideoPacket { codec, flags, .. },
            ..
        }) => {
            assert_eq!(codec, CodecId::H264, "VideoPacket 必须填实际 codec");
            assert!(flags & VIDEO_FLAG_KEYFRAME != 0, "首帧应为关键帧");
        }
        _ => panic!("第二个出站帧应为关键帧"),
    }

    drop(job_tx);
    let _ = tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应结束");
}

/// 运行时回退（**仅编码器创建失败**）：H.265 创建失败必须按 `CodecSelect{H264}`（画面车道）
/// → `ScreenConfig{H264}` → 关键帧包的顺序落到 H.264，且同尺寸下 `ScreenConfig` 也要重发。
#[tokio::test]
async fn h265_create_failure_falls_back_to_h264_with_screen_lane_order() {
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(16);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(4);
    let cancel = CancellationToken::new();
    let codec_state = Arc::new(AtomicU8::new(codec_to_u8(CodecId::H265)));
    let h264: Arc<dyn VideoEncoderFactory> = FakeCodecFactory::ok(CodecId::H264);
    let fallback = EncodeFallback {
        h264: Some(Arc::clone(&h264)),
        vp9: FakeCodecFactory::ok(CodecId::Vp9),
        vp9_attempted: false,
        codec_state: Arc::clone(&codec_state),
    };
    let task = spawn_encode(
        CodecId::H265,
        FakeCodecFactory::failing(CodecId::H265),
        fallback,
        out_tx,
        job_rx,
        cancel.clone(),
    );

    job_tx
        .send(encode_job(shaded(0, 64, 48, 10), true))
        .await
        .expect("投递首帧");

    // 创建失败发生在 `ScreenConfig{H265}` 之后（它先于编码器创建发出）。
    match out_rx.recv().await {
        Some(SessionFrame {
            lane: Lane::Screen,
            message: SessionMessage::ScreenConfig { codec, .. },
        }) => assert_eq!(codec, CodecId::H265),
        other => panic!("首个出站应为 ScreenConfig{{H265}}，实得 {other:?}"),
    }
    // 回退通告必须走**画面车道**，排在旧 codec 的 ScreenConfig 之后、新 codec 的之前。
    match out_rx.recv().await {
        Some(SessionFrame {
            lane: Lane::Screen,
            message: SessionMessage::CodecSelect { codec },
        }) => assert_eq!(codec, CodecId::H264),
        other => panic!("第二个出站应为 Screen 车道的 CodecSelect{{H264}}，实得 {other:?}"),
    }
    assert_eq!(
        codec_from_u8(codec_state.load(Ordering::Relaxed)),
        CodecId::H264,
        "回退后主循环必须能观察到新 codec"
    );

    // 第二帧：尺寸不变、只是 codec 变了 —— `ScreenConfig` 仍必须重发，且首帧是关键帧。
    job_tx
        .send(encode_job(shaded(0, 64, 48, 20), false))
        .await
        .expect("投递第二帧");
    match out_rx.recv().await {
        Some(SessionFrame {
            message:
                SessionMessage::ScreenConfig {
                    codec,
                    width,
                    height,
                    ..
                },
            ..
        }) => {
            assert_eq!(
                codec,
                CodecId::H264,
                "同尺寸换 codec 也必须重发 ScreenConfig"
            );
            assert_eq!((width, height), (64, 48));
        }
        other => panic!("codec 变化必须重发 ScreenConfig，实得 {other:?}"),
    }
    match out_rx.recv().await {
        Some(SessionFrame {
            message: SessionMessage::VideoPacket { codec, flags, .. },
            ..
        }) => {
            assert_eq!(codec, CodecId::H264);
            assert!(flags & VIDEO_FLAG_KEYFRAME != 0, "回退后的首帧必须是关键帧");
        }
        other => panic!("回退后应产出 H.264 关键帧，实得 {other:?}"),
    }

    drop(job_tx);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应结束")
        .expect("编码任务不应 panic");
}

/// 先成功、后在**几何重建**时创建失败：回退 `CodecSelect` 必须排在旧 codec 的最后一帧之后。
#[tokio::test]
async fn geometry_rebuild_failure_emits_fallback_after_last_old_codec_packet() {
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(16);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(4);
    let cancel = CancellationToken::new();
    let codec_state = Arc::new(AtomicU8::new(codec_to_u8(CodecId::H265)));
    let (h265, h265_fail) = FakeCodecFactory::switchable(CodecId::H265);
    let h264: Arc<dyn VideoEncoderFactory> = FakeCodecFactory::ok(CodecId::H264);
    let fallback = EncodeFallback {
        h264: Some(h264),
        vp9: FakeCodecFactory::ok(CodecId::Vp9),
        vp9_attempted: false,
        codec_state: Arc::clone(&codec_state),
    };
    let task = spawn_encode(
        CodecId::H265,
        h265 as Arc<dyn VideoEncoderFactory>,
        fallback,
        out_tx,
        job_rx,
        cancel.clone(),
    );

    job_tx
        .send(encode_job(shaded(0, 64, 48, 10), true))
        .await
        .expect("投递首帧");
    match out_rx.recv().await {
        Some(SessionFrame {
            message: SessionMessage::ScreenConfig { codec, .. },
            ..
        }) => assert_eq!(codec, CodecId::H265),
        other => panic!("首个出站应为 ScreenConfig{{H265}}，实得 {other:?}"),
    }
    match out_rx.recv().await {
        Some(SessionFrame {
            message: SessionMessage::VideoPacket { codec, .. },
            ..
        }) => assert_eq!(codec, CodecId::H265),
        other => panic!("第二个出站应为 H.265 视频包，实得 {other:?}"),
    }

    // 让下一次创建失败，并用不同尺寸触发几何重建。
    h265_fail.store(true, Ordering::Relaxed);
    job_tx
        .send(encode_job(shaded(0, 128, 96, 30), false))
        .await
        .expect("投递几何变化帧");
    // 几何重建会先发新尺寸的 `ScreenConfig`（仍是旧 codec），随后创建失败才回退。
    match out_rx.recv().await {
        Some(SessionFrame {
            message:
                SessionMessage::ScreenConfig {
                    codec,
                    width,
                    height,
                    ..
                },
            ..
        }) => {
            assert_eq!(codec, CodecId::H265, "几何重建先按旧 codec 通告新尺寸");
            assert_eq!((width, height), (128, 96));
        }
        other => panic!("几何变化应先重发 ScreenConfig，实得 {other:?}"),
    }
    match out_rx.recv().await {
        Some(SessionFrame {
            lane: Lane::Screen,
            message: SessionMessage::CodecSelect { codec },
        }) => assert_eq!(codec, CodecId::H264),
        other => panic!("几何重建失败后应回退 CodecSelect{{H264}}，实得 {other:?}"),
    }

    drop(job_tx);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应结束")
        .expect("编码任务不应 panic");
}

/// 两个硬件工厂都创建失败 → 只发一次 `CodecSelect{Vp9}`，之后跳过来不及切换的 GPU 帧，
/// 并用 VP9 编出 CPU 帧。
#[expect(
    clippy::too_many_lines,
    reason = "一条完整回退链的出站顺序断言，拆开反而要把同一组工厂/任务反复传参"
)]
#[tokio::test]
async fn both_hardware_factories_failing_fall_back_to_vp9_and_skip_gpu_frames() {
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(16);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(4);
    let cancel = CancellationToken::new();
    let codec_state = Arc::new(AtomicU8::new(codec_to_u8(CodecId::H265)));
    let vp9: Arc<dyn VideoEncoderFactory> = FakeCodecFactory::ok(CodecId::Vp9);
    let fallback = EncodeFallback {
        h264: Some(FakeCodecFactory::failing(CodecId::H264)),
        vp9: Arc::clone(&vp9),
        vp9_attempted: false,
        codec_state: Arc::clone(&codec_state),
    };
    let task = spawn_encode(
        CodecId::H265,
        FakeCodecFactory::failing(CodecId::H265),
        fallback,
        out_tx,
        job_rx,
        cancel.clone(),
    );

    // 第 1 帧：H.265 失败 → H.264。
    job_tx
        .send(encode_job(shaded(0, 64, 48, 10), true))
        .await
        .expect("投递首帧");
    assert!(matches!(
        out_rx.recv().await,
        Some(SessionFrame {
            message: SessionMessage::ScreenConfig {
                codec: CodecId::H265,
                ..
            },
            ..
        })
    ));
    assert!(matches!(
        out_rx.recv().await,
        Some(SessionFrame {
            message: SessionMessage::CodecSelect {
                codec: CodecId::H264
            },
            ..
        })
    ));

    // 第 2 帧：H.264 也失败 → VP9。
    job_tx
        .send(encode_job(shaded(0, 64, 48, 20), false))
        .await
        .expect("投递第二帧");
    assert!(matches!(
        out_rx.recv().await,
        Some(SessionFrame {
            message: SessionMessage::ScreenConfig {
                codec: CodecId::H264,
                ..
            },
            ..
        })
    ));
    assert!(matches!(
        out_rx.recv().await,
        Some(SessionFrame {
            message: SessionMessage::CodecSelect {
                codec: CodecId::Vp9
            },
            ..
        })
    ));
    assert_eq!(
        codec_from_u8(codec_state.load(Ordering::Relaxed)),
        CodecId::Vp9
    );

    // 主循环还没来得及把采集切回 CPU：GPU 帧必须被跳过（VP9 吃不了纹理）。
    job_tx
        .send(encode_job(
            RawFrame {
                display: 0,
                width: 64,
                height: 48,
                rgba: Vec::new(),
                gpu: Some(Arc::new(DummyGpuFrame)),
                changed: true,
                changed_permille: 1000,
            },
            false,
        ))
        .await
        .expect("投递 GPU 帧");
    wait_for(|| job_tx.capacity() == 4).await;
    assert!(
        out_rx.try_recv().is_err(),
        "VP9 回退后 GPU 帧必须被跳过，不能喂给软件编码器"
    );

    // CPU 帧照常编码：重发 ScreenConfig{Vp9}，并立即出关键帧。
    job_tx
        .send(encode_job(shaded(0, 64, 48, 40), false))
        .await
        .expect("投递 CPU 帧");
    assert!(matches!(
        out_rx.recv().await,
        Some(SessionFrame {
            message: SessionMessage::ScreenConfig {
                codec: CodecId::Vp9,
                ..
            },
            ..
        })
    ));
    match out_rx.recv().await {
        Some(SessionFrame {
            message: SessionMessage::VideoPacket { codec, flags, .. },
            ..
        }) => {
            assert_eq!(codec, CodecId::Vp9);
            assert!(flags & VIDEO_FLAG_KEYFRAME != 0, "回退后的首帧必须是关键帧");
        }
        other => panic!("应产出 VP9 关键帧，实得 {other:?}"),
    }

    drop(job_tx);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应结束")
        .expect("编码任务不应 panic");
}

/// VP9 创建也失败：没有下一级，不循环、不重复发 `CodecSelect`。
#[tokio::test]
async fn vp9_creation_failure_does_not_loop_or_resend_codec_select() {
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(16);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(4);
    let cancel = CancellationToken::new();
    let codec_state = Arc::new(AtomicU8::new(codec_to_u8(CodecId::H265)));
    let fallback = EncodeFallback {
        h264: Some(FakeCodecFactory::failing(CodecId::H264)),
        vp9: FakeCodecFactory::failing(CodecId::Vp9),
        vp9_attempted: false,
        codec_state: Arc::clone(&codec_state),
    };
    let task = spawn_encode(
        CodecId::H265,
        FakeCodecFactory::failing(CodecId::H265),
        fallback,
        out_tx,
        job_rx,
        cancel.clone(),
    );

    // H.265 → H.264
    job_tx
        .send(encode_job(shaded(0, 64, 48, 10), true))
        .await
        .expect("投递首帧");
    assert!(matches!(
        out_rx.recv().await,
        Some(SessionFrame {
            message: SessionMessage::ScreenConfig {
                codec: CodecId::H265,
                ..
            },
            ..
        })
    ));
    assert!(matches!(
        out_rx.recv().await,
        Some(SessionFrame {
            message: SessionMessage::CodecSelect {
                codec: CodecId::H264
            },
            ..
        })
    ));

    // H.264 → VP9（VP9 也建不出来）
    job_tx
        .send(encode_job(shaded(0, 64, 48, 20), false))
        .await
        .expect("投递第二帧");
    assert!(matches!(
        out_rx.recv().await,
        Some(SessionFrame {
            message: SessionMessage::ScreenConfig {
                codec: CodecId::H264,
                ..
            },
            ..
        })
    ));
    assert!(matches!(
        out_rx.recv().await,
        Some(SessionFrame {
            message: SessionMessage::CodecSelect {
                codec: CodecId::Vp9
            },
            ..
        })
    ));

    // 投第三帧：codec 已经切到 VP9，会重发 `ScreenConfig{Vp9}`，随后 VP9 创建也失败。
    // 没有下一级了，只会「跳过本帧」，绝不循环并重发 `CodecSelect`。
    job_tx
        .send(encode_job(shaded(0, 64, 48, 30), true))
        .await
        .expect("投递第三帧");
    assert!(matches!(
        out_rx.recv().await,
        Some(SessionFrame {
            message: SessionMessage::ScreenConfig {
                codec: CodecId::Vp9,
                ..
            },
            ..
        })
    ));
    wait_for(|| job_tx.capacity() == 4).await;
    assert!(
        out_rx.try_recv().is_err(),
        "VP9 创建失败后不得再产出任何帧（更不能重复 CodecSelect）"
    );
    assert_eq!(
        codec_from_u8(codec_state.load(Ordering::Relaxed)),
        CodecId::Vp9
    );

    drop(job_tx);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应结束")
        .expect("编码任务不应 panic");
}

/// 被背压跳过的那一帧若曾要求关键帧，请求**不能蒸发**：下一帧必须补上 IDR。
///
/// 少了这条，控制器进入 `awaiting_keyframe` 后只请求一次 IDR，若那一帧恰好因出站队列满被跳过，
/// 就要一直等到 `KEYFRAME_INTERVAL` 的周期性兜底（数百帧）才恢复——用户看到画面卡住十几秒。
///
/// 构造是**确定性**的：出站队列容量 2，用 `Receiver::len()` / `Sender::capacity()` 作同步点
/// ——编码任务从取到任务到下一次 `await` 之间的判断全是同步的（尺寸计算、去重、容量检查），
/// 故这两个读数足以确定它的状态，不靠 sleep 猜时长。
#[tokio::test]
async fn skipped_forced_keyframe_is_retried_on_next_frame() {
    const JOB_CAP: usize = 4;
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(2);
    // 供测试自己往出站队列里塞占位帧（模拟背压），故先克隆一份。
    let filler = out_tx.clone();
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(JOB_CAP);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(encode_loop(
        job_rx,
        out_tx,
        cancel.clone(),
        Some(ENCODE_REPLY_TIMEOUT),
        SessionStatsReporter::noop(),
        CodecId::Vp9,
        vp9_encoder_factory(),
        UNCHANGED_RESEND_INTERVAL,
        // 测试：无输入活动（代次恒 0）。
        Arc::new(AtomicU64::new(0)),
        Arc::new(ScreenSendMeter::new()),
        Arc::new(EncodeBudget::new()),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
        // 升级信号：测试里默认不置位（需要时各自构造并传入）。
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU32::new(MAX_ENCODE_WIDTH)),
        Arc::new(std::sync::Mutex::new(None)),
        Arc::new(std::sync::Mutex::new(latency::LatencyWindow::new())),
        IdrTracker::new(),
        no_fallback(CodecId::Vp9),
    ));
    let opts = EncodeRates::ceiling(EncodeOptions::default());
    let job = |frame: RawFrame, force: bool| EncodeJob {
        display: 0,
        rates: opts,
        keyframe_bitrate_kbps: opts.bitrate_kbps,
        force_keyframe: force,
        force_encode: false,
        capture_us: 0,
        capture_wait_us: None,
        capture_ts_us: 0,
        input_to_capture_us: None,
        input_to_change_us: None,
        frame,
    };
    let placeholder = || SessionFrame::control(SessionMessage::Heartbeat { t1_us: 0 });

    // 首帧：先下发 `ScreenConfig`，随后是关键帧。
    job_tx
        .send(job(shaded(0, 64, 48, 10), true))
        .await
        .expect("投递首帧");
    assert!(
        matches!(
            out_rx.recv().await,
            Some(SessionFrame {
                message: SessionMessage::ScreenConfig { .. },
                ..
            })
        ),
        "首帧前应先下发 ScreenConfig"
    );
    let first = out_rx.recv().await.expect("应收到首帧");
    assert!(is_keyframe(&first), "首帧应是关键帧");

    // 用占位帧把出站队列塞满（容量 2）。
    filler.send(placeholder()).await.expect("占位 1");
    filler.send(placeholder()).await.expect("占位 2");
    assert_eq!(out_rx.len(), 2, "队列应已满");

    // 队列已满时投递一个**要求关键帧**的任务 → 编码任务只能在编码前跳过它。
    job_tx
        .send(job(shaded(0, 64, 48, 30), true))
        .await
        .expect("投递被跳过的帧");
    // 任务取走该任务并回到等待（跳过后立即 `continue` 到下一次 `recv`）→ 跳过已发生。
    wait_for(|| job_tx.capacity() == JOB_CAP).await;

    // 腾出位置后投递一个**不要求**关键帧的任务：它必须补上被跳过的那个 IDR。
    assert!(out_rx.recv().await.is_some(), "腾出一格");
    assert!(out_rx.recv().await.is_some(), "腾出另一格");
    job_tx
        .send(job(shaded(0, 64, 48, 40), false))
        .await
        .expect("投递下一帧");
    let retried = out_rx.recv().await.expect("应收到补发帧");
    assert!(
        is_keyframe(&retried),
        "被跳过的关键帧请求必须在下一帧补上（否则控制器会卡到周期性兜底）"
    );

    // 关掉任务队列让编码任务自然退出（不必等满 `WAIT`）。
    drop(job_tx);
    let _ = tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应结束");
}

/// GPU 帧的假平台载体（测试只关心「是不是 GPU 帧」，不关心纹理）。
struct DummyGpuFrame;

impl GpuFrame for DummyGpuFrame {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// **变化信号不变量**：GPU 帧在采集层报告「无变化」且不强制关键帧时必须跳过，
/// 不能让 GPU 路径退回到「每拍都编码发送」；`force=true` 时仍必须产出 IDR。
///
/// 这是现场「静态桌面带宽是两个数量级、帧率却不到 5」的直接回归锁：没有它，
/// `frame.changed` 会被静默忽略，GPU 路径又回到每拍空编码。
#[tokio::test]
async fn unchanged_gpu_frame_is_skipped_unless_forced() {
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(4);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(encode_loop(
        job_rx,
        out_tx,
        cancel.clone(),
        Some(ENCODE_REPLY_TIMEOUT),
        SessionStatsReporter::noop(),
        CodecId::H264,
        Arc::new(FakeH264EncoderFactory::default()),
        // 语义锁：间隔足够大时「无变化就跳过」必须保持原语义（本用例不断言保活）。
        Duration::from_secs(3600),
        // 测试：无输入活动（代次恒 0）。
        Arc::new(AtomicU64::new(0)),
        Arc::new(ScreenSendMeter::new()),
        Arc::new(EncodeBudget::new()),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
        // 升级信号：测试里默认不置位（需要时各自构造并传入）。
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU32::new(MAX_ENCODE_WIDTH)),
        Arc::new(std::sync::Mutex::new(None)),
        Arc::new(std::sync::Mutex::new(latency::LatencyWindow::new())),
        IdrTracker::new(),
        no_fallback(CodecId::H264),
    ));
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    let gpu_job = |changed: bool, force: bool| EncodeJob {
        display: 0,
        rates,
        keyframe_bitrate_kbps: rates.bitrate_kbps,
        force_keyframe: force,
        force_encode: false,
        capture_us: 0,
        capture_wait_us: None,
        capture_ts_us: 0,
        input_to_capture_us: None,
        input_to_change_us: None,
        frame: RawFrame {
            display: 0,
            width: 64,
            height: 48,
            rgba: Vec::new(),
            gpu: Some(Arc::new(DummyGpuFrame)),
            changed,
            changed_permille: if changed { 1000 } else { 0 },
        },
    };

    // 首帧：强制关键帧，先拿到 `ScreenConfig` 再拿到画面包。
    job_tx.send(gpu_job(true, true)).await.expect("投递首帧");
    assert!(
        matches!(
            out_rx.recv().await,
            Some(SessionFrame {
                message: SessionMessage::ScreenConfig { .. },
                ..
            })
        ),
        "首帧前应先下发 ScreenConfig"
    );
    assert!(is_keyframe(&out_rx.recv().await.expect("应收到首帧")));

    // 采集层说「没有新帧」且不强制：不转换、不编码、不发送。
    job_tx
        .send(gpu_job(false, false))
        .await
        .expect("投递静止 GPU 帧");
    wait_for(|| job_tx.capacity() == 4).await;
    assert!(
        out_rx.try_recv().is_err(),
        "无变化的 GPU 帧不应产出视频包（否则 GPU 路径又变成每拍空编码）"
    );

    // 有新帧：正常产出 P 帧。
    job_tx
        .send(gpu_job(true, false))
        .await
        .expect("投递变化 GPU 帧");
    let (flags, ..) = next_video(&mut out_rx).await;
    assert_eq!(flags & VIDEO_FLAG_KEYFRAME, 0, "有变化但未强制时应是 P 帧");

    // 无变化但强制（首帧/RequestKeyframe）：必须产出 IDR，不能被去重吞掉。
    job_tx
        .send(gpu_job(false, true))
        .await
        .expect("投递强制 GPU 帧");
    assert!(
        is_keyframe(&out_rx.recv().await.expect("应收到强制帧")),
        "force=true 时即使无变化也必须产出 IDR"
    );

    drop(job_tx);
    let _ = tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应结束");
}

/// **`force_encode` 语义锁**：补丁模式的基准帧要求「必须编码一次」但**不是** IDR。
///
/// 同一像素内容、采集层报告无变化时，它仍必须产出一个 `VideoPacket`（否则基准帧会被
/// 「无变化就跳过」闸门吞掉，会话循环只能等到 `PATCH_BASE_TIMEOUT` 放弃进入），且
/// `KEYFRAME` 位必须为 0（参考链没断，插 IDR 只是带宽尖峰）。
#[tokio::test]
async fn forced_encode_without_idr_emits_p_frame_even_when_unchanged() {
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(4);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(encode_loop(
        job_rx,
        out_tx,
        cancel.clone(),
        Some(ENCODE_REPLY_TIMEOUT),
        SessionStatsReporter::noop(),
        CodecId::H264,
        Arc::new(FakeH264EncoderFactory::default()),
        // 保活间隔足够大：本用例只验证 `force_encode` 单独绕过无变化闸门。
        Duration::from_secs(3600),
        // 测试：无输入活动（代次恒 0）。
        Arc::new(AtomicU64::new(0)),
        Arc::new(ScreenSendMeter::new()),
        Arc::new(EncodeBudget::new()),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
        // 升级信号：测试里默认不置位（需要时各自构造并传入）。
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU32::new(MAX_ENCODE_WIDTH)),
        Arc::new(std::sync::Mutex::new(None)),
        Arc::new(std::sync::Mutex::new(latency::LatencyWindow::new())),
        IdrTracker::new(),
        no_fallback(CodecId::H264),
    ));
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    let gpu_job = |changed: bool, force_keyframe: bool, force_encode: bool| EncodeJob {
        display: 0,
        rates,
        keyframe_bitrate_kbps: rates.bitrate_kbps,
        force_keyframe,
        force_encode,
        capture_us: 0,
        capture_wait_us: None,
        capture_ts_us: 0,
        input_to_capture_us: None,
        input_to_change_us: None,
        frame: RawFrame {
            display: 0,
            width: 64,
            height: 48,
            rgba: Vec::new(),
            gpu: Some(Arc::new(DummyGpuFrame)),
            changed,
            changed_permille: if changed { 1000 } else { 0 },
        },
    };

    // 首帧：建立参考链。
    job_tx
        .send(gpu_job(true, true, false))
        .await
        .expect("投递首帧");
    assert!(
        matches!(
            out_rx.recv().await,
            Some(SessionFrame {
                message: SessionMessage::ScreenConfig { .. },
                ..
            })
        ),
        "首帧前应先下发 ScreenConfig"
    );
    let (flags, ..) = next_video(&mut out_rx).await;
    assert!(flags & VIDEO_FLAG_KEYFRAME != 0, "首帧应是关键帧");

    // 同内容、无变化、不要求 IDR，但必须编码一次：正是补丁基准帧的语义。
    job_tx
        .send(gpu_job(false, false, true))
        .await
        .expect("投递基准帧");
    let (flags, ..) = next_video(&mut out_rx).await;
    assert_eq!(
        flags & VIDEO_FLAG_KEYFRAME,
        0,
        "force_encode 必须绕过去重闸门，但不得带出 IDR"
    );

    drop(job_tx);
    let _ = tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应结束");
}

/// **保活不变量**：`unchanged_resend = 0` 时，连续多帧 `changed == false` 也必须每帧
/// 都编码发送，且都是普通 P 帧。
///
/// 锁住两件事：① 保活补编不能被「无变化就跳过」的去重闸门吃掉（否则 250 ms 的延迟
/// 上界只是纸面数字）；② 补编**不请求 IDR**——`force` 的语义不变，QoS 每秒动一次
/// 就插 IDR 是之前专门修掉的回归。
#[tokio::test]
async fn unchanged_gpu_frames_are_resent_when_interval_is_zero() {
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(4);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(encode_loop(
        job_rx,
        out_tx,
        cancel.clone(),
        Some(ENCODE_REPLY_TIMEOUT),
        SessionStatsReporter::noop(),
        CodecId::H264,
        Arc::new(FakeH264EncoderFactory::default()),
        Duration::ZERO,
        // 测试：无输入活动（代次恒 0）。
        Arc::new(AtomicU64::new(0)),
        Arc::new(ScreenSendMeter::new()),
        Arc::new(EncodeBudget::new()),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
        // 升级信号：测试里默认不置位（需要时各自构造并传入）。
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU32::new(MAX_ENCODE_WIDTH)),
        Arc::new(std::sync::Mutex::new(None)),
        Arc::new(std::sync::Mutex::new(latency::LatencyWindow::new())),
        IdrTracker::new(),
        no_fallback(CodecId::H264),
    ));
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    let gpu_job = |changed: bool, force: bool| EncodeJob {
        display: 0,
        rates,
        keyframe_bitrate_kbps: rates.bitrate_kbps,
        force_keyframe: force,
        force_encode: false,
        capture_us: 0,
        capture_wait_us: None,
        capture_ts_us: 0,
        input_to_capture_us: None,
        input_to_change_us: None,
        frame: RawFrame {
            display: 0,
            width: 64,
            height: 48,
            rgba: Vec::new(),
            gpu: Some(Arc::new(DummyGpuFrame)),
            changed,
            changed_permille: if changed { 1000 } else { 0 },
        },
    };

    // 首帧建立参考链。
    job_tx.send(gpu_job(true, true)).await.expect("投递首帧");
    assert!(
        matches!(
            out_rx.recv().await,
            Some(SessionFrame {
                message: SessionMessage::ScreenConfig { .. },
                ..
            })
        ),
        "首帧前应先下发 ScreenConfig"
    );
    assert!(is_keyframe(&out_rx.recv().await.expect("应收到首帧")));

    // 连续三帧「无变化、未强制」：每一帧都必须被补编发送，且都不得是 IDR。
    for index in 0..3 {
        job_tx
            .send(gpu_job(false, false))
            .await
            .expect("投递静止 GPU 帧");
        let (flags, ..) = next_video(&mut out_rx).await;
        assert_eq!(
            flags & VIDEO_FLAG_KEYFRAME,
            0,
            "第 {index} 帧保活补编必须是普通 P 帧（不得带出 IDR）"
        );
    }

    drop(job_tx);
    let _ = tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应结束");
}

/// 静止保活退避端到端（虚拟时钟）：长期静止后保活拉长到 1 s 上限且仍是普通 P 帧；
/// 变化（`changed`）与输入活动代次都会立刻把间隔复位回 66 ms。
///
/// 用 `start_paused` 的虚拟时钟推进：本用例**不设定时器**，时间只随显式
/// `tokio::time::advance` 前进，故「距上次编码 100 ms」这类判据完全确定。每拍末尾
/// 跟一条 `force_keyframe` 探测帧（必为 IDR）：先收到 P = 目标帧已编码，先收到 IDR =
/// 目标帧被跳过——被跳过时也不会挂死在等待上。
#[expect(
    clippy::too_many_lines,
    reason = "虚拟时钟下的完整退避时序断言，拆开反而要反复传参"
)]
#[tokio::test(start_paused = true)]
async fn idle_backoff_lengthens_keepalive_and_change_or_input_wakes_it() {
    async fn expect_frame(out_rx: &mut mpsc::Receiver<SessionFrame>, keyframe: bool, why: &str) {
        let (flags, ..) = next_video(out_rx).await;
        assert_eq!(flags & VIDEO_FLAG_KEYFRAME != 0, keyframe, "{why}");
    }
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(16);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(8);
    let cancel = CancellationToken::new();
    let input_activity = Arc::new(AtomicU64::new(0));
    let task = tokio::spawn(encode_loop(
        job_rx,
        out_tx,
        cancel.clone(),
        // 虚拟时钟用例约定不设定时器（见上方注释）：不启用回执看门狗。
        None,
        SessionStatsReporter::noop(),
        CodecId::H264,
        Arc::new(FakeH264EncoderFactory::default()),
        UNCHANGED_RESEND_INTERVAL,
        Arc::clone(&input_activity),
        Arc::new(ScreenSendMeter::new()),
        Arc::new(EncodeBudget::new()),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU32::new(MAX_ENCODE_WIDTH)),
        Arc::new(std::sync::Mutex::new(None)),
        Arc::new(std::sync::Mutex::new(latency::LatencyWindow::new())),
        IdrTracker::new(),
        no_fallback(CodecId::H264),
    ));
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    let gpu_job = |changed: bool, force_keyframe: bool| EncodeJob {
        display: 0,
        rates,
        keyframe_bitrate_kbps: rates.bitrate_kbps,
        force_keyframe,
        force_encode: false,
        capture_us: 0,
        capture_wait_us: None,
        capture_ts_us: 0,
        input_to_capture_us: None,
        input_to_change_us: None,
        frame: RawFrame {
            display: 0,
            width: 64,
            height: 48,
            rgba: Vec::new(),
            gpu: Some(Arc::new(DummyGpuFrame)),
            changed,
            changed_permille: if changed { 1000 } else { 0 },
        },
    };
    // 首帧：IDR 建参考链，last_active / last_encode 都钉在 t=0。
    job_tx.send(gpu_job(true, true)).await.expect("投递首帧");
    assert!(matches!(
        out_rx.recv().await,
        Some(SessionFrame {
            message: SessionMessage::ScreenConfig { .. },
            ..
        })
    ));
    expect_frame(&mut out_rx, true, "首帧应是关键帧").await;

    // t=3 s（静止 3 s，已到 1 s 上限）：保活到期，补编一帧普通 P 帧。此刻不跟探测帧
    // （探测帧会刷新 last_active，下一段的退避判据就不成立了）；3 s > 1 s 上限，
    // 必到期，直接等它的产出。
    tokio::time::advance(Duration::from_secs(3)).await;
    job_tx
        .send(gpu_job(false, false))
        .await
        .expect("投递静止帧");
    expect_frame(
        &mut out_rx,
        false,
        "退避后的保活必须是普通 P 帧（绝不带 IDR）",
    )
    .await;

    // t=3.1 s：距上次编码仅 100 ms（> 66 ms 基础间隔，< 1 s 退避上限）→ 静止帧应被跳过：
    // 先到的是探测帧的 IDR。
    tokio::time::advance(Duration::from_millis(100)).await;
    job_tx
        .send(gpu_job(false, false))
        .await
        .expect("投递静止帧");
    job_tx.send(gpu_job(false, true)).await.expect("投递探测帧");
    expect_frame(
        &mut out_rx,
        true,
        "退避上限 1 s 内（100 ms）的静止帧应被跳过",
    )
    .await;

    // 变化唤醒：再过 3 s（t=3.1 → 6.1，只剩探测帧那次 last_active=3.1）让保活在
    // 1 s 上限下到期；t=6.2 的「有变化」帧即使距上次编码仅 100 ms 也必须立刻编码
    // （P 帧），并把 last_active 推到 6.2 → 退避复位到 66 ms。
    tokio::time::advance(Duration::from_secs(3)).await;
    job_tx
        .send(gpu_job(false, false))
        .await
        .expect("投递静止帧");
    expect_frame(&mut out_rx, false, "静止 3 s 后保活应再次到期（P 帧）").await;
    tokio::time::advance(Duration::from_millis(100)).await;
    job_tx.send(gpu_job(true, false)).await.expect("投递变化帧");
    expect_frame(&mut out_rx, false, "变化帧应立刻编码为 P 帧").await;
    // t=6.3：距变化 100 ms（≥ 66 ms、≪ 1 s）→ 若变化确实复位了退避，静止保活已到期。
    tokio::time::advance(Duration::from_millis(100)).await;
    job_tx
        .send(gpu_job(false, false))
        .await
        .expect("投递静止帧");
    job_tx.send(gpu_job(false, true)).await.expect("投递探测帧");
    expect_frame(
        &mut out_rx,
        false,
        "变化后保活应已恢复 66 ms 短间隔（100 ms 内到期）",
    )
    .await;
    expect_frame(&mut out_rx, true, "探测帧应为 IDR").await;

    // 输入唤醒：再静止 3.5 s（> 1 s 上限）让保活在退避下到期；此刻不跟探测帧，保持
    // last_active 陈旧。随后推进输入活动代次（模拟主循环收到一条 `Input`），
    // 下一拍（距上次编码 100 ms）退避必须已复位到 66 ms 而到期；若输入唤醒失效，
    // 它会被 1 s 退避跳过，先到的会是探测帧 IDR。
    tokio::time::advance(Duration::from_millis(3500)).await;
    job_tx
        .send(gpu_job(false, false))
        .await
        .expect("投递静止帧");
    expect_frame(&mut out_rx, false, "静止 3.5 s 后保活应到期（P 帧）").await;
    tokio::time::advance(Duration::from_millis(100)).await;
    input_activity.fetch_add(1, Ordering::Relaxed);
    job_tx
        .send(gpu_job(false, false))
        .await
        .expect("投递静止帧");
    job_tx.send(gpu_job(false, true)).await.expect("投递探测帧");
    expect_frame(&mut out_rx, false, "输入到达后保活应立即恢复 66 ms 短间隔").await;
    expect_frame(&mut out_rx, true, "探测帧应为 IDR").await;

    drop(job_tx);
    let _ = tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应结束");
}

/// 计数工厂：每次 `create` 自增，编码器行为与 [`FakeH264Encoder`] 相同。
#[derive(Debug)]
struct CountingEncoderFactory {
    created: Arc<AtomicU64>,
}

impl VideoEncoderFactory for CountingEncoderFactory {
    fn codec(&self) -> CodecId {
        CodecId::H264
    }

    fn create(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        self.created.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(FakeH264Encoder {
            width,
            height,
            bitrate: target_bitrate_kbps,
            fps: u32::from(max_fps),
            log: None,
        }))
    }
}

/// **升级信号只消费一次**：采集从 BitBlt 切到 GPU 后，编码任务必须在**首张 GPU 帧**上
/// 重建编码器（NVENC 恒报 `gpu_input == true`，不会被 CPU 输入兜底重建；它绑着的可能是
/// 升级前的 `None`/旧设备，不重建就永远回读、拿不回零拷贝），并且此后不再反复重建
/// （锁屏/解锁的 GPU→CPU→GPU 不该每轮重插 IDR）。
#[tokio::test]
async fn gpu_upgrade_rebuilds_encoder_exactly_once_on_the_first_gpu_frame() {
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(4);
    let cancel = CancellationToken::new();
    let created = Arc::new(AtomicU64::new(0));
    let reset = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn(encode_loop(
        job_rx,
        out_tx,
        cancel.clone(),
        Some(ENCODE_REPLY_TIMEOUT),
        SessionStatsReporter::noop(),
        CodecId::H264,
        Arc::new(CountingEncoderFactory {
            created: Arc::clone(&created),
        }),
        Duration::from_secs(3600),
        // 测试：无输入活动（代次恒 0）。
        Arc::new(AtomicU64::new(0)),
        Arc::new(ScreenSendMeter::new()),
        Arc::new(EncodeBudget::new()),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
        Arc::clone(&reset),
        Arc::new(AtomicU32::new(MAX_ENCODE_WIDTH)),
        Arc::new(std::sync::Mutex::new(None)),
        Arc::new(std::sync::Mutex::new(latency::LatencyWindow::new())),
        IdrTracker::new(),
        no_fallback(CodecId::H264),
    ));
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    let job = |gpu: bool| EncodeJob {
        display: 0,
        rates,
        keyframe_bitrate_kbps: rates.bitrate_kbps,
        force_keyframe: false,
        force_encode: false,
        capture_us: 0,
        capture_wait_us: None,
        capture_ts_us: 0,
        input_to_capture_us: None,
        input_to_change_us: None,
        frame: RawFrame {
            display: 0,
            width: 64,
            height: 48,
            rgba: if gpu {
                Vec::new()
            } else {
                vec![0_u8; 64 * 48 * 4]
            },
            gpu: gpu.then(|| Arc::new(DummyGpuFrame) as Arc<dyn GpuFrame>),
            changed: true,
            changed_permille: 1000,
        },
    };

    // 升级前：BitBlt 的 CPU 帧按 CPU 输入建编码器（第 1 个实例）。
    job_tx.send(job(false)).await.expect("投递 CPU 帧");
    assert!(
        matches!(
            out_rx.recv().await,
            Some(SessionFrame {
                message: SessionMessage::ScreenConfig { .. },
                ..
            })
        ),
        "首帧前应先下发 ScreenConfig"
    );
    let _ = next_video(&mut out_rx).await;
    assert_eq!(created.load(Ordering::Relaxed), 1, "CPU 帧应建一个编码器");

    // 主循环观察到采集升级：置位后，**首张 GPU 帧**上重建，并以 IDR 编码这一帧。
    reset.store(true, Ordering::Relaxed);
    job_tx
        .send(job(true))
        .await
        .expect("投递升级后的首张 GPU 帧");
    let (flags, ..) = next_video(&mut out_rx).await;
    assert!(flags & VIDEO_FLAG_KEYFRAME != 0, "重建后的首帧必须是 IDR");
    assert_eq!(
        created.load(Ordering::Relaxed),
        2,
        "升级后必须按新采集设备重建一次编码器"
    );
    assert!(!reset.load(Ordering::Relaxed), "升级信号只消费一次");

    // 后续 GPU 帧（锁屏/解锁再回到 GPU 也一样）：不再重建，也不再插 IDR。
    job_tx.send(job(true)).await.expect("投递后续 GPU 帧");
    let (flags, ..) = next_video(&mut out_rx).await;
    assert_eq!(flags & VIDEO_FLAG_KEYFRAME, 0, "后续 GPU 帧应是普通 P 帧");
    assert_eq!(
        created.load(Ordering::Relaxed),
        2,
        "升级信号已消费，不得反复重建"
    );

    drop(job_tx);
    let _ = tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应结束");
}

/// 慢采集不得饿死入站处理：采集在阻塞线程里跑，循环仍应及时处理控制器的输入。
///
/// 修复前 `capture` 在会话 `select!` 的分支里**同步**执行，循环会卡在它上面直到 300ms 结束，
/// 因此 200ms 窗口内收不到被注入的输入。
#[tokio::test]
async fn slow_capture_does_not_starve_inbound_processing() {
    let (a, b) = tokio::io::duplex(256 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");

    let (started_tx, mut started_rx) = mpsc::unbounded_channel::<()>();
    let screen = Arc::new(SlowScreen {
        started: started_tx,
        delay: Duration::from_millis(400),
    });
    let (input, mut input_rx) = RecordingInput::with_notify();
    let cancel = CancellationToken::new();

    let ctld = tokio::spawn(run_controlled(
        Box::new(b),
        config(pending_with("TOK"), RemoteMode::Control),
        screen,
        input,
        None,
        transfer_hub().0,
        cancel.clone(),
    ));

    let (mut peer_reader, mut peer_writer) =
        controller_peer_handshake(Box::new(a), &plan, "TOK", "sess-1").await;

    // 等一次采集开始（它随即在阻塞线程里 sleep 400ms）。
    tokio::time::timeout(WAIT, started_rx.recv())
        .await
        .expect("采集应开始")
        .expect("信号通道应存活");

    // 采集正阻塞：此刻发一条输入，它应在采集结束前（200ms 窗口内）被处理。
    peer_writer
        .send(SessionFrame::control(SessionMessage::Input(
            InputEvent::MouseMove {
                x: 1,
                y: 2,
                display: 0,
            },
        )))
        .await
        .expect("发送输入应成功");
    let applied = tokio::time::timeout(Duration::from_millis(200), input_rx.recv()).await;
    assert!(
        applied.is_ok(),
        "采集阻塞期间循环仍应处理入站消息（修复前会被慢采集饿死）"
    );

    cancel.cancel();
    let drain = tokio::spawn(async move { while peer_reader.next().await.is_some() {} });
    let _ = tokio::time::timeout(WAIT, ctld)
        .await
        .expect("被控端应结束");
    let _ = drain.await;
    drop(peer_writer);
}

/// 测试用 duplex 包装：统计写侧 `poll_write` 返回 `Pending` 的次数。
///
/// 这是「发送确实被背压卡住」的**机械信号**：`Pending` 只在写缓冲已满时出现，等价于
/// `send().await` 会挂起。用它替代「帧必然比容量大」的注释推理——若哪天帧小到填不满缓冲，
/// 计数为 0，断言立即失败，而不是让用例在什么都没锁住的情况下静默通过。
struct BackpressureProbe {
    inner: tokio::io::DuplexStream,
    blocked: Arc<AtomicUsize>,
}

impl AsyncRead for BackpressureProbe {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for BackpressureProbe {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.inner).poll_write(cx, buf);
        if poll.is_pending() {
            this.blocked.fetch_add(1, Ordering::SeqCst);
        }
        poll
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// 取消必须能打断被控端编码任务里**被背压卡住的发送**。
///
/// 阶段 2 起画面发送不再发生在会话 `select!` 循环里，而在独立的编码任务中（[`encode_loop`]
/// → [`send_video`]）。这条回归护栏的语义因此变成：编码任务阻塞在出站队列的 `send` 上时，
/// 取消仍必须让整个 `run_controlled` 在有限时间内返回（`send_video` 对取消敏感）。
///
/// 「发送被阻塞」由**构造 + 机械断言**共同保证，不靠注释推理：
/// - duplex 容量只有 1024 字节，而噪声整帧的 VP9 关键帧实测 **861,138 字节**（800×600
///   噪声，见 [`NoiseScreen`]），远超容量；握手/心跳/ScreenConfig 等控制帧都在 1024 以内，
///   故第一个撞上背压的必是画面帧；
/// - 对端自始至终不读（读端一消费，被卡住的发送就能推进，测试就测不到取消了）；
/// - [`BackpressureProbe`] 直接观测写侧 `poll_write` 是否返回 `Pending`——**这就是「发送
///   已挂起」的信号**；帧若小到填不满缓冲，下面的断言会超时失败而非静默通过。
///
/// 收尾的 `Bye` 只能等满 `BYE_TIMEOUT`（2s），返回时间以 3s 为上界。
#[tokio::test]
async fn cancel_interrupts_blocked_send_on_controlled() {
    let (a, b) = tokio::io::duplex(1024);
    // 包一层探针：写侧一旦撞上满缓冲（`poll_write` 返回 `Pending`）即计数。
    let blocked = Arc::new(AtomicUsize::new(0));
    let probe = BackpressureProbe {
        inner: b,
        blocked: Arc::clone(&blocked),
    };
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");

    let (input, _input_rx) = RecordingInput::with_notify();
    let cancel = CancellationToken::new();
    let ctld = tokio::spawn(run_controlled(
        Box::new(probe),
        config(pending_with("TOK"), RemoteMode::Control),
        Arc::new(NoiseScreen),
        input,
        None,
        transfer_hub().0,
        cancel.clone(),
    ));

    let (_peer_reader, _peer_writer) =
        controller_peer_handshake(Box::new(a), &plan, "TOK", "sess-1").await;

    // 机械验证「发送确实被阻塞」：等写侧撞上背压。若帧填不满 1024 字节缓冲，这里会超时失败。
    tokio::time::timeout(WAIT, async {
        while blocked.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("写侧应撞上背压：首帧 VP9 关键帧必须填满 1024 字节缓冲，否则用例根本没覆盖到「取消打断被阻塞的发送」");

    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(3), ctld)
        .await
        .expect("取消后被控端应脱身并返回（修复前会永久阻塞在发送里）")
        .expect("任务不应 panic");
    assert!(result.is_ok(), "取消应正常收尾，实得 {result:?}");
}

/// 采集侧 panic 不得让画面永久冻结：看门狗到点即丢弃那次采集、重建基线并继续采集。
///
/// 回归用例：把采集挪进阻塞线程后，「在途」状态只能靠结果回传解除，而 panic 后的结果永不
/// 回传——若不设看门狗，后续采集会被**永久**跳过，会话却照旧活着（比挪走之前的「挂住即
/// 结束会话」更糟：用户看到的是画面冻住、没有任何错误）。
#[tokio::test]
async fn panicking_capture_is_recovered_by_watchdog() {
    let (a, b) = tokio::io::duplex(256 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");

    let screen = Arc::new(PanicOnceScreen {
        calls: AtomicUsize::new(0),
    });
    let run_screen: Arc<dyn ScreenSource> = screen.clone();
    let (input, _input_rx) = RecordingInput::with_notify();
    let cancel = CancellationToken::new();

    let ctld = tokio::spawn(run_controlled(
        Box::new(b),
        config_with(
            pending_with("TOK"),
            RemoteMode::Control,
            Duration::from_millis(100),
        ),
        run_screen,
        input,
        None,
        transfer_hub().0,
        cancel.clone(),
    ));
    // 对端读半边必须活着（`_` 前缀的具名绑定不会被立即丢弃）：它一断，写失败会让会话先结束。
    let (_peer_reader, _peer_writer) =
        controller_peer_handshake(Box::new(a), &plan, "TOK", "sess-1").await;

    // panic 那次之后再有一次采集调用，即说明看门狗已解除在途状态、循环继续跑。
    let recovered = tokio::time::timeout(WAIT, async {
        while screen.calls() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        recovered.is_ok(),
        "采集 panic 后应由看门狗恢复（实得 {} 次采集）",
        screen.calls()
    );

    cancel.cancel();
    let result = tokio::time::timeout(WAIT, ctld)
        .await
        .expect("取消后应结束")
        .expect("任务不应 panic");
    assert!(result.is_ok(), "取消应正常收尾，实得 {result:?}");
}

/// 采集彻底挂死时必须有上限：连续 [`MAX_CAPTURE_TIMEOUTS`] 次超时即结束会话、把原因交给 UI，
/// 而不是无限重试（每次重试都再挂一个阻塞线程，最终会填满 `spawn_blocking` 的线程池）。
#[tokio::test]
async fn hanging_capture_ends_session_after_max_timeouts() {
    let (a, b) = tokio::io::duplex(256 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");

    let screen = Arc::new(HangingScreen {
        calls: AtomicUsize::new(0),
    });
    let run_screen: Arc<dyn ScreenSource> = screen.clone();
    let (input, _input_rx) = RecordingInput::with_notify();
    let cancel = CancellationToken::new();

    let ctld = tokio::spawn(run_controlled(
        Box::new(b),
        config_with(
            pending_with("TOK"),
            RemoteMode::Control,
            Duration::from_millis(50),
        ),
        run_screen,
        input,
        None,
        transfer_hub().0,
        cancel.clone(),
    ));
    let (_peer_reader, _peer_writer) =
        controller_peer_handshake(Box::new(a), &plan, "TOK", "sess-1").await;

    let result = tokio::time::timeout(WAIT, ctld)
        .await
        .expect("挂死的采集应被看门狗终止（不得无限重试）")
        .expect("任务不应 panic");
    let err = result.expect_err("连续超时后应结束会话");
    assert!(
        err.to_string().contains("超时"),
        "错误应说明采集超时，实得 {err}"
    );
    assert!(
        screen.calls() >= MAX_CAPTURE_TIMEOUTS as usize,
        "应重试到上限为止（实得 {} 次）",
        screen.calls()
    );
}

/// 读取剪贴板阻塞时必须能被取消打断：否则「本机剪贴板被别的进程占用」会让会话卡在收尾上，
/// 取消按钮形同虚设（`send_cancellable` 管不到 handler 内部的阻塞 `.await`）。
#[tokio::test]
async fn cancel_interrupts_blocked_clipboard_read() {
    let (a, b) = tokio::io::duplex(256 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");

    let (input, _input_rx) = RecordingInput::with_notify();
    let cancel = CancellationToken::new();
    // 采集源为空（本用例不关心画面），剪贴板读取故意慢过收尾窗口。
    let clipboard = Arc::new(SlowClipboard {
        delay: Duration::from_secs(5),
    });

    let ctld = tokio::spawn(run_controlled(
        Box::new(b),
        config(pending_with("TOK"), RemoteMode::Control),
        Arc::new(EmptyScreenSource),
        input,
        Some(clipboard),
        transfer_hub().0,
        cancel.clone(),
    ));
    let (_peer_reader, mut peer_writer) =
        controller_peer_handshake(Box::new(a), &plan, "TOK", "sess-1").await;

    peer_writer
        .send(SessionFrame::control(SessionMessage::ClipboardRequest))
        .await
        .expect("发送剪贴板请求应成功");
    // 让循环走进那次阻塞读取（5s）之后再取消。
    tokio::time::sleep(Duration::from_millis(150)).await;

    let started = Instant::now();
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), ctld)
        .await
        .expect("取消应能打断阻塞的剪贴板读取（修复前会一直等到读取返回）")
        .expect("任务不应 panic");
    assert!(result.is_ok(), "取消应正常收尾，实得 {result:?}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "收尾不应等满剪贴板读取（实得 {:?}）",
        started.elapsed()
    );
}

// ───────────────── 锁屏（协议 v7） ─────────────────

/// 等被控端完成编解码协商（看到 `CodecSelect` 即说明 offer 已被处理）。
async fn wait_codec_select(peer_reader: &mut PeerRead) {
    let frame = tokio::time::timeout(WAIT, peer_reader.next())
        .await
        .expect("协商完成前应收到 CodecSelect")
        .expect("流不应关闭")
        .expect("CodecSelect 应可解码");
    assert!(
        matches!(frame.message, SessionMessage::CodecSelect { .. }),
        "首帧应为 CodecSelect，实得 {:?}",
        frame.message
    );
}

/// 等被控端**主循环**真正跑起来（首个 `Heartbeat` 立即到期）。
///
/// 收尾守卫在编解码协商之后、主循环之前创建，故看到主循环发出的帧就证明守卫已经建立——
/// 比固定睡眠更可靠（不会在负载高的机器上把取消抢在守卫创建之前）。
async fn wait_loop_started(peer_reader: &mut PeerRead) {
    loop {
        let frame = tokio::time::timeout(WAIT, peer_reader.next())
            .await
            .expect("主循环应发出首帧")
            .expect("流不应关闭")
            .expect("帧应可解码");
        if matches!(frame.message, SessionMessage::Heartbeat { .. }) {
            return;
        }
    }
}

/// 仅观看模式下 `LockScreen` 必须被忽略：它不该改变远端机器状态。
#[tokio::test]
async fn lock_screen_request_is_ignored_outside_control_mode() {
    let (a, b) = tokio::io::duplex(256 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let (input, _input_rx) = RecordingInput::with_notify();
    let cancel = CancellationToken::new();
    let ctld = tokio::spawn(run_controlled(
        Box::new(b),
        config(pending_with("TOK"), RemoteMode::ViewOnly),
        Arc::new(EmptyScreenSource),
        Arc::clone(&input) as Arc<dyn InputSink>,
        None,
        transfer_hub().0,
        cancel.clone(),
    ));
    let (mut peer_reader, mut peer_writer) =
        controller_peer_handshake(Box::new(a), &plan, "TOK", "sess-1").await;
    wait_codec_select(&mut peer_reader).await;

    peer_writer
        .send(SessionFrame::control(SessionMessage::LockScreen))
        .await
        .expect("发送锁屏请求应成功");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(input.lock_count(), 0, "仅观看模式不得执行锁屏");

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, ctld).await;
    drop(peer_writer);
}

/// 完全控制模式下 `LockScreen` 应执行一次。
#[tokio::test]
async fn lock_screen_request_locks_in_control_mode() {
    let (a, b) = tokio::io::duplex(256 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let (input, _input_rx) = RecordingInput::with_notify();
    let cancel = CancellationToken::new();
    let ctld = tokio::spawn(run_controlled(
        Box::new(b),
        config(pending_with("TOK"), RemoteMode::Control),
        Arc::new(EmptyScreenSource),
        Arc::clone(&input) as Arc<dyn InputSink>,
        None,
        transfer_hub().0,
        cancel.clone(),
    ));
    let (mut peer_reader, mut peer_writer) =
        controller_peer_handshake(Box::new(a), &plan, "TOK", "sess-1").await;
    wait_codec_select(&mut peer_reader).await;

    peer_writer
        .send(SessionFrame::control(SessionMessage::LockScreen))
        .await
        .expect("发送锁屏请求应成功");
    tokio::time::timeout(Duration::from_secs(2), async {
        while input.lock_count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("完全控制模式下应执行锁屏");
    assert_eq!(input.lock_count(), 1, "一次请求只应锁屏一次");

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, ctld).await;
    drop(peer_writer);
}

/// 跑一场已建立（握手 + 协商完成）的会话，返回会话结束时累计的锁屏次数。
///
/// 守住「守卫在下行路径上确实被创建」这一点：等待 `CodecSelect` 之后再多给一点时间，
/// 让 `run_controlled` 走到创建守卫那一行（它在协商完成之后、主循环之前）。
async fn auto_lock_count_on_session_end(lock_on_disconnect: bool) -> u32 {
    let (a, b) = tokio::io::duplex(256 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let (input, _input_rx) = RecordingInput::with_notify();
    let cancel = CancellationToken::new();
    let mut config = config(pending_with("TOK"), RemoteMode::Control);
    config.lock_on_disconnect = Arc::new(AtomicBool::new(lock_on_disconnect));
    let ctld = tokio::spawn(run_controlled(
        Box::new(b),
        config,
        Arc::new(EmptyScreenSource),
        Arc::clone(&input) as Arc<dyn InputSink>,
        None,
        transfer_hub().0,
        cancel.clone(),
    ));
    let (mut peer_reader, peer_writer) =
        controller_peer_handshake(Box::new(a), &plan, "TOK", "sess-1").await;
    wait_codec_select(&mut peer_reader).await;
    // 主循环起来 = 收尾守卫已创建；此刻取消，结束路径必然经过守卫的 `Drop`。
    wait_loop_started(&mut peer_reader).await;

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, ctld)
        .await
        .expect("取消后被控端应结束");
    drop(peer_writer);
    input.lock_count()
}

/// 会话结束（这里是取消路径，网络断开同样走主循环出口）后按偏好自动锁屏。
#[tokio::test]
async fn auto_lock_fires_when_an_established_session_ends() {
    assert_eq!(
        auto_lock_count_on_session_end(true).await,
        1,
        "开启偏好后，已建立会话结束应锁屏一次"
    );
}

/// 偏好关闭时不得锁屏。
#[tokio::test]
async fn auto_lock_does_not_fire_when_disabled() {
    assert_eq!(
        auto_lock_count_on_session_end(false).await,
        0,
        "偏好关闭时会话结束不得锁屏"
    );
}

// ───────────────── 脏矩形补丁模式（阶段 8） ─────────────────

/// 造一段确定性伪随机 NV12（压不动，用于验证「压缩没有收益就存原始」）。
fn pseudo_nv12(w: u32, h: u32) -> Vec<u8> {
    let w = usize::try_from(w).expect("宽");
    let h = usize::try_from(h).expect("高");
    let len = w * h * 3 / 2;
    let mut x: u32 = 0x1234_5678;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        out.push(u8::try_from(x >> 24).unwrap_or(0));
    }
    out
}

/// 补丁打包：坐标原样保留、可压的用 zstd（能解回原文）、压不动的存原始 NV12。
#[test]
fn build_region_updates_compress_rects_and_keep_coordinates() {
    let mut compressor = zstd::bulk::Compressor::new(PATCH_ZSTD_LEVEL).expect("压缩器");
    let zero_nv12 = vec![0u8; 32 * 32 * 3 / 2];
    let tiny = vec![9u8, 8, 7, 6, 5, 4];
    let patches = CapturedPatches {
        display: 3,
        width: 64,
        height: 48,
        changed_permille: 12,
        rects: vec![
            ScreenPatch {
                x: 2,
                y: 4,
                width: 32,
                height: 32,
                nv12: zero_nv12.clone(),
            },
            ScreenPatch {
                x: 10,
                y: 20,
                width: 2,
                height: 2,
                nv12: tiny.clone(),
            },
        ],
    };
    let messages = build_region_updates(&mut compressor, 3, &patches, 7_000).expect("应在预算内");
    assert_eq!(messages.len(), 1, "小补丁应装进同一条消息");
    let msg = messages.into_iter().next().expect("一条消息");
    let SessionMessage::RegionUpdate {
        display,
        width,
        height,
        rects,
        capture_ts_us,
    } = msg
    else {
        panic!("应为 RegionUpdate，实得 {msg:?}");
    };
    assert_eq!(
        (display, width, height),
        (3, 64, 48),
        "目标帧缓冲尺寸应原样带回"
    );
    assert_eq!(capture_ts_us, 7_000, "采集时刻应原样带回");
    assert_eq!(rects.len(), 2);
    // 坐标/尺寸原样保留（脏矩形坐标是编码尺寸坐标系）。
    assert_eq!(
        (rects[0].x, rects[0].y, rects[0].width, rects[0].height),
        (2, 4, 32, 32)
    );
    assert_eq!(
        (rects[1].x, rects[1].y, rects[1].width, rects[1].height),
        (10, 20, 2, 2)
    );
    // 全零 NV12 高度可压：带 ZSTD 标志，且能解回原文。
    assert_eq!(
        rects[0].flags & REGION_FLAG_ZSTD,
        REGION_FLAG_ZSTD,
        "全零 NV12 应压得动"
    );
    let restored = zstd::bulk::decompress(&rects[0].data, zero_nv12.len()).expect("解压应成功");
    assert_eq!(restored, zero_nv12, "zstd 往返必须无损");
    // 2×2 的小块压不下去（zstd 帧头比数据还大）：存原始 NV12，flags 为 0。
    assert_eq!(rects[1].flags, 0);
    assert_eq!(rects[1].data, tiny);
}

/// 空矩形 = 保活：仍然产出一条 `RegionUpdate`（矩形列表为空）。
#[test]
fn build_region_updates_keep_empty_keepalive() {
    let mut compressor = zstd::bulk::Compressor::new(PATCH_ZSTD_LEVEL).expect("压缩器");
    let patches = CapturedPatches {
        display: 0,
        width: 2,
        height: 2,
        changed_permille: 0,
        rects: Vec::new(),
    };
    let messages =
        build_region_updates(&mut compressor, 0, &patches, 7_000).expect("空补丁也应构造");
    assert_eq!(messages.len(), 1, "空补丁只产出一条保活消息");
    match &messages[0] {
        SessionMessage::RegionUpdate {
            width,
            height,
            rects,
            ..
        } => {
            assert_eq!((*width, *height), (2, 2));
            assert!(rects.is_empty(), "保活补丁的矩形列表为空");
        }
        other => panic!("应为 RegionUpdate，实得 {other:?}"),
    }
}

/// 单拍总量闸门：整块不可压缩的 512×512 NV12（393216 字节）即使拆批也装不进
/// [`PATCH_MAX_TICK_BYTES`]/[`PATCH_MAX_MESSAGES_PER_TICK`] 时必须放弃补丁。
#[test]
fn build_region_updates_reject_payload_over_tick_budget() {
    let mut compressor = zstd::bulk::Compressor::new(PATCH_ZSTD_LEVEL).expect("压缩器");
    let patches = CapturedPatches {
        display: 0,
        width: 512,
        height: 512,
        changed_permille: 300,
        rects: vec![ScreenPatch {
            x: 0,
            y: 0,
            width: 512,
            height: 512,
            nv12: pseudo_nv12(512, 512),
        }],
    };
    assert!(
        build_region_updates(&mut compressor, 0, &patches, 7_000).is_none(),
        "超过单拍总量/条数预算应放弃补丁（回到全帧）"
    );
}

/// 矩形数闸门：超过 [`MAX_REGION_RECTS`] 时必须放弃补丁。
#[test]
fn build_region_updates_reject_too_many_rects() {
    let mut compressor = zstd::bulk::Compressor::new(PATCH_ZSTD_LEVEL).expect("压缩器");
    let rects = (0..=MAX_REGION_RECTS)
        .map(|i| ScreenPatch {
            x: u32::try_from(i).expect("下标") * 2,
            y: 0,
            width: 2,
            height: 2,
            nv12: vec![1, 2, 3, 4, 5, 6],
        })
        .collect();
    let patches = CapturedPatches {
        display: 0,
        width: 128,
        height: 2,
        changed_permille: 50,
        rects,
    };
    assert!(
        build_region_updates(&mut compressor, 0, &patches, 7_000).is_none(),
        "矩形数超上限应放弃补丁（回到全帧）"
    );
}

/// 把横条按坐标写回目标帧缓冲，并抽出原矩形区域用于逐字节比对。
fn reassemble_rect(
    messages: &[SessionMessage],
    frame_width: u32,
    frame_height: u32,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) -> Vec<u8> {
    let fw = usize::try_from(frame_width).expect("宽");
    let fh = usize::try_from(frame_height).expect("高");
    let mut frame = vec![0u8; fw * fh * 3 / 2];
    for msg in messages {
        let SessionMessage::RegionUpdate { rects, .. } = msg else {
            panic!("应为 RegionUpdate，实得 {msg:?}");
        };
        for band in rects {
            let band_w = usize::try_from(band.width).expect("带宽");
            let band_h = usize::try_from(band.height).expect("带高");
            let expected = band_w * band_h * 3 / 2;
            let data = if band.flags & REGION_FLAG_ZSTD != 0 {
                zstd::bulk::decompress(&band.data, expected).expect("补丁解压")
            } else {
                band.data.clone()
            };
            assert_eq!(data.len(), expected, "横条载荷长度必须与几何一致");
            for row in 0..band_h {
                let dst = (usize::try_from(band.y).expect("y") + row) * fw
                    + usize::try_from(band.x).expect("x");
                let src = row * band_w;
                frame[dst..dst + band_w].copy_from_slice(&data[src..src + band_w]);
            }
            let uv_base = fw * fh;
            for row in 0..band_h / 2 {
                let dst = uv_base
                    + (usize::try_from(band.y).expect("y") / 2 + row) * fw
                    + usize::try_from(band.x).expect("x");
                let src = band_w * band_h + row * band_w;
                frame[dst..dst + band_w].copy_from_slice(&data[src..src + band_w]);
            }
        }
    }
    // 抽出原矩形（Y 平面 + UV 平面），布局与输入 `nv12` 完全一致。
    let rw = usize::try_from(width).expect("宽");
    let rh = usize::try_from(height).expect("高");
    let rx = usize::try_from(x).expect("x");
    let ry = usize::try_from(y).expect("y");
    let mut extracted = Vec::with_capacity(rw * rh * 3 / 2);
    for row in 0..rh {
        let start = (ry + row) * fw + rx;
        extracted.extend_from_slice(&frame[start..start + rw]);
    }
    let uv_base = fw * fh;
    for row in 0..rh / 2 {
        let start = uv_base + (ry / 2 + row) * fw + rx;
        extracted.extend_from_slice(&frame[start..start + rw]);
    }
    extracted
}

/// 拆批必须**无缝、无重叠、无损**：把横条拼回目标帧缓冲后与原矩形逐字节相等。
#[test]
fn split_patch_bands_reconstruct_original() {
    let mut compressor = zstd::bulk::Compressor::new(PATCH_ZSTD_LEVEL).expect("压缩器");
    let original = pseudo_nv12(16, 16);
    let patches = CapturedPatches {
        display: 0,
        width: 64,
        height: 64,
        changed_permille: 0,
        rects: vec![ScreenPatch {
            x: 4,
            y: 6,
            width: 16,
            height: 16,
            nv12: original.clone(),
        }],
    };
    // 很小的单条上限：16×16 的 384 B 载荷必然被拆成多条横条。
    let messages =
        build_region_updates_with_cap(&mut compressor, 0, &patches, 0, 100).expect("应能拆批");
    assert!(
        messages.len() >= 2,
        "小上限下必须拆成多条消息，实得 {}",
        messages.len()
    );
    let rebuilt = reassemble_rect(&messages, 64, 64, 4, 6, 16, 16);
    assert_eq!(rebuilt, original, "横条拼回后必须与原矩形逐字节相等");
}

/// 单个矩形压缩后超过单条上限时必须**拆批而不是丢弃**：≥2 条消息、每条 ≤ 上限。
#[test]
fn oversized_single_patch_is_split_not_dropped() {
    let mut compressor = zstd::bulk::Compressor::new(PATCH_ZSTD_LEVEL).expect("压缩器");
    // 256×128 的伪随机 NV12 = 49152 B，超过 32 KiB 单条上限。
    let patches = CapturedPatches {
        display: 0,
        width: 256,
        height: 128,
        changed_permille: 20,
        rects: vec![ScreenPatch {
            x: 0,
            y: 0,
            width: 256,
            height: 128,
            nv12: pseudo_nv12(256, 128),
        }],
    };
    let messages =
        build_region_updates(&mut compressor, 0, &patches, 7_000).expect("拆批后应装得下");
    assert!(
        messages.len() >= 2,
        "超过单条上限的矩形必须拆成多条消息，实得 {}",
        messages.len()
    );
    let mut total = 0usize;
    for msg in &messages {
        let bytes = usize::try_from(region_update_bytes(msg)).expect("字节数");
        assert!(
            bytes <= PATCH_MESSAGE_MAX_BYTES,
            "单条消息 {bytes} B 超过上限 {PATCH_MESSAGE_MAX_BYTES} B"
        );
        total += bytes;
    }
    let sum_of_rects: usize = messages
        .iter()
        .map(|msg| match msg {
            SessionMessage::RegionUpdate { rects, .. } => {
                rects.iter().map(|rect| rect.data.len()).sum()
            }
            _ => 0,
        })
        .sum();
    assert_eq!(total, sum_of_rects, "总量必须等于各条消息之和");
    assert!(total <= PATCH_MAX_TICK_BYTES, "总字节应落在单拍预算内");
}

/// 拆出来的所有横条：偶数几何、x/width 与原矩形一致、按顺序无缝覆盖原高度。
#[test]
fn bands_have_even_geometry() {
    let mut compressor = zstd::bulk::Compressor::new(PATCH_ZSTD_LEVEL).expect("压缩器");
    let (x, y, width, height) = (8_u32, 10_u32, 16_u32, 16_u32);
    let patches = CapturedPatches {
        display: 0,
        width: 64,
        height: 64,
        changed_permille: 0,
        rects: vec![ScreenPatch {
            x,
            y,
            width,
            height,
            nv12: pseudo_nv12(width, height),
        }],
    };
    let messages =
        build_region_updates_with_cap(&mut compressor, 0, &patches, 0, 100).expect("应能拆批");
    let bands: Vec<&RegionRect> = messages
        .iter()
        .flat_map(|msg| match msg {
            SessionMessage::RegionUpdate { rects, .. } => rects.iter(),
            _ => panic!("应为 RegionUpdate"),
        })
        .collect();
    assert!(bands.len() >= 2, "小上限下应拆出多条横条");
    let mut expected_y = y;
    for band in &bands {
        assert_eq!(band.x, x, "横条的 x 必须与原矩形一致");
        assert_eq!(band.width, width, "横条的 width 必须与原矩形一致");
        assert!(
            band.y.is_multiple_of(2),
            "横条 y 必须是偶数，实得 {}",
            band.y
        );
        assert!(
            band.height.is_multiple_of(2),
            "横条 height 必须是偶数，实得 {}",
            band.height
        );
        assert!(band.height >= 2, "横条至少 2 行");
        assert_eq!(band.y, expected_y, "横条必须首尾相接（无缝、无重叠）");
        expected_y += band.height;
    }
    assert_eq!(expected_y, y + height, "横条必须恰好覆盖原矩形的高度");
}

/// 进入判据必须**连续**低活跃；一帧高活跃把计数清零。
#[test]
fn patch_mode_entry_needs_consecutive_quiet_captures() {
    let mut mode = PatchMode::new();
    let now = Instant::now();
    // 旧门槛（3 拍）必须**不再**足以进入：真机上它把每次 100 ms 的短暂安静都当成静止
    // 桌面，64 秒进入 21 次、IDR 占 43% 字节（见 [`PATCH_ENTER_TICKS`]）。
    for _ in 0..3 {
        assert!(
            !mode.observe_video(PATCH_ENTER_PERMILLE, now),
            "3 拍安静不该再触发进入（真实门槛是 {PATCH_ENTER_TICKS} 拍）"
        );
    }
    // 一帧高活跃打断连续计数。
    assert!(!mode.observe_video(PATCH_ENTER_PERMILLE + 1, now));
    for _ in 0..PATCH_ENTER_TICKS - 1 {
        assert!(!mode.observe_video(PATCH_ENTER_PERMILLE, now));
    }
    assert!(
        mode.observe_video(PATCH_ENTER_PERMILLE, now),
        "连续 {PATCH_ENTER_TICKS} 次低活跃才应请求基准帧"
    );
    assert!(
        mode.base_pending == Some(BaseKind::Enter),
        "连续 {PATCH_ENTER_TICKS} 拍安静后应请求进入基准帧"
    );
    // 已在等待基准帧时不重复触发。
    assert!(!mode.observe_video(0, now));
    assert_eq!(mode.mode, ScreenMode::Video, "基准未发出前不得切模式");
}

/// 退出后的重入冷却：冷却期内连续安静也不进入，冷却结束才重新累计。
#[test]
fn patch_reentry_respects_holdoff() {
    let mut mode = PatchMode::new();
    let t0 = Instant::now();
    // 一次「长命」补丁会话（≥ 2 × 短会话阈值）：退避归零回基础冷却。
    mode.mode = ScreenMode::Patches;
    mode.entered_at = Some(t0);
    let exited = t0 + PATCH_SHORT_SESSION * 2;
    mode.exit(PatchExitReason::Activity, exited);
    assert_eq!(mode.holdoff_backoff, PATCH_REENTRY_HOLDOFF);
    assert!(mode.entered_at.is_none(), "退出后必须清掉存活计时");
    let holdoff = exited + PATCH_REENTRY_HOLDOFF;
    // 冷却期内喂再多安静拍也不得触发（`enter_streak` 每拍被清零）。
    for tick in 0..14_u32 {
        let at = exited + Duration::from_millis(333) * tick;
        assert!(at < holdoff, "构造的采样点必须落在冷却期内");
        assert!(
            !mode.observe_video(0, at),
            "冷却期内第 {tick} 拍不得进入补丁模式"
        );
    }
    // 冷却结束后需要重新凑满 PATCH_ENTER_TICKS 个安静拍。
    for tick in 0..PATCH_ENTER_TICKS - 1 {
        assert!(!mode.observe_video(0, holdoff + Duration::from_millis(33) * tick));
    }
    assert!(
        mode.observe_video(
            0,
            holdoff + Duration::from_millis(33) * (PATCH_ENTER_TICKS - 1)
        ),
        "冷却结束且连续 {PATCH_ENTER_TICKS} 拍安静后应允许重新进入"
    );
}

/// 重入冷却按上一次补丁模式的**存活时长**指数退避，并在长命会话后归零。
///
/// 真机上「用户每隔几秒碰一下鼠标/键盘」会让补丁模式反复进入又立刻退出：固定冷却挡不住
/// 这种抖动，每次都要为进入付一张基准 IDR（平均 223 KB）。短命会话 5 → 10 → 20 秒
/// （[`PATCH_REENTRY_HOLDOFF_MAX`] 封顶），一旦撑过 2 × [`PATCH_SHORT_SESSION`] 就归零。
#[test]
fn patch_holdoff_backs_off_on_short_sessions_and_resets_on_long_ones() {
    assert_eq!(PATCH_REENTRY_HOLDOFF, Duration::from_secs(5));
    assert_eq!(PATCH_REENTRY_HOLDOFF_MAX, Duration::from_secs(20));
    assert_eq!(PATCH_SHORT_SESSION, Duration::from_secs(2));

    let mut mode = PatchMode::new();
    let t0 = Instant::now();
    // 存活 1.999 秒：算「短命」，冷却 5 → 10 → 20 → 封顶仍是 20。
    let short = PATCH_SHORT_SESSION
        .checked_sub(Duration::from_millis(1))
        .expect("短命阈值远大于 1 ms");
    for want in [
        Duration::from_secs(10),
        Duration::from_secs(20),
        PATCH_REENTRY_HOLDOFF_MAX,
    ] {
        mode.mode = ScreenMode::Patches;
        mode.entered_at = Some(t0);
        mode.exit(PatchExitReason::Activity, t0 + short);
        assert_eq!(mode.holdoff_backoff, want, "短命会话必须翻倍并封顶");
        assert_eq!(
            mode.holdoff_until,
            Some(t0 + short + want),
            "冷却按新退避设置"
        );
    }
    // 存活落在 [2s, 4s)：既不算抖动、也还没证明「真静下来了」——退避保持不动。
    let borderline = (PATCH_SHORT_SESSION * 2)
        .checked_sub(Duration::from_millis(1))
        .expect("两倍阈值远大于 1 ms");
    mode.mode = ScreenMode::Patches;
    mode.entered_at = Some(t0);
    mode.exit(PatchExitReason::Activity, t0 + borderline);
    assert_eq!(
        mode.holdoff_backoff, PATCH_REENTRY_HOLDOFF_MAX,
        "中间时长不该让退避回落"
    );
    // 存活 ≥ 2 × 阈值：退避归零回基础冷却。
    mode.mode = ScreenMode::Patches;
    mode.entered_at = Some(t0);
    mode.exit(PatchExitReason::Activity, t0 + PATCH_SHORT_SESSION * 2);
    assert_eq!(mode.holdoff_backoff, PATCH_REENTRY_HOLDOFF);
    assert_eq!(
        mode.holdoff_until,
        Some(t0 + PATCH_SHORT_SESSION * 2 + PATCH_REENTRY_HOLDOFF)
    );
}

/// 退出原因字符串是现场排查入口：取值必须稳定（日志/统计靠它做 grep 与分桶）。
#[test]
fn patch_exit_reasons_have_stable_strings() {
    for (reason, want) in [
        (PatchExitReason::Activity, "activity"),
        (PatchExitReason::Rects, "rects"),
        (PatchExitReason::Budget, "budget"),
        (PatchExitReason::StagingFull, "staging_full"),
        (PatchExitReason::StagingAge, "staging_age"),
        (PatchExitReason::NoPatches, "no_patches"),
        (PatchExitReason::SizeMismatch, "size_mismatch"),
        (PatchExitReason::RebaseTimeout, "rebase_timeout"),
        (PatchExitReason::Reconfigure, "reconfigure"),
    ] {
        assert_eq!(reason.as_str(), want);
        assert_eq!(reason.to_string(), want, "Display 必须与 as_str 同值");
    }
}

/// 回归：`NoPatches`（窗口还原等大面积重绘）退出**不翻退避**、冷却固定为基础 5 s，
/// 既避免被 20 s 锁在整帧保活路径上，也避免无冷却时的百毫秒级进入/退出抖动循环。
#[test]
fn no_patches_exit_is_not_penalized_with_holdoff() {
    assert!(!PatchExitReason::NoPatches.penalizes_reentry());
    let mut mode = PatchMode::new();
    let t0 = std::time::Instant::now();
    // 连续两次短命进入（各 300 ms）后都以 NoPatches 退出：退避保持基础值（不升级），
    // 冷却固定为基础值 5 s（不是 10/20 s，也不是 0 导致百毫秒级抖动重入）。
    for _ in 0..2 {
        mode.mode = ScreenMode::Patches;
        mode.entered_at = Some(t0);
        mode.exit(PatchExitReason::NoPatches, t0 + Duration::from_millis(300));
        assert_eq!(mode.mode, ScreenMode::Video);
        assert_eq!(
            mode.holdoff_until,
            Some(t0 + Duration::from_millis(300) + PATCH_REENTRY_HOLDOFF),
            "NoPatches 退出冷却固定为基础值"
        );
        assert_eq!(
            mode.holdoff_backoff, PATCH_REENTRY_HOLDOFF,
            "NoPatches 不得把退避指数翻倍"
        );
    }
}

/// 出码窗口换算：累计字节差按**实际间隔**归一，间隔为 0 时不除零。
#[test]
fn window_kbps_converts_bytes_over_actual_elapsed() {
    // 1 秒内多出 125 000 B → 1000 kbps（125000 × 8 / 1000 ms）。
    assert_eq!(window_kbps(0, 125_000, Duration::from_secs(1)), 1000);
    // 500 ms 内多出 62 500 B → 同样 1000 kbps（按实际间隔归一，不是按固定 1 s）。
    assert_eq!(
        window_kbps(10_000, 72_500, Duration::from_millis(500)),
        1000
    );
    // 计数未增长 → 0。
    assert_eq!(window_kbps(4096, 4096, Duration::from_secs(1)), 0);
    // 极端：间隔为 0 不得 panic/除零（`kbps_from_bytes` 以 max(1 ms) 兜底）。
    assert_eq!(window_kbps(0, 0, Duration::ZERO), 0);
    assert!(window_kbps(0, 1000, Duration::ZERO) > 0);
    // 计数器回绕/异常：饱和到 0 而不是巨大值。
    assert_eq!(window_kbps(500, 100, Duration::from_secs(1)), 0);
    // 计量器本身：累加与读取口径一致。
    let meter = ScreenSendMeter::new();
    meter.add_bytes(4096);
    meter.add_bytes(1024);
    assert_eq!(meter.total_bytes(), 5120);
}

/// 补丁带宽兜底：单批超一个窗口预算直接拒绝；窗口到点时按实际出码码率判定。
#[test]
fn patch_bandwidth_guard_rejects_over_budget_windows() {
    let t0 = Instant::now();
    let budget = 1000_u32; // kbps → 一个窗口 125_000 B
    let mut mode = PatchMode::new();
    mode.patch_window_start = t0;
    mode.patch_window_bytes = 0;
    // 单批就超过一个窗口的预算：拒绝（防止一个巨大补丁打满链路）。
    assert!(!mode.admit_patch_bytes(200_000, t0, budget));
    // 正常批次：接受并累计。
    assert!(mode.admit_patch_bytes(60_000, t0 + Duration::from_millis(10), budget));
    assert!(mode.admit_patch_bytes(60_000, t0 + Duration::from_millis(20), budget));
    // 窗口到点：120 KB / 1.01s ≈ 950 kbps < 1000 → 接受并重置窗口。
    let t1 = t0 + Duration::from_secs(1) + Duration::from_millis(10);
    assert!(mode.admit_patch_bytes(10_000, t1, budget));
    // 下一个窗口累计 190 KB / ~1.04s ≈ 1461 kbps > 1000 → 拒绝。
    assert!(mode.admit_patch_bytes(60_000, t1 + Duration::from_millis(10), budget));
    assert!(mode.admit_patch_bytes(60_000, t1 + Duration::from_millis(20), budget));
    assert!(mode.admit_patch_bytes(60_000, t1 + Duration::from_millis(30), budget));
    let t2 = t1 + Duration::from_secs(1) + Duration::from_millis(50);
    assert!(
        !mode.admit_patch_bytes(0, t2, budget),
        "上一窗口出码超过预算时必须回全帧"
    );
}

/// 补丁目标尺寸必须与视频路径的**双重换算**一致（先按 `max_width` 封顶，再乘 scale）。
///
/// 这条锁住的是 4K + 非 1.0 缩放的错位：直接用「原始宽 × scale 再封顶」会得到
/// 1920×1080，而视频路径得到 960×540，控制端会因尺寸不符拒绝所有补丁。
#[test]
fn encode_target_dims_matches_the_video_path_double_step() {
    assert_eq!(
        encode_target_dims(1920, 1080, 1.0, MAX_ENCODE_WIDTH),
        (1920, 1080)
    );
    assert_eq!(
        encode_target_dims(1920, 1080, 0.5, MAX_ENCODE_WIDTH),
        (960, 540)
    );
    // 4K：先封顶到 1920×1080，再乘 scale。
    assert_eq!(
        encode_target_dims(3840, 2160, 1.0, MAX_ENCODE_WIDTH),
        (1920, 1080)
    );
    assert_eq!(
        encode_target_dims(3840, 2160, 0.5, MAX_ENCODE_WIDTH),
        (960, 540)
    );
    assert_eq!(
        encode_target_dims(3840, 2160, 0.75, MAX_ENCODE_WIDTH),
        (1440, 810)
    );
    // 超宽屏（5120）：同样先封顶。
    assert_eq!(
        encode_target_dims(5120, 2880, 0.5, MAX_ENCODE_WIDTH),
        (960, 540)
    );
    // 原生分辨率：4K 原生保真；0.5 缩放仍得到 1920（与视频路径一致）。
    assert_eq!(
        encode_target_dims(3840, 2160, 1.0, NATIVE_MAX_ENCODE_WIDTH),
        (3840, 2160)
    );
    assert_eq!(
        encode_target_dims(3840, 2160, 0.5, NATIVE_MAX_ENCODE_WIDTH),
        (1920, 1080)
    );
}

/// 有效上限只对**硬件 H.264 + 显式开启**放宽；开了选项但只有 VP9 仍是 1920。
///
/// 这是「原生分辨率」的完整真值表：VP9 软件解 4K 的成本不允许被这个开关带进来。
#[test]
fn effective_max_encode_width_table() {
    assert_eq!(effective_max_encode_width(CodecId::H264, true), 3840);
    assert_eq!(effective_max_encode_width(CodecId::H265, true), 3840);
    assert_eq!(
        effective_max_encode_width(CodecId::Vp9, true),
        MAX_ENCODE_WIDTH
    );
    assert_eq!(
        effective_max_encode_width(CodecId::H264, false),
        MAX_ENCODE_WIDTH
    );
    assert_eq!(
        effective_max_encode_width(CodecId::H265, false),
        MAX_ENCODE_WIDTH
    );
    assert_eq!(
        effective_max_encode_width(CodecId::Vp9, false),
        MAX_ENCODE_WIDTH
    );
    assert_eq!(NATIVE_MAX_ENCODE_WIDTH, 3840);
}

/// 原生分辨率只按**显示器面积**放大码率上限：帧率/缩放原样，封顶 60 Mbps。
#[test]
fn native_resolution_scales_only_the_bitrate_ceiling() {
    let hd = EncodeOptions::default();
    // 4K 显示器：4 倍。
    let four_k = session_encode_options(hd, 4000);
    assert_eq!(
        four_k.target_bitrate_kbps,
        hd.target_bitrate_kbps * crate::screen::NATIVE_BITRATE_FACTOR
    );
    assert_eq!(four_k.max_fps, hd.max_fps, "帧率不动");
    assert!((four_k.scale - hd.scale).abs() < f32::EPSILON, "缩放不动");
    // 1080p 显示器（1000‰）：逐字段原样（开了原生开关也不凭空加码率）。
    assert_eq!(session_encode_options(hd, 1000), hd);
    // 2.5K：按像素数 1.78 倍。
    let qhd = session_encode_options(hd, 1777);
    assert_eq!(qhd.target_bitrate_kbps, 6000 * 1777 / 1000);
    // 各档位放大后都不越过封顶。
    for preset in crate::screen::QualityPreset::all() {
        let scaled = session_encode_options(preset.options(), 4000);
        assert_eq!(
            scaled.target_bitrate_kbps,
            (preset.options().target_bitrate_kbps * crate::screen::NATIVE_BITRATE_FACTOR)
                .min(crate::screen::NATIVE_MAX_BITRATE_KBPS)
        );
        assert!(scaled.target_bitrate_kbps <= crate::screen::NATIVE_MAX_BITRATE_KBPS);
    }
    // 非原生（`native_active == false`）恒 1000。
    assert_eq!(native_bitrate_permille(None, false), 1000);
    // 原生会话按**采集像素**放大：4K = 4000‰，1080p = 1000‰。
    //
    // macOS 的 `DisplayInfo` 是逻辑点（4K 屏报 1920×1080），所以引擎必须用
    // `ScreenSource::encode_pixels` 的物理尺寸，不能拿 `DisplayInfo` 算——否则
    // 原生 4K 只拿到 1080p 的码率。
    assert_eq!(native_bitrate_permille(Some((3840, 2160)), true), 4000);
    assert_eq!(native_bitrate_permille(Some((1920, 1080)), true), 1000);
    assert_eq!(native_bitrate_permille(Some((3840, 2160)), false), 1000);
}

/// `SetQuality` 换档时原生宽度只在「被控端允许 + 控制端显式选 `Native` 档」同时成立时
/// 放宽到 3840；未允许、选了其它档位或 VP9 路径都维持 1920（被控端只保留允许/上限）。
#[test]
fn set_quality_native_requires_allow_and_native_preset() {
    // 允许 + 显式选「原生」档 + 硬件 H.264 → 3840。
    assert_eq!(
        apply_set_quality(true, CodecId::H264, QualityPreset::Native),
        (NATIVE_MAX_ENCODE_WIDTH, true)
    );
    // 未允许：即便控制端选「原生」档也维持 1920。
    assert_eq!(
        apply_set_quality(false, CodecId::H264, QualityPreset::Native),
        (MAX_ENCODE_WIDTH, false)
    );
    // 允许但控制端选其它档位（Balanced）→ 仍 1920，被控端不得自作主张放宽。
    assert_eq!(
        apply_set_quality(true, CodecId::H264, QualityPreset::Balanced),
        (MAX_ENCODE_WIDTH, false)
    );
    // 允许 + 「原生」档但协商到 VP9（软件路径不受影响）→ 仍 1920。
    assert_eq!(
        apply_set_quality(true, CodecId::Vp9, QualityPreset::Native),
        (MAX_ENCODE_WIDTH, false)
    );
}

/// 调一次 [`handle_set_quality`]，返回新的 `(max_encode_width, native_active)`。
fn apply_set_quality(
    allow_native_resolution: bool,
    codec: CodecId,
    preset: QualityPreset,
) -> (u32, bool) {
    let mut cfg = config(pending_with("TOK"), RemoteMode::Control);
    cfg.allow_native_resolution = allow_native_resolution;
    let screen: Arc<dyn ScreenSource> = Arc::new(PatchyScreen::quiet());
    let mut max_encode_width = MAX_ENCODE_WIDTH;
    let mut native_active = false;
    let max_encode_width_shared = AtomicU32::new(max_encode_width);
    let mut rate = RateController::new(EncodeOptions::default());
    let mut encode = rate.current();
    let (queues, _rx) = OutboundQueues::new();
    let mut screen_mode = PatchMode::new();
    let mut patch_staging = PatchStaging::new();
    let mut force_keyframe = false;
    let (tick_tx, _tick_rx) = mpsc::channel(1);
    let mut capture_tick = CapturePacer::spawn(tick_tx);
    let mut next_capture_at = tokio::time::Instant::now();
    let displays = screen.displays();
    let display_id = displays.first().map_or(0, |d| d.id);
    handle_set_quality(
        preset,
        &cfg,
        codec,
        &mut max_encode_width,
        &mut native_active,
        &screen,
        &max_encode_width_shared,
        &mut rate,
        None,
        &mut encode,
        &queues,
        &mut screen_mode,
        &mut patch_staging,
        &mut force_keyframe,
        &mut capture_tick,
        &mut next_capture_at,
        &displays,
        display_id,
    );
    (max_encode_width, native_active)
}

/// 内容上限的面积倍数：1080p = 1000‰，4K = 4000‰，与编码尺寸同口径。
#[test]
fn content_area_permille_follows_encode_dimensions() {
    // 1080p 源、不缩放。
    assert_eq!(
        content_area_permille(1920, 1080, 1.0, MAX_ENCODE_WIDTH),
        1000
    );
    // 4K 源在原生上限下不缩放。
    assert_eq!(
        content_area_permille(3840, 2160, 1.0, NATIVE_MAX_ENCODE_WIDTH),
        4000
    );
    // 4K 源被默认 1920 上限封顶 → 仍是 1080p 的面积。
    assert_eq!(
        content_area_permille(3840, 2160, 1.0, MAX_ENCODE_WIDTH),
        1000
    );
    // QoS 降分辨率后面积按比例下降，但 setter 会钳到 ≥1000。
    assert_eq!(
        content_area_permille(3840, 2160, 0.75, NATIVE_MAX_ENCODE_WIDTH),
        2250
    );
}

/// 顺序不变量：基准帧**真正写出**后才进入补丁模式；等不到就放弃并清零计数。
#[test]
fn patch_mode_enters_only_after_base_frame_and_abandons_on_timeout() {
    let t0 = Instant::now();
    let mut mode = PatchMode::new();
    for _ in 0..PATCH_ENTER_TICKS {
        mode.observe_video(0, t0);
    }
    assert_eq!(mode.poll_base(false, t0 + Duration::from_millis(1)), None);
    assert_eq!(mode.mode, ScreenMode::Video, "基准未发出前不得切模式");
    assert_eq!(
        mode.poll_base(true, t0 + Duration::from_millis(2)),
        Some(BaseOutcome::Entered)
    );
    assert_eq!(mode.mode, ScreenMode::Patches);
    assert!(mode.last_patch_sent.is_some(), "进入时保活计时从此刻起算");
    assert!(
        mode.entered_at.is_some(),
        "进入时必须记下存活计时（退出时据此决定冷却退避）"
    );

    // 超时路径：基准迟迟发不出去（例如出站队列被背压卡住）。
    let mut mode = PatchMode::new();
    for _ in 0..PATCH_ENTER_TICKS {
        mode.observe_video(0, t0);
    }
    assert_eq!(
        mode.poll_base(false, t0 + PATCH_BASE_TIMEOUT),
        Some(BaseOutcome::EntryAbandoned)
    );
    assert_eq!(mode.mode, ScreenMode::Video);
    assert_eq!(mode.enter_streak, 0, "放弃后连续计数必须清零");
}

/// **关键帧请求不再退出补丁模式**：它只重设基准，且重设期间采集切回全帧。
///
/// 真机回归就是这一条：`exit_patch_mode(KeyframeRequest)` 把控制器侧的一次丢帧放大成
/// 「退出 + 10–20 s 冷却」，5 次进入里 3 次这么被打断（存活 38/203/292 ms），补丁占比
/// 从 28% 掉到 2%。
#[test]
fn keyframe_request_rebases_the_patch_base_without_leaving_the_mode() {
    let t0 = Instant::now();
    let mut mode = PatchMode::new();
    // 先把状态机推进到「已在补丁模式里。」中途经过一次进入基准。
    for _ in 0..PATCH_ENTER_TICKS {
        mode.observe_video(0, t0);
    }
    assert_eq!(
        mode.poll_base(true, t0 + Duration::from_millis(1)),
        Some(BaseOutcome::Entered)
    );
    let entered_at = mode.entered_at.expect("进入时记存活起点");
    assert!(mode.captures_patches(), "基准写出后采集应走补丁路径");

    // 控制器要 IDR：请求重设基准。
    assert!(mode.begin_rebase(t0 + Duration::from_millis(100)));
    assert_eq!(mode.mode, ScreenMode::Patches, "重设期间**仍是**补丁模式");
    assert!(
        !mode.captures_patches(),
        "重设期间采集必须切回全帧——基准帧只能由编码器产出"
    );
    // 重设请求不能被重复触发（那张 IDR 已经在路上）。
    assert!(!mode.begin_rebase(t0 + Duration::from_millis(120)));
    // 基准还没写出：继续等，不改模式。
    assert_eq!(mode.poll_base(false, t0 + Duration::from_millis(200)), None);
    // 基准写出 → 留在补丁模式、不进冷却、存活起点不被重置。
    assert_eq!(
        mode.poll_base(true, t0 + Duration::from_millis(300)),
        Some(BaseOutcome::Rebased)
    );
    assert_eq!(mode.mode, ScreenMode::Patches);
    assert!(mode.captures_patches(), "重设完成后立刻恢复补丁采集");
    assert_eq!(mode.entered_at, Some(entered_at), "存活起点不得被重设改写");
    assert!(
        mode.holdoff_until.is_none(),
        "重设基准绝不能让静止桌面进入重入冷却"
    );

    // 重设超时（IDR 一秒都没写进画面队列）才回全帧，且这条退出**不**罚冷却。
    let mut mode = PatchMode::new();
    for _ in 0..PATCH_ENTER_TICKS {
        mode.observe_video(0, t0);
    }
    mode.poll_base(true, t0 + Duration::from_millis(1));
    assert!(mode.begin_rebase(t0 + Duration::from_millis(2)));
    assert_eq!(
        mode.poll_base(false, t0 + Duration::from_millis(2) + PATCH_BASE_TIMEOUT),
        Some(BaseOutcome::RebaseAbandoned)
    );
    mode.exit(
        PatchExitReason::RebaseTimeout,
        t0 + Duration::from_millis(3),
    );
    assert_eq!(mode.mode, ScreenMode::Video);
    assert!(
        mode.holdoff_until.is_none(),
        "重设超时是链路瞬时拥塞，不是自抖动：不该冷却"
    );
    assert_eq!(
        mode.holdoff_backoff, PATCH_REENTRY_HOLDOFF,
        "非自抖动的退出也不该把退避翻倍"
    );
}

/// 退避只惩罚**自抖动**，且非自抖动的退出连冷却都不设。
#[test]
fn reentry_holdoff_penalises_only_self_jitter() {
    let t0 = Instant::now();
    // 内容自己抖：Activity 退避、设冷却。
    let mut mode = PatchMode::new();
    mode.mode = ScreenMode::Patches;
    mode.entered_at = Some(t0);
    mode.exit(PatchExitReason::Activity, t0 + Duration::from_millis(100));
    assert_eq!(mode.holdoff_backoff, Duration::from_secs(10));
    assert_eq!(
        mode.holdoff_until,
        Some(t0 + Duration::from_millis(100) + Duration::from_secs(10))
    );

    // 同一次短会话，若退出原因是几何/参考链重建：不翻倍、也不设冷却。
    let mut mode = PatchMode::new();
    mode.mode = ScreenMode::Patches;
    mode.entered_at = Some(t0);
    mode.exit(
        PatchExitReason::Reconfigure,
        t0 + Duration::from_millis(100),
    );
    assert_eq!(
        mode.holdoff_backoff, PATCH_REENTRY_HOLDOFF,
        "用户换显示器/画质不该被当成补丁抖动"
    );
    assert!(
        mode.holdoff_until.is_none(),
        "重建类退出后应立刻允许重新进入（迟滞已由连续安静拍提供）"
    );

    // 长命会话的退避归零对两类退出都成立。
    let mut mode = PatchMode::new();
    mode.holdoff_backoff = PATCH_REENTRY_HOLDOFF_MAX;
    mode.mode = ScreenMode::Patches;
    mode.entered_at = Some(t0);
    mode.exit(PatchExitReason::Reconfigure, t0 + PATCH_SHORT_SESSION * 2);
    assert_eq!(mode.holdoff_backoff, PATCH_REENTRY_HOLDOFF);
}

/// 退出补丁模式后的**周期 IDR 兜底**必须滞后：补丁期间 `last_keyframe_us` 不推进。
#[test]
fn periodic_keyframe_is_suppressed_right_after_a_patch_session() {
    let t0 = Instant::now();
    let mut mode = PatchMode::new();
    assert!(!mode.recently_exited(PERIODIC_KEYFRAME_INTERVAL, t0));

    mode.mode = ScreenMode::Patches;
    mode.entered_at = Some(t0);
    let exited = t0 + Duration::from_secs(30);
    mode.exit(PatchExitReason::Activity, exited);
    assert!(
        mode.recently_exited(PERIODIC_KEYFRAME_INTERVAL, exited + Duration::from_secs(1)),
        "刚退出补丁模式时不得立刻插周期 IDR（退出后的第一帧 P 帧就够）"
    );
    assert!(!mode.recently_exited(
        PERIODIC_KEYFRAME_INTERVAL,
        exited + PERIODIC_KEYFRAME_INTERVAL
    ));
}

/// 周期兜底 IDR 的判定：GDR 生效时必须抑制；无 GDR 时按 10 s 间隔到期。
#[test]
fn periodic_keyframe_due_respects_intra_refresh_and_guards() {
    let interval = 10_000_000_u64;
    // 无 GDR：距上个关键帧 ≥10 s → 到期。
    assert!(periodic_keyframe_due(
        true, false, false, false, 1_000_000, 11_500_000, interval
    ));
    // 启用 GDR：同样的时间/模式也绝不发周期 IDR。
    assert!(!periodic_keyframe_due(
        true, false, false, true, 1_000_000, 60_000_000, interval
    ));
    // 未到间隔、无关键帧记录、非 Video 模式、刚退出补丁、已有待发关键帧：都不发。
    assert!(!periodic_keyframe_due(
        true, false, false, false, 1_000_000, 5_000_000, interval
    ));
    assert!(!periodic_keyframe_due(
        true, false, false, false, 0, 60_000_000, interval
    ));
    assert!(!periodic_keyframe_due(
        false, false, false, false, 1_000_000, 60_000_000, interval
    ));
    assert!(!periodic_keyframe_due(
        true, false, true, false, 1_000_000, 60_000_000, interval
    ));
    assert!(!periodic_keyframe_due(
        true, true, false, false, 1_000_000, 60_000_000, interval
    ));
}

/// 造一条补丁消息：`seed` 写进 `data`，便于断言暂存区/投递的 FIFO 顺序。
fn patch_message(seed: u8, bytes: usize) -> SessionMessage {
    SessionMessage::RegionUpdate {
        display: 0,
        width: 32,
        height: 24,
        rects: vec![RegionRect {
            x: 0,
            y: 0,
            width: 16,
            height: 16,
            flags: 0,
            data: vec![seed; bytes],
        }],
        capture_ts_us: 0,
    }
}

/// 取回 [`patch_message`] 写进去的 `seed`。
fn patch_seed(frame: &SessionFrame) -> u8 {
    match &frame.message {
        SessionMessage::RegionUpdate { rects, .. } => {
            rects.first().map_or(u8::MAX, |rect| rect.data[0])
        }
        other => panic!("期望 RegionUpdate，实得 {other:?}"),
    }
}

/// 暂存区**跨拍续投且严格 FIFO**：队满时一条都不丢，投出一部分后仍保持原序。
///
/// 这是「补丁绝不丢」的核心断言：丢了控制端合成缓冲会永久缺一块（直到下一个 IDR）。
#[test]
fn patch_staging_drains_fifo_across_capture_ticks() {
    let t0 = Instant::now();
    let mut staging = PatchStaging::new();
    // 两拍：A 批 2 条、B 批 2 条，按采集顺序进区。
    assert!(staging.push_batch(vec![patch_message(1, 100), patch_message(2, 100)], t0));
    assert!(staging.push_batch(
        vec![patch_message(3, 100), patch_message(4, 100)],
        t0 + Duration::from_millis(33)
    ));
    assert_eq!(staging.bytes(), 400);

    // 第一拍：画面队列只剩 1 个空位 → 只投出 A 批首条，其余留在暂存区。
    let mut sent: Vec<u8> = Vec::new();
    let count = staging
        .drain(|frame, _bytes| {
            if !sent.is_empty() {
                return Ok(Some(frame));
            }
            sent.push(patch_seed(&frame));
            Ok(None)
        })
        .expect("写任务仍在");
    assert_eq!(count, 1);
    assert_eq!(sent, vec![1]);
    assert_eq!(staging.bytes(), 300, "投出的字节必须从暂存区扣掉");
    assert!(
        staging.partial(),
        "A 批首条已发出、其余仍滞留 ⇒ 半批（退出时需要 IDR 修复）"
    );

    // 第二拍：多腾出三个空位 → 严格按 FIFO 续投，不越过、不重排。
    let mut sent: Vec<u8> = Vec::new();
    staging
        .drain(|frame, _bytes| {
            if sent.len() >= 3 {
                return Ok(Some(frame));
            }
            sent.push(patch_seed(&frame));
            Ok(None)
        })
        .expect("写任务仍在");
    assert_eq!(sent, vec![2, 3, 4], "续投必须保持采集顺序");
    assert!(!staging.partial(), "整批都投出后不再是半批");
    assert!(staging.is_empty());
    assert_eq!(staging.bytes(), 0);
}

/// 暂存区满 → **整批拒收**（调用方据此退出补丁模式）；空暂存区总能接下一整拍。
#[test]
fn patch_staging_rejects_a_batch_when_full() {
    let t0 = Instant::now();
    let mut staging = PatchStaging::new();
    let half = PATCH_STAGING_MAX_BYTES / 2;
    assert!(staging.push_batch(vec![patch_message(1, half)], t0));
    assert!(staging.push_batch(vec![patch_message(2, half)], t0));
    assert_eq!(staging.bytes(), PATCH_STAGING_MAX_BYTES, "恰好顶到上限");
    // 再来一批（哪怕只有 1 字节）：装不下就整批拒收，暂存区原样不动。
    assert!(
        !staging.push_batch(vec![patch_message(3, 1)], t0),
        "超上限必须拒收，调用方据此退出补丁模式"
    );
    assert_eq!(
        staging.bytes(),
        PATCH_STAGING_MAX_BYTES,
        "拒收不得改动暂存区"
    );
    // 空暂存区总能接下**一整拍**（单拍上限 = 暂存区上限）：否则补丁会永远进不来。
    staging.clear();
    assert!(staging.push_batch(vec![patch_message(4, PATCH_STAGING_MAX_BYTES)], t0));
}

/// 滞留判定按**头部**那条的入区时刻算：未到上限不退出，到点即退出。
#[test]
fn patch_staging_aborts_only_after_the_age_limit() {
    let t0 = Instant::now();
    let mut staging = PatchStaging::new();
    assert!(!staging.over_age(t0), "空暂存区不超龄");
    assert!(staging.push_batch(vec![patch_message(1, 10)], t0));
    assert!(
        !staging.over_age(t0 + PATCH_STAGING_MAX_AGE.saturating_sub(Duration::from_millis(1))),
        "差 1 ms 不该退出"
    );
    assert!(staging.over_age(t0 + PATCH_STAGING_MAX_AGE), "到点即超龄");

    // 头部投出后滞留时长从**新的头部**重新起算（它入区更晚）。
    let later = t0 + PATCH_STAGING_MAX_AGE / 2;
    assert!(staging.push_batch(vec![patch_message(2, 10)], later));
    let mut budget = 1_u32;
    staging
        .drain(|frame, _bytes| {
            if budget == 0 {
                return Ok(Some(frame));
            }
            budget -= 1;
            Ok(None)
        })
        .expect("写任务仍在");
    assert!(
        !staging.over_age(t0 + PATCH_STAGING_MAX_AGE),
        "新头部只滞留了半个上限"
    );
    assert!(staging.over_age(later + PATCH_STAGING_MAX_AGE));
}

/// 去重闸门：IDR 在途、刚写出、或已有待发 IDR 时吸收；其余一律放行。
#[test]
fn keyframe_request_dedup_absorbs_in_flight_and_recent_ids() {
    let window_us = u64::try_from(KEYFRAME_DEDUP_WINDOW.as_micros()).expect("窗口是微秒级");
    let now = 10_000_000_u64;
    // 有 IDR 在途（编码/画面队列/写线途中）：吸收。
    assert!(keyframe_request_is_redundant(false, 1, 0, now));
    // 刚写出（窗口内）：吸收。
    assert!(keyframe_request_is_redundant(
        false,
        0,
        now - window_us + 1,
        now
    ));
    // 已经有一个待发的 IDR（force_keyframe 还没被编码任务消费）：吸收。
    assert!(keyframe_request_is_redundant(true, 0, 0, now));
    // 恰好到达窗口边界：不再吸收。
    assert!(!keyframe_request_is_redundant(
        false,
        0,
        now - window_us,
        now
    ));
    // 从没写过 IDR、也没有在途：必须放行，否则会话早期的请求会被饿死。
    assert!(!keyframe_request_is_redundant(false, 0, 0, now));

    // 窗口只兜「IDR 刚写完、控制器对同一事件的请求才到」的竞态：必须短于控制器
    // `KeyframeGate` 的重试间隔（`KEYFRAME_REQUEST_INTERVAL` = 400 ms）——否则丢帧事件
    // 之后的第一或第二次请求会被误吸收，恢复被拖到 0.4–1.6 s 后（2026-12-16 真机复现）。
    assert!(
        KEYFRAME_DEDUP_WINDOW <= Duration::from_millis(300),
        "窗口过长会把丢帧后的合法恢复请求当成重复吸收"
    );
    // 但也不能为 0：IDR 写完与「对同一事件、已在路上的请求」之间需要一个几十毫秒的
    // 吸收窗，否则每次都会为同一幅画面多编一张 IDR。
    assert!(
        KEYFRAME_DEDUP_WINDOW >= Duration::from_millis(100),
        "窗口过短就挡不住与刚写出的 IDR 抢跑的重复请求"
    );
}

/// IDR 在途计数：承诺/销账配对、写完记时间戳；RAII 守卫在没交接时自动销账。
#[test]
fn idr_tracker_balances_commit_release_and_records_write() {
    let tracker = IdrTracker::new();
    assert_eq!(tracker.in_flight(), 0);
    assert_eq!(tracker.last_written_us(), 0, "还没写过 IDR");

    {
        let guard = IdrInFlight::begin(Arc::clone(&tracker));
        assert_eq!(tracker.in_flight(), 1, "承诺编码就要立刻登记在途");
        // 没走到 `handoff` 就离开作用域（编码失败/空包）：必须自动销账，否则后续请求
        // 会被永久吸收。
        drop(guard);
    }
    assert_eq!(tracker.in_flight(), 0);

    let guard = IdrInFlight::begin(Arc::clone(&tracker));
    assert_eq!(tracker.in_flight(), 1);
    guard.handoff();
    assert_eq!(tracker.in_flight(), 1, "交接后由写任务销账，期间仍算在途");
    tracker.on_idr_written(42);
    assert_eq!(tracker.in_flight(), 0);
    assert_eq!(tracker.last_written_us(), 42);
    // 编码器自发插 IDR 时写任务也会销账一次：不得把计数减成负数。
    tracker.on_idr_written(99);
    assert_eq!(tracker.in_flight(), 0);
    assert_eq!(tracker.last_written_us(), 99);
}

/// 输入触发采集的提前量：最多提前到「上一拍之后半个周期」，且不早于当前时刻。
///
/// 钉住三件事：① 还没采过时立刻采；② 刚采过时等半个周期（把相位等待从 `0..period`
/// 压到 `0..period/2`）；③ 距上一拍已超过半个周期时立刻采（不能把节拍推回过去）。
#[test]
fn input_capture_target_pulls_at_most_half_a_period_early() {
    // 会话循环用的是 `tokio::time::Instant`（测试模块里的 `Instant` 是 std 的那个，
    // 供其它用例直接构造 `PatchMode` 的时刻），这里必须用同一个类型。
    let now = tokio::time::Instant::now();
    let period = Duration::from_millis(33);
    assert_eq!(input_capture_target(now, None, period), now, "首拍立刻采");

    let last = now;
    assert_eq!(
        input_capture_target(now + Duration::from_millis(2), Some(last), period),
        last + period / 2,
        "刚采过 → 只等到半个周期"
    );
    assert_eq!(
        input_capture_target(now + Duration::from_millis(20), Some(last), period),
        now + Duration::from_millis(20),
        "已超过半个周期 → 立刻采，不把目标时刻推到过去"
    );
}

/// 帧率被下调后，`next_capture_at` 必须与 `Sleep` 一起重排，否则输入提前采集会被丢弃。
///
/// 复现修复前的失败序列：上一拍 T，30 fps 时计划时刻 T+16 ms；QoS 把帧率降到 15
/// 并把下一拍重排到 T+16+66 ms。若计划时刻仍是陈旧的 T+16，输入到达时 `target`
/// （T+33）不早于它，提前采集被静默丢弃；同步之后才成立。
#[test]
fn input_pull_requires_a_synchronized_capture_deadline() {
    let t0 = tokio::time::Instant::now();
    let period = Duration::from_millis(66);
    let last = t0;
    let now = t0 + Duration::from_millis(17);
    // 同一时刻、同一输入：陈旧的计划时刻让提前采集失效。
    assert_eq!(
        input_capture_pull(now, Some(last), period, t0 + Duration::from_millis(16)),
        None,
        "陈旧的 next_capture_at 会让提前采集被静默丢弃"
    );
    // `schedule_capture` 同步之后（T+16 重排到 T+16+66），提前采集正常生效。
    let scheduled = t0 + Duration::from_millis(16) + period;
    assert_eq!(
        input_capture_pull(now, Some(last), period, scheduled),
        Some(t0 + Duration::from_millis(33)),
        "同步后应提前到上一拍后半个周期"
    );
}

/// 静止保活退避曲线：阈值前保持基础间隔，之后每 250 ms 翻倍，约 2.5 s 封顶到 1 s。
///
/// 锁住三件事：① 上限 1 s 给控制器 3 s 无帧看门狗留足 3 倍余量（否则静止画面会被判
/// 「无帧」→ 周期性 IDR，反而更糟）；② 阶梯是渐变而非 1.5 s 处阶跃；③ `base == 0` /
/// `max <= base` 的既有语义不退避。
#[test]
fn idle_backoff_ramps_keepalive_interval_to_the_cap() {
    let base = UNCHANGED_RESEND_INTERVAL;
    let max = IDLE_UNCHANGED_RESEND_MAX;
    assert_eq!(base, Duration::from_millis(66));
    assert_eq!(max, Duration::from_millis(1000));
    assert!(
        IDLE_BACKOFF_AFTER < Duration::from_secs(3),
        "退避阈值必须早于控制器 3 s 无帧看门狗"
    );
    assert!(
        max * 3 <= Duration::from_secs(3),
        "退避上限必须给控制器 3 s 无帧看门狗留足相位余量"
    );
    // 阈值内（含恰好 1.5 s）保持基础间隔。
    for idle_ms in [0_u64, 66, 900, 1499, 1500] {
        assert_eq!(
            effective_resend_interval(base, max, Duration::from_millis(idle_ms)),
            base,
            "静止 {idle_ms} ms（≤ IDLE_BACKOFF_AFTER）不应退避"
        );
    }
    // 阶梯：每 250 ms 翻倍，2.5 s 封顶 1 s，之后不再增长。
    let steps: [(u64, u64); 7] = [
        (1750, 132),
        (1999, 132),
        (2000, 264),
        (2250, 528),
        (2499, 528),
        (2500, 1000),
        (3_600_000, 1000),
    ];
    for (idle_ms, want_ms) in steps {
        assert_eq!(
            effective_resend_interval(base, max, Duration::from_millis(idle_ms)),
            Duration::from_millis(want_ms),
            "静止 {idle_ms} ms 的生效保活间隔"
        );
    }
    // 既有语义不退避：`base == 0`（测试锁「每拍都补编」）恒为 0；`max <= base` 原样返回。
    assert_eq!(
        effective_resend_interval(Duration::ZERO, max, Duration::from_secs(600)),
        Duration::ZERO,
        "unchanged_resend = 0 必须保持每拍补编"
    );
    let hour = Duration::from_secs(3600);
    assert_eq!(
        effective_resend_interval(hour, max, Duration::from_secs(600)),
        hour,
        "基础间隔已超过上限时不退避（也不缩短）"
    );
}

/// 支持补丁的假采集源：视频/补丁采集各自报告一个可调的活跃度，补丁采集返回一块固定脏矩形。
///
/// 活跃度做成原子变量是为了在会话**运行中**模拟「用户突然开始拖窗」：把它推到
/// [`PATCH_EXIT_PERMILLE`] 之上，下一次补丁采集就会走退出分支。
struct PatchyScreen {
    patch_calls: AtomicUsize,
    /// 视频采集报告的变化面积（千分比）。
    video_permille: AtomicU16,
    /// 补丁采集报告的变化面积（千分比）。
    patch_permille: AtomicU16,
}

impl PatchyScreen {
    /// 静桌面：两个路径都远低于进入门槛。
    fn quiet() -> Self {
        Self {
            patch_calls: AtomicUsize::new(0),
            video_permille: AtomicU16::new(8),
            patch_permille: AtomicU16::new(8),
        }
    }
}

impl ScreenSource for PatchyScreen {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![DisplayInfo {
            id: 0,
            width: 32,
            height: 24,
            name: "patchy".into(),
            primary: true,
        }]
    }

    fn capture(&self, display: u32) -> RemoteResult<RawFrame> {
        let mut frame = solid(display, 32, 24);
        frame.changed_permille = self.video_permille.load(Ordering::SeqCst);
        Ok(frame)
    }

    fn supports_patches(&self) -> bool {
        true
    }

    fn capture_patches(
        &self,
        display: u32,
        scale: f32,
        max_width: u32,
    ) -> RemoteResult<Option<CapturedPatches>> {
        self.patch_calls.fetch_add(1, Ordering::SeqCst);
        let (width, height) = encode_dimensions(32, 24, scale, max_width);
        Ok(Some(CapturedPatches {
            display,
            width,
            height,
            changed_permille: self.patch_permille.load(Ordering::SeqCst),
            rects: vec![ScreenPatch {
                x: 0,
                y: 0,
                width: 16,
                height: 16,
                nv12: vec![7u8; 16 * 16 * 3 / 2],
            }],
        }))
    }
}

/// 从对端读半边取下一条 `SessionMessage`（超时/断链即断言失败）。
async fn next_message(reader: &mut PeerRead) -> SessionMessage {
    tokio::time::timeout(WAIT, reader.next())
        .await
        .expect("等消息超时")
        .expect("流不应关闭")
        .expect("消息应可解码")
        .message
}

/// 补丁模式已关闭：低活跃 + H.264 + 采集源声明支持补丁，也必须一直发整帧视频
/// （不调用补丁采集、不发 `RegionUpdate`）；`RequestKeyframe` 仍补发全帧 IDR。
#[tokio::test]
async fn patch_mode_disabled_always_sends_full_frames() {
    let (a, b) = tokio::io::duplex(256 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let screen = Arc::new(PatchyScreen::quiet());
    let run_screen: Arc<dyn ScreenSource> = screen.clone();
    let (input, _input_rx) = RecordingInput::with_notify();
    let cancel = CancellationToken::new();

    let mut cfg = config(pending_with("TOK"), RemoteMode::Control);
    cfg.h264_encoder_factory = Some(Arc::new(FakeH264EncoderFactory::default()));
    let ctld = tokio::spawn(run_controlled(
        Box::new(b),
        cfg,
        run_screen,
        input,
        None,
        transfer_hub().0,
        cancel.clone(),
    ));
    // 声明支持 H.264（旧行为下这是补丁模式的前提）。
    let (mut peer_reader, mut peer_writer) =
        controller_peer_handshake_with(Box::new(a), &plan, "TOK", "sess-1", Some((true, true)))
            .await;

    // 收满 3 个视频包：会话首帧 IDR 后应持续整帧保活，绝不应出现 RegionUpdate。
    let mut keyframes = 0u32;
    let mut frames = 0u32;
    tokio::time::timeout(WAIT, async {
        loop {
            match next_message(&mut peer_reader).await {
                SessionMessage::VideoPacket { flags, .. } => {
                    if flags & VIDEO_FLAG_KEYFRAME != 0 {
                        keyframes += 1;
                    }
                    frames += 1;
                    if frames >= 3 {
                        return;
                    }
                }
                SessionMessage::RegionUpdate { .. } => {
                    panic!("补丁模式已关闭，不应发送 RegionUpdate");
                }
                _ => {}
            }
        }
    })
    .await
    .expect("补丁模式关闭后应持续收到整帧视频");
    assert!(keyframes >= 1, "会话首帧应为全帧 IDR");
    assert_eq!(
        screen.patch_calls.load(Ordering::SeqCst),
        0,
        "补丁模式已关闭，不应调用补丁采集"
    );

    // 控制器请求关键帧（参考丢失/队列溢出）→ 被控端补发一张全帧 IDR。
    // 先等过去重窗口，避免请求正好落在刚写出 IDR 的吸收窗内。
    tokio::time::sleep(KEYFRAME_DEDUP_WINDOW + Duration::from_millis(50)).await;
    peer_writer
        .send(SessionFrame::control(SessionMessage::RequestKeyframe {
            display: 0,
        }))
        .await
        .expect("发送关键帧请求应成功");
    let recovered = tokio::time::timeout(WAIT, async {
        loop {
            match next_message(&mut peer_reader).await {
                SessionMessage::VideoPacket { flags, .. } if flags & VIDEO_FLAG_KEYFRAME != 0 => {
                    return;
                }
                SessionMessage::RegionUpdate { .. } => {
                    panic!("补丁模式已关闭，不应发送 RegionUpdate");
                }
                _ => {}
            }
        }
    })
    .await;
    assert!(recovered.is_ok(), "RequestKeyframe 后必须重发一张全帧 IDR");

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, ctld)
        .await
        .expect("被控端应结束");
}

/// 补丁模式关闭后，静止桌面仍走整帧视频：首帧为 IDR、后续稳态为整帧 P 帧，
/// 且全程不触碰补丁采集/`RegionUpdate`。
#[tokio::test]
async fn disabled_patch_mode_keeps_a_full_frame_stream() {
    let (a, b) = tokio::io::duplex(256 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let screen = Arc::new(PatchyScreen::quiet());
    let run_screen: Arc<dyn ScreenSource> = screen.clone();
    let (input, _input_rx) = RecordingInput::with_notify();
    let cancel = CancellationToken::new();

    let mut cfg = config(pending_with("TOK"), RemoteMode::Control);
    cfg.h264_encoder_factory = Some(Arc::new(FakeH264EncoderFactory::default()));
    let ctld = tokio::spawn(run_controlled(
        Box::new(b),
        cfg,
        run_screen,
        input,
        None,
        transfer_hub().0,
        cancel.clone(),
    ));
    let (mut peer_reader, _peer_writer) =
        controller_peer_handshake_with(Box::new(a), &plan, "TOK", "sess-1", Some((true, true)))
            .await;

    // 首帧应为 IDR。
    let first_flags = tokio::time::timeout(WAIT, async {
        loop {
            match next_message(&mut peer_reader).await {
                SessionMessage::VideoPacket { flags, .. } => return flags,
                SessionMessage::RegionUpdate { .. } => {
                    panic!("补丁模式已关闭，不应发送 RegionUpdate");
                }
                _ => {}
            }
        }
    })
    .await
    .expect("会话首帧应为全帧视频");
    assert_ne!(
        first_flags & VIDEO_FLAG_KEYFRAME,
        0,
        "会话首帧必须是全帧 IDR"
    );

    // 静止桌面稳态下一帧应是普通 P 帧（整帧保活，不插 IDR）。
    let next_flags = tokio::time::timeout(WAIT, async {
        loop {
            match next_message(&mut peer_reader).await {
                SessionMessage::VideoPacket { flags, .. } => return flags,
                SessionMessage::RegionUpdate { .. } => {
                    panic!("补丁模式已关闭，不应发送 RegionUpdate");
                }
                _ => {}
            }
        }
    })
    .await
    .expect("静止画面应持续收到整帧保活视频包");
    assert_eq!(
        next_flags & VIDEO_FLAG_KEYFRAME,
        0,
        "静止桌面稳态应为普通 P 帧，不应插 IDR"
    );
    assert_eq!(
        screen.patch_calls.load(Ordering::SeqCst),
        0,
        "补丁模式已关闭，不应调用补丁采集"
    );

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, ctld)
        .await
        .expect("被控端应结束");
}

/// 「原生」档把上限切到最高码率 + 60 fps；启用网络流量限制后，持续严重拥塞 + 解码饱和的
/// QoS 反馈必须把生效值压到档位上限之下（不再像关闭开关时那样一律忽略）。
#[expect(
    clippy::too_many_lines,
    reason = "端到端 QoS 降档场景，拆开反而要把同一套会话夹具反复传参"
)]
#[tokio::test]
async fn native_quality_ceiling_with_qos_downshifts_under_congestion() {
    let (a, b) = tokio::io::duplex(256 * 1024);
    let plan = plan_controller_handshake("sess-1", "TOK", "111111111").expect("造握手材料");
    let screen = Arc::new(PatchyScreen::quiet());
    let run_screen: Arc<dyn ScreenSource> = screen.clone();
    let (input, _input_rx) = RecordingInput::with_notify();
    let cancel = CancellationToken::new();
    let log: EncodeLog = Arc::new(std::sync::Mutex::new(Vec::new()));

    let mut cfg = config(pending_with("TOK"), RemoteMode::Control);
    // 职责拆分：原生宽度还要被控端允许（控制端下方的 `SetQuality{Native}` 是显式请求）。
    cfg.allow_native_resolution = true;
    cfg.h264_encoder_factory = Some(Arc::new(FakeH264EncoderFactory {
        log: Some(Arc::clone(&log)),
    }));
    let ctld = tokio::spawn(run_controlled(
        Box::new(b),
        cfg,
        run_screen,
        input,
        None,
        transfer_hub().0,
        cancel.clone(),
    ));
    let (mut peer_reader, mut peer_writer) =
        controller_peer_handshake_with(Box::new(a), &plan, "TOK", "sess-1", Some((true, true)))
            .await;

    // 先收一帧，确认会话进入编码。
    tokio::time::timeout(WAIT, async {
        loop {
            if let SessionMessage::VideoPacket { .. } = next_message(&mut peer_reader).await {
                return;
            }
        }
    })
    .await
    .expect("应收到首帧全帧视频");

    // 切到「原生」档：上限应为 60 Mbps / 60 fps。
    peer_writer
        .send(SessionFrame::control(SessionMessage::SetQuality {
            preset: QualityPreset::Native,
        }))
        .await
        .expect("下发原生档应成功");
    tokio::time::timeout(WAIT, async {
        loop {
            if let SessionMessage::VideoPacket { .. } = next_message(&mut peer_reader).await {
                return;
            }
        }
    })
    .await
    .expect("切档后应收到新帧");
    {
        let recorded = log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let &(bitrate, fps, _) = recorded.last().expect("应已有编码记录");
        assert_eq!(
            bitrate,
            crate::screen::NATIVE_MAX_BITRATE_KBPS,
            "原生档应使用最高码率上限"
        );
        assert_eq!(fps, 60, "原生档帧率上限应为 60");
    }

    // 喂连续三条「严重拥塞 / 解码饱和」反馈：启用流量限制后必须触发降档。
    for _ in 0..3 {
        peer_writer
            .send(SessionFrame::control(SessionMessage::QosFeedback {
                rtt_ms: 5000,
                recv_kbps: 1,
                decode_ms: 500,
                backlog: 64,
                bw_kbps: 0,
                trend_permille: 0,
                trend_state: crate::session::QOS_TREND_NORMAL,
                loss_permille: 0,
            }))
            .await
            .expect("发送 QoS 反馈应成功");
        tokio::time::timeout(WAIT, async {
            loop {
                if let SessionMessage::VideoPacket { .. } = next_message(&mut peer_reader).await {
                    return;
                }
            }
        })
        .await
        .expect("应继续收到视频帧");
    }
    {
        let recorded = log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let recent: Vec<_> = recorded.iter().rev().take(3).copied().collect();
        assert_eq!(recent.len(), 3, "应至少有 3 帧编码记录");
        for &(bitrate, fps, _) in &recent {
            assert!(
                bitrate <= crate::screen::NATIVE_MAX_BITRATE_KBPS,
                "生效码率不得超过原生档上限（实得 {bitrate}）"
            );
            assert!(fps <= 60, "生效帧率不得超过原生档上限（实得 {fps}）");
        }
        assert!(
            recent
                .iter()
                .any(|&(bitrate, fps, _)| (bitrate, fps)
                    != (crate::screen::NATIVE_MAX_BITRATE_KBPS, 60)),
            "启用网络流量限制后 QoS 反馈必须压低码率或帧率（实得 {recent:?}）"
        );
    }

    cancel.cancel();
    let _ = tokio::time::timeout(WAIT, ctld)
        .await
        .expect("被控端应结束");
}

// ───────────────── 出站分档队列（阶段 10） ─────────────────

/// 分类机械锁：每一类代表消息都必须落在正确的队列上。
///
/// 三处最容易归错的点（改 `outbound_class` 前先看这里）：
/// - `ScreenConfig` 必须与 `VideoPacket` 同队列，否则首帧可能先于尺寸声明到达；
/// - `FileDone`/`FileError` 必须与 `FileChunk` 同队列，否则收尾会越过尚未投递的块；
/// - `QosFeedback`/`RequestKeyframe` 在线上是 `Screen` lane，但内容小、时延敏感，走控制队列。
#[test]
fn outbound_class_covers_sensitive_messages() {
    assert_eq!(
        outbound_class(&SessionMessage::Bye {
            reason: "结束".to_owned(),
        }),
        OutboundClass::Close
    );
    for msg in [
        SessionMessage::VideoPacket {
            display: 0,
            seq: 1,
            codec: CodecId::Vp9,
            flags: VIDEO_FLAG_KEYFRAME,
            width: 2,
            height: 2,
            data: vec![0],
            capture_ts_us: 0,
        },
        SessionMessage::RegionUpdate {
            display: 0,
            width: 2,
            height: 2,
            rects: Vec::new(),
            capture_ts_us: 0,
        },
        SessionMessage::ScreenConfig {
            display: 0,
            codec: CodecId::Vp9,
            width: 2,
            height: 2,
        },
    ] {
        assert_eq!(outbound_class(&msg), OutboundClass::Screen, "{msg:?}");
    }
    for msg in [
        SessionMessage::FileChunk {
            id: 1,
            data: vec![0],
        },
        SessionMessage::FileDone { id: 1 },
        SessionMessage::FileError {
            id: 1,
            reason: "失败".to_owned(),
        },
    ] {
        assert_eq!(outbound_class(&msg), OutboundClass::File, "{msg:?}");
    }
    for msg in [
        SessionMessage::Heartbeat { t1_us: 1 },
        SessionMessage::HeartbeatAck { t2_us: 2, t3_us: 3 },
        SessionMessage::Input(InputEvent::MouseMove {
            x: 1,
            y: 2,
            display: 0,
        }),
        SessionMessage::RequestKeyframe { display: 0 },
        SessionMessage::QosFeedback {
            rtt_ms: 1,
            recv_kbps: 2,
            decode_ms: 3,
            backlog: 4,
            bw_kbps: 5,
            trend_permille: -6,
            trend_state: crate::session::QOS_TREND_UNDERUSE,
            loss_permille: 7,
        },
        SessionMessage::FileAccept {
            id: 1,
            accepted: true,
            reason: None,
            size: 0,
        },
        SessionMessage::CodecSelect {
            codec: CodecId::Vp9,
        },
        SessionMessage::LockScreen,
        // v8：被控端每秒遥测。必须走控制队列：它小、时延不敏感，但**绝不能丢**——
        // 落进画面队列会与帧抢带宽，落进 file 队列则会被暂存/丢弃。
        SessionMessage::HostStats(HostStats::default()),
        // v11：音频状态与启停。小、关键、绝不能丢——与其它控制帧同档；数据包另有
        // `Audio` 档（见下面的断言）。
        SessionMessage::AudioStatus {
            enabled: false,
            available: true,
            reason: None,
            codec: crate::session::AudioCodec::Opus,
            sample_rate: 48_000,
            channels: 2,
            bitrate_kbps: 96,
        },
        SessionMessage::SetAudioEnabled { enabled: true },
    ] {
        assert_eq!(outbound_class(&msg), OutboundClass::Control, "{msg:?}");
    }
    assert_eq!(
        outbound_class(&SessionMessage::AudioPacket {
            seq: 1,
            capture_ts_us: 0,
            data: vec![0],
        }),
        OutboundClass::Audio
    );
}

/// file 队列满时，文件消息只暂存、不阻塞；控制帧必须立刻投得进去。
///
/// 这是「文件传输永不阻塞主循环」的核心断言：`try_enqueue_file` 若在满队列上 `.await`，
/// 采集会停拍、输入与心跳会停摆（中继停走时对端还会把会话判成超时）。
#[tokio::test]
async fn full_file_queue_does_not_block_control() {
    let (mut queues, mut rx) = OutboundQueues::new();
    // 填满 file 队列。
    for byte in [1_u8, 2] {
        queues
            .try_enqueue_file(SessionMessage::FileChunk {
                id: 1,
                data: vec![byte; 16],
            })
            .expect("初始队列有空位");
    }
    assert!(!queues.file_has_room(), "file 队列应已填满");
    // 再压一条：只能进暂存区，且不得阻塞。
    queues
        .try_enqueue_file(SessionMessage::FileChunk {
            id: 1,
            data: vec![3; 16],
        })
        .expect("满队列也只是暂存");
    assert!(queues.has_staged_file(), "满队列的块应留在暂存区");
    assert!(!queues.file_has_room(), "暂存不会偷偷扩容队列");

    // 关键断言：控制帧投递立即成功（timeout 只是防挂死的守卫，不是预期等待）。
    let cancel = CancellationToken::new();
    tokio::time::timeout(
        Duration::from_millis(50),
        queues.enqueue_ctrl(
            &cancel,
            SessionFrame::control(SessionMessage::Heartbeat { t1_us: 0 }),
        ),
    )
    .await
    .expect("控制帧投递不得被文件队列阻塞")
    .expect("控制队列有空位");

    // 已入队的块保持原序，暂存的那条不在其中。
    for byte in [1_u8, 2] {
        let frame = rx.file.recv().await.expect("file 队列应有帧");
        match frame.message {
            SessionMessage::FileChunk { data, .. } => assert_eq!(data[0], byte),
            other => panic!("期望 FileChunk，实得 {other:?}"),
        }
    }
}

/// 补丁投递必须**非阻塞**：画面队列满时立即把帧还回来（不是等空位、也不是丢帧）。
///
/// 主循环的补丁路径只能用它（P1-1）：退化成 `.await` 的话，网络拥塞时输入注入、心跳、
/// 采集节拍会被一起卡住。把帧还回来则让补丁暂存区能原样放回、保持 FIFO。
#[tokio::test]
async fn try_enqueue_screen_returns_the_frame_when_full() {
    let (queues, rx) = OutboundQueues::new();
    let probe = || {
        SessionFrame::screen(SessionMessage::ScreenConfig {
            display: 0,
            codec: CodecId::Vp9,
            width: 16,
            height: 16,
        })
    };
    for index in 0..SCREEN_QUEUE {
        assert!(
            queues
                .try_enqueue_screen_or_return(probe())
                .expect("写任务仍在")
                .is_none(),
            "第 {index} 条应入队"
        );
    }
    // 函数是同步的：满队列只可能立刻把帧还回来，不存在「等空位」这条路径。
    match queues
        .try_enqueue_screen_or_return(probe())
        .expect("满不是错误")
    {
        Some(frame) => assert!(matches!(frame.message, SessionMessage::ScreenConfig { .. })),
        None => panic!("队列已满时帧必须被还回来"),
    }
    // 写任务结束（接收端全部丢弃）≠ 队列满：必须报链路关闭，否则调用方会把它当成
    // 「只是忙」而无限循环。
    drop(rx);
    assert!(
        queues.try_enqueue_screen_or_return(probe()).is_err(),
        "写任务已结束时必须返回错误"
    );

    // pacing 默认关闭（控制器侧从不设置），设置后读写一致。
    assert_eq!(queues.screen_pacing_kbps(), 0, "默认不 pace");
    queues.set_screen_pacing_kbps(6000);
    assert_eq!(queues.screen_pacing_kbps(), 6000);
}

/// pacing 方案的两条上界：关闭/小帧不 pace；大帧的块数与块间等待都受控。
#[test]
fn pacing_plan_bounds_chunk_and_gap() {
    // 关闭（控制器侧）与小于门槛的帧：完全走原路径。
    assert!(pacing_plan(300 * 1024, 0).is_none(), "0 kbps = 关闭");
    assert!(
        pacing_plan(PACING_MIN_FRAME_BYTES - 1, 6000).is_none(),
        "小帧不 pace"
    );
    assert!(
        pacing_plan(PACING_MIN_FRAME_BYTES, 6000).is_some(),
        "门槛本身要 pace"
    );

    // 300 KiB @ 6 Mbps：32 KiB 一块（10 块），块间 ≈ 43.7 ms。
    let (chunk, gap) = pacing_plan(300 * 1024, 6000).expect("大帧应 pace");
    assert_eq!(chunk, PACING_CHUNK_BYTES, "块大小封顶 32 KiB");
    assert!(
        (Duration::from_millis(40)..=Duration::from_millis(50)).contains(&gap),
        "6 Mbps 上一块 32 KiB 约 43.7 ms，实得 {gap:?}"
    );
    let gap_count = u32::try_from((300 * 1024_usize).div_ceil(chunk) - 1).expect("块数很少");
    let frame_natural = Duration::from_secs_f64((300.0 * 1024.0 * 8.0) / 6_000_000.0);
    assert!(
        gap * gap_count <= frame_natural * PACING_MAX_WAIT_FACTOR,
        "总等待不得超过该帧自然串行时间的 2 倍"
    );

    // 低码率读数：单个间隙被 [`PACING_MAX_GAP`] 封顶（32 KiB @ 300 kbps 的自然时间约
    // 874 ms），一帧绝不会因此被拖成秒级。
    let (_, slow_gap) = pacing_plan(300 * 1024, 300).expect("大帧应 pace");
    assert_eq!(slow_gap, PACING_MAX_GAP, "低码率下用单个间隙上限");
}

/// 真机会话的读数下，`pacing_plan` 的两个「上限」其实**都不生效**——真正生效的闸门是
/// [`PacingBudget`] 的 20 ms 总等待预算（见 `pacing_total_wait_is_capped_per_frame`）。
///
/// 数字来自 `lt3/att1.log`（1080p H.264 / QSV / 10 Mbps 档位，91 s）：IDR 平均 213 KB、
/// 最大 392 KB，`write_us` p50 165 ms / 峰值 310 ms。按 `pacing_plan` 的公式：
///
/// - 32 KiB @ 10 Mbps 的自然时间 = 26.2 ms，而 `PACING_MAX_GAP` 是 100 ms ⇒ 不封顶；
/// - 块间等待之和 = 串行时间减去**最后一块**（最后一块写完不必等）：213 KB 时 ≈ 157 ms
///   （自然时间 175 ms）、392 KB 时 ≈ 315 ms（自然时间 321 ms），而总量上限是
///   `PACING_MAX_WAIT_FACTOR`(2) × 自然时间 ⇒ 也不封顶。
///
/// 也就是说 `pacing_plan` 自己**不提供任何实际约束**：它按 AIMD 码率把整帧摊开，恰好就是
/// 「按目标码率发完这些字节本来要多久」（实测 `write_us` 峰值 310 ms 与 392 KB @ 10 Mbps
/// 的 321 ms 吻合）。把 FACTOR 从 2 收到 1 或 0.5、把 GAP 从 100 ms 收到 30 ms，对真机读数
/// **一个字节都不会变**。真正的闸门只能是「整帧最多等多少」——那就是
/// [`PACING_MAX_TOTAL_WAIT`]（20 ms）；其余收益在「少发 IDR」
/// （见 [`PatchMode::begin_rebase`] 与 [`KEYFRAME_DEDUP_WINDOW`]）。
/// 出码链路预算令牌桶：rate=0 关闭恒放行；开预算后先有 250 ms 突发额度（大于单张
/// VBV 上限帧），超出即欠账拒绝可选帧，欠账随时间按预算速率补回。
#[test]
fn encode_budget_paces_burst_and_recovers() {
    let budget = EncodeBudget::new();
    let t0 = Instant::now();
    assert!(budget.admit(t0), "rate=0（关闭）恒放行");
    budget.charge(500_000, t0);
    assert!(budget.admit(t0), "关闭时扣账无效");

    budget.set_rate_kbps(24_000); // 3 MB/s；容量 = 500 ms × 3 MB/s = 1.5 MB
    assert!(budget.admit(t0), "刚开始满额度");
    budget.charge(500_000, t0);
    assert!(budget.admit(t0), "还剩 1 MB 额度，允许继续");
    budget.charge(500_000, t0);
    assert!(budget.admit(t0), "还能容纳一张 VBV 上限帧（剩 500 KB）");
    budget.charge(600_000, t0);
    assert!(!budget.admit(t0), "连续超额 100 KB：可选帧应被跳过");
    assert!(
        !budget.admit(t0 + Duration::from_millis(20)),
        "20 ms 只补 60 KB，仍欠账 40 KB"
    );
    assert!(
        budget.admit(t0 + Duration::from_millis(40)),
        "40 ms 补 120 KB 后回正，恢复放行"
    );
    // 再次关闭：恒放行。
    budget.set_rate_kbps(0);
    assert!(budget.admit(t0));
}

#[expect(
    clippy::cast_precision_loss,
    reason = "字节数与码率都远小于 2^53，转 f64 只用于算时长，不损精度"
)]
#[test]
fn pacing_caps_never_bind_at_the_real_session_rates() {
    let chunk_natural =
        Duration::from_secs_f64((PACING_CHUNK_BYTES as f64 * 8.0) / (10_000.0 * 1000.0));
    assert!(
        chunk_natural < PACING_MAX_GAP,
        "10 Mbps 上一块 32 KiB（{chunk_natural:?}）远小于单个间隙上限"
    );
    for bytes in [213 * 1024_usize, 392 * 1024] {
        let (chunk, gap) = pacing_plan(bytes, 10_000).expect("真机 IDR 都应 pace");
        assert_eq!(gap, chunk_natural, "{bytes} B 的块间等待就是自然串行时间");
        let gaps = u32::try_from(bytes.div_ceil(chunk) - 1).expect("块数很少");
        let frame_natural = Duration::from_secs_f64((bytes as f64 * 8.0) / (10_000.0 * 1000.0));
        let total = gap * gaps;
        // 总等待 = 自然串行时间减去最后一块（最后一块写完不必等），所以差值不会超过
        // 一个块的自然时间。
        assert!(total <= frame_natural, "总等待不得超过自然串行时间");
        assert!(
            frame_natural.saturating_sub(total) <= chunk_natural,
            "总等待与自然串行时间只应差最后一块（{chunk_natural:?}）"
        );
        assert!(
            total <= frame_natural * PACING_MAX_WAIT_FACTOR,
            "总量上限（2×）在真机读数下从不生效"
        );
    }
}

/// 分块写的**总等待上限**：预算为 0，大帧不再付任何应用层 sleep（上限交给传输层背压
/// 与段级 pacing）。保留 `PacingBudget` 语义与单测边界。
#[test]
fn pacing_total_wait_is_capped_per_frame() {
    let gap = Duration::from_millis(26);
    let mut budget = PacingBudget::new();
    assert_eq!(PACING_MAX_TOTAL_WAIT, Duration::ZERO);
    let first = budget.take(gap);
    assert_eq!(first, Duration::ZERO, "总预算为 0：第一块也不 sleep");
    for _ in 0..12 {
        assert!(budget.take(gap).is_zero());
    }
    let mut budget = PacingBudget::new();
    for _ in 0..10 {
        assert!(budget.take(Duration::from_millis(6)).is_zero());
    }
}

/// 暂存区保持 FIFO：`FileDone` 绝不能越过尚未投递的 `FileChunk`。
///
/// 越序意味着接收方在收到最后一块之前就收到「传输完成」，落盘的文件会被截断。
#[tokio::test]
async fn staged_file_messages_keep_fifo_order() {
    let (mut queues, mut rx) = OutboundQueues::new();
    let cancel = CancellationToken::new();
    // 先填满队列，让后面三条全部落进暂存区。
    for _ in 0..FILE_QUEUE {
        queues
            .try_enqueue_file(SessionMessage::FileChunk {
                id: 7,
                data: vec![0; 16],
            })
            .expect("填队列");
    }
    for msg in [
        SessionMessage::FileChunk {
            id: 7,
            data: vec![1; 16],
        },
        SessionMessage::FileChunk {
            id: 7,
            data: vec![2; 16],
        },
        SessionMessage::FileDone { id: 7 },
    ] {
        queues
            .dispatch_frame(&cancel, SessionFrame::file(msg))
            .await
            .expect("file 类只暂存、不阻塞");
    }
    assert!(queues.has_staged_file(), "三条都应暂存");

    // 收一块、补投一次：每读出一块就腾出一个空位，暂存区按 FIFO 补进去。
    let mut seen = Vec::new();
    for _ in 0..FILE_QUEUE + 3 {
        let frame = rx.file.recv().await.expect("file 队列应始终有帧");
        seen.push(frame.message);
        queues.drain_file().expect("写任务仍在，补投应成功");
    }

    // 前 FILE_QUEUE 条是填充块（首字节 0），随后必须依次是块 1、块 2、完成（0xFF 代表）。
    let order: Vec<u8> = seen
        .into_iter()
        .map(|msg| match msg {
            SessionMessage::FileChunk { data, .. } => data[0],
            SessionMessage::FileDone { .. } => u8::MAX,
            other => panic!("意外的文件消息 {other:?}"),
        })
        .collect();
    assert_eq!(
        &order[FILE_QUEUE..],
        &[1, 2, u8::MAX],
        "暂存区必须保持 FIFO：FileDone 不能越过尚未投递的块（实际顺序 {order:?}）"
    );
}

/// 音频采集的假源：按需产出 `packets` 个包，随后返回 `None`（模拟设备暂无数据）。
struct FakeAudioSource {
    packets: usize,
    capability: AudioState,
    cursor: std::sync::Mutex<usize>,
    starts: std::sync::atomic::AtomicUsize,
    stops: std::sync::atomic::AtomicUsize,
}

impl FakeAudioSource {
    fn new(packets: usize) -> Self {
        Self {
            packets,
            capability: AudioState {
                enabled: false,
                available: true,
                reason: None,
                codec: crate::session::AudioCodec::Opus,
                sample_rate: 48_000,
                channels: 2,
                bitrate_kbps: 96,
            },
            cursor: std::sync::Mutex::new(0),
            starts: std::sync::atomic::AtomicUsize::new(0),
            stops: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl AudioSource for FakeAudioSource {
    fn capability(&self) -> AudioState {
        self.capability.clone()
    }

    fn start(&self) -> RemoteResult<()> {
        self.starts.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn read_packet(&self, stop: &AtomicBool) -> RemoteResult<Option<crate::audio::EncodedAudio>> {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let mut cursor = self
            .cursor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *cursor >= self.packets {
            drop(cursor);
            // 真实实现会阻塞到下一帧；这里小睡避免把测试线程空转成忙等。
            std::thread::sleep(Duration::from_millis(1));
            return Ok(None);
        }
        *cursor += 1;
        Ok(Some(crate::audio::EncodedAudio {
            data: vec![0xAB; 240],
            capture_ts_us: 1_000,
        }))
    }

    fn stop(&self) {
        self.stops.fetch_add(1, Ordering::Relaxed);
    }
}

/// 音频采集：开启后先上报 `enabled:true`，按序产出 `AudioPacket`，停止后上报
/// `enabled:false` 并调用 `stop()`。
#[tokio::test]
async fn audio_capture_emits_packets_then_reports_stopped() {
    let source = Arc::new(FakeAudioSource::new(3));
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
    let (audio_tx, mut audio_rx) = mpsc::channel(8);
    let allowed = Arc::new(AtomicBool::new(true));
    let stop = Arc::new(AtomicBool::new(false));
    let task = tokio::task::spawn_blocking({
        let source = Arc::clone(&source);
        let allowed = Arc::clone(&allowed);
        let stop = Arc::clone(&stop);
        let ctrl = ctrl_tx.clone();
        let audio = audio_tx.clone();
        move || {
            run_audio_capture(
                &*source,
                &ctrl,
                &audio,
                &allowed,
                &SessionStatsReporter::noop(),
                &stop,
            );
        }
    });

    let first = timeout(Duration::from_secs(1), ctrl_rx.recv())
        .await
        .expect("等待启动状态超时")
        .expect("控制通道关闭");
    assert!(
        matches!(
            first.message,
            SessionMessage::AudioStatus {
                enabled: true,
                available: true,
                ..
            }
        ),
        "首条状态应为 enabled=true，实得 {:?}",
        first.message
    );

    for want in 1..=3_u64 {
        let frame = timeout(Duration::from_secs(1), audio_rx.recv())
            .await
            .expect("等待音频包超时")
            .expect("音频通道关闭");
        match frame.message {
            SessionMessage::AudioPacket { seq, data, .. } => {
                assert_eq!(seq, want, "序号必须连续递增");
                assert_eq!(data.len(), 240);
            }
            other => panic!("期望 AudioPacket，实得 {other:?}"),
        }
    }

    stop.store(true, Ordering::Relaxed);
    task.await.expect("阻塞采集任务");
    let last = ctrl_rx.recv().await.expect("控制通道关闭");
    match last.message {
        SessionMessage::AudioStatus {
            enabled, reason, ..
        } => {
            assert!(!enabled);
            assert!(reason.is_none(), "正常停止不应带原因");
        }
        other => panic!("期望 AudioStatus，实得 {other:?}"),
    }
    assert_eq!(source.starts.load(Ordering::Relaxed), 1);
    assert_eq!(source.stops.load(Ordering::Relaxed), 1);
}

/// 本地否决位为 false 时：不启动设备、不产包，只回一条带原因的状态。
#[tokio::test]
async fn audio_capture_respects_local_veto() {
    let source = Arc::new(FakeAudioSource::new(3));
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
    let (audio_tx, mut audio_rx) = mpsc::channel(4);
    let allowed = AtomicBool::new(false);
    let stop = AtomicBool::new(false);

    // 真实路径也在 `spawn_blocking` 里：`blocking_send` 不能在 async worker 上调用。
    let task = tokio::task::spawn_blocking({
        let source = Arc::clone(&source);
        let ctrl = ctrl_tx.clone();
        let audio = audio_tx.clone();
        move || {
            run_audio_capture(
                &*source,
                &ctrl,
                &audio,
                &allowed,
                &SessionStatsReporter::noop(),
                &stop,
            );
        }
    });
    task.await.expect("阻塞采集任务");

    let msg = ctrl_rx.recv().await.expect("控制通道关闭");
    match msg.message {
        SessionMessage::AudioStatus {
            enabled,
            available,
            reason,
            ..
        } => {
            assert!(!enabled);
            assert!(available);
            assert_eq!(reason.as_deref(), Some("本机已停止转发声音"));
        }
        other => panic!("期望 AudioStatus，实得 {other:?}"),
    }
    assert!(audio_rx.try_recv().is_err(), "否决时不应产生音频包");
    assert_eq!(source.starts.load(Ordering::Relaxed), 0);
}

// ───────────────── v14：`QosFeedback` 带宽估计字段接入（W1-4） ─────────────────

/// 高上限控制器（40 Mbps / 60 fps），与 `qos.rs` 传输层估计用例同口径。
fn high_rate_controller() -> RateController {
    RateController::new(EncodeOptions {
        target_bitrate_kbps: 40_000,
        scale: 1.0,
        max_fps: 60,
    })
}

/// 正常/接近无拥塞的心跳反馈（RTT 小、无积压、解码快）。
fn healthy_feedback() -> Feedback {
    Feedback {
        rtt_ms: 5,
        recv_kbps: 40_000,
        decode_ms: 5,
        backlog: 0,
        fps: 60,
    }
}

/// `QosFeedback` 的 `bw_kbps/trend_state=Overuse` 走 `on_transport_estimate`：码率一次性
/// 收敛到估计值 × 0.9，冷却（1 s）内连发不重复砍，且只动码率（不改几何/不插 IDR）。
#[test]
fn qos_feedback_overuse_converges_to_estimate_and_respects_cooldown() {
    let mut rate = high_rate_controller();
    let t0 = Instant::now();
    let fb = healthy_feedback();
    // 线上字段 → BandwidthEstimate：bw_kbps=10_000、Overuse（1）、trend=+0.5。
    let est = transport_estimate_from_wire(10_000, 500, QOS_TREND_OVERUSE, 0);
    assert_eq!(est.kbps, 10_000);
    assert_eq!(est.state, TrendState::Overuse);
    assert!((est.trend - 0.5).abs() < f32::EPSILON);
    assert_eq!(est.loss_permille, 0);

    let d = apply_qos_feedback(&mut rate, &fb, 0, None, &est, t0);
    assert_eq!(d.action, QosAction::Decrease);
    assert_eq!(d.rates.bitrate_kbps, 9_000, "一步收敛到估计值 × 0.9");
    assert_eq!(d.rates.fps, 60, "只动码率，不降帧率");
    assert!(!d.force_keyframe, "普通码率收敛不插 IDR");
    assert!(
        (d.rates.scale - 1.0).abs() < f32::EPSILON,
        "不改分辨率（几何不变）"
    );
    assert_eq!(rate.current().bitrate_kbps, 9_000);

    // 冷却内连发更低估计：两次入口都 Hold，不重复砍。
    let lower = transport_estimate_from_wire(5_000, 500, QOS_TREND_OVERUSE, 0);
    for delay_ms in [100_u64, 250, 600, 999] {
        let at = t0 + Duration::from_millis(delay_ms);
        let d = apply_qos_feedback(&mut rate, &fb, 0, None, &lower, at);
        assert_eq!(d.action, QosAction::Hold, "{delay_ms} ms 仍在共享冷却内");
        assert_eq!(
            d.rates.bitrate_kbps, 9_000,
            "{delay_ms} ms 冷却内不得重复砍"
        );
        assert_eq!(d.rates.fps, 60);
        assert!(!d.force_keyframe);
    }

    // 冷却结束（t0 + 1 s 整）：下一次 Overuse 才继续收敛到 5000 × 0.9 = 4500。
    let at = t0 + Duration::from_secs(1);
    let d = apply_qos_feedback(&mut rate, &fb, 0, None, &lower, at);
    assert_eq!(d.action, QosAction::Decrease);
    assert_eq!(d.rates.bitrate_kbps, 4_500);
    assert_eq!(d.rates.fps, 60);
    assert!(!d.force_keyframe);
    assert_eq!(rate.current().bitrate_kbps, 4_500);
}

/// 同一拍防双爬坡：健康反馈经旧入口升过一档后，新入口的 Normal/Underuse 不得再叠一次
/// （否则健康探路期一秒内 12→18→27 连跳两档，20 Mbps 链路会直接越界）。
#[test]
fn healthy_feedback_does_not_double_increase_with_transport_normal() {
    let mut combined = high_rate_controller();
    combined.start_capacity_probe(12_000);
    let mut base_only = high_rate_controller();
    base_only.start_capacity_probe(12_000);

    let fb = healthy_feedback();
    let est = transport_estimate_from_wire(30_000, 0, crate::session::QOS_TREND_NORMAL, 0);
    let t0 = Instant::now();
    let d = apply_qos_feedback(&mut combined, &fb, 0, None, &est, t0);
    let expected = base_only.on_feedback_at(fb, 0, None, t0);

    assert_eq!(d.action, expected.action);
    assert_eq!(d.rates.bitrate_kbps, expected.rates.bitrate_kbps);
    assert_eq!(d.rates.fps, expected.rates.fps);
    assert_eq!(
        d.rates.bitrate_kbps, 24_000,
        "只应爬升一档（12_000 × 2.0，过半后才 ×1.5）"
    );
    assert!(d.rates.bitrate_kbps < 36_000, "不得同拍再爬一档跳到 36_000");

    // 对照：遇到 Overuse 时新入口仍允许抢先降档（不被防双爬坡闸门挡住）。
    let mut rate = high_rate_controller();
    let over = transport_estimate_from_wire(10_000, 500, crate::session::QOS_TREND_OVERUSE, 0);
    let d = apply_qos_feedback(&mut rate, &fb, 0, None, &over, t0);
    assert_eq!(d.action, QosAction::Decrease);
    assert_eq!(d.rates.bitrate_kbps, 9_000);
}

/// 传输层入口刚降过档时，冷却内即使旧入口看到解码饱和/深积压也不能补刀（共享冷却）。
#[test]
fn transport_decrease_blocks_urgent_feedback_within_cooldown() {
    let mut rate = high_rate_controller();
    let t0 = Instant::now();
    let over = transport_estimate_from_wire(10_000, 500, QOS_TREND_OVERUSE, 0);
    let d = apply_qos_feedback(&mut rate, &healthy_feedback(), 0, None, &over, t0);
    assert_eq!(d.action, QosAction::Decrease);
    assert_eq!(d.rates.bitrate_kbps, 9_000);

    let urgent = Feedback {
        rtt_ms: 5,
        recv_kbps: 9_000,
        decode_ms: 25,
        backlog: 6,
        fps: 60,
    };
    let lower = transport_estimate_from_wire(5_000, 500, QOS_TREND_OVERUSE, 0);
    let d = apply_qos_feedback(
        &mut rate,
        &urgent,
        0,
        Some(9_000),
        &lower,
        t0 + Duration::from_millis(150),
    );
    assert_eq!(d.action, QosAction::Hold, "共享冷却内旧/新入口都只 Hold");
    assert_eq!(d.rates.bitrate_kbps, 9_000, "不得出现第二次砍码");
    assert_eq!(d.rates.fps, 60);
}

/// `bw_kbps == 0`（估计器尚无样本）时双入口与旧版只调 `on_feedback_at` 逐字段一致：
/// 动作、生效码率/帧率/分辨率全相同（含正常降档与冷却）。现有 QosFeedback 测试亦是回归。
#[test]
fn zero_bandwidth_estimate_keeps_legacy_feedback_behavior() {
    let mut wired = high_rate_controller();
    let mut legacy = wired.clone();
    let t0 = Instant::now();
    let seq = [
        (0_u64, healthy_feedback()),
        (1_000, healthy_feedback()),
        (
            2_000,
            Feedback {
                rtt_ms: 300,
                recv_kbps: 1_500,
                decode_ms: 5,
                backlog: 6,
                fps: 60,
            },
        ),
        (
            2_150,
            Feedback {
                rtt_ms: 300,
                recv_kbps: 1_500,
                decode_ms: 5,
                backlog: 6,
                fps: 60,
            },
        ),
        (
            3_200,
            Feedback {
                rtt_ms: 300,
                recv_kbps: 1_500,
                decode_ms: 5,
                backlog: 6,
                fps: 60,
            },
        ),
    ];
    let zero = transport_estimate_from_wire(0, 0, 0, 0);
    for (offset_ms, fb) in seq {
        let at = t0 + Duration::from_millis(offset_ms);
        let legacy_decision = legacy.on_feedback_at(fb, 0, None, at);
        let wired_decision = apply_qos_feedback(&mut wired, &fb, 0, None, &zero, at);
        assert_eq!(
            wired_decision, legacy_decision,
            "{offset_ms} ms 时动作/生效值必须与旧版逐字段一致"
        );
        assert_eq!(
            wired.current(),
            legacy.current(),
            "{offset_ms} ms 时生效码率/帧率/缩放必须一致"
        );
    }
    assert!(
        wired.current().bitrate_kbps < 40_000,
        "序列里应确实发生降档，避免两条路径都空转的假回归"
    );

    // 未知 trend_state 值（非 0/1/2）按 Normal 处理，不 panic、不误判过载。
    let unknown = transport_estimate_from_wire(10_000, 0, 99, 0);
    assert_eq!(unknown.state, TrendState::Normal);
}

// ───────────────── 常驻采集/编码线程（W2-4） ─────────────────

/// 记录调用线程的假采集源：第 0 拍 panic，之后正常出帧。
struct CaptureThreadProbe {
    calls: AtomicUsize,
    records: Mutex<Vec<(std::thread::ThreadId, Option<String>)>>,
}

impl ScreenSource for CaptureThreadProbe {
    fn displays(&self) -> Vec<DisplayInfo> {
        vec![DisplayInfo {
            id: 0,
            width: 8,
            height: 8,
            name: "probe".into(),
            primary: true,
        }]
    }

    fn capture(&self, display: u32) -> RemoteResult<RawFrame> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut records) = self.records.lock() {
            records.push((
                std::thread::current().id(),
                std::thread::current().name().map(str::to_owned),
            ));
        }
        assert!(call != 0, "模拟采集崩溃");
        Ok(solid(display, 8, 8))
    }
}

/// 常驻采集线程：`run_capture` 在具名 `rt-capture` 线程上执行；单次 panic 被吞掉（该拍不
/// 回传结果，由看门狗兜底）但线程存活，下一拍仍在**同一条线程**上执行。
#[tokio::test]
async fn capture_worker_uses_one_dedicated_thread_and_survives_panic() {
    let screen = Arc::new(CaptureThreadProbe {
        calls: AtomicUsize::new(0),
        records: Mutex::new(Vec::new()),
    });
    let (tx, mut rx) = mpsc::channel::<CaptureOutcome>(4);
    let worker = CaptureWorker::spawn(Arc::clone(&screen) as Arc<dyn ScreenSource>, tx);
    // 第 0 拍 panic（结果永不回传），第 1 拍正常回传：线程必须存活且仍是同一条。
    assert!(worker.submit(0, 1, CaptureRequest::Frame { gpu: false }));
    assert!(worker.submit(0, 2, CaptureRequest::Frame { gpu: false }));
    let outcome = tokio::time::timeout(WAIT, async {
        loop {
            let outcome = rx.recv().await.expect("采集通道不应关闭");
            if outcome.generation == 2 {
                break outcome;
            }
            assert_ne!(outcome.generation, 1, "panic 的那一拍不应回传结果");
        }
    })
    .await
    .expect("第二拍应被常驻线程处理");
    assert_eq!(outcome.generation, 2);
    let records = screen.records.lock().expect("锁未中毒").clone();
    assert_eq!(records.len(), 2, "两拍都应真正调用到 ScreenSource::capture");
    assert_eq!(records[0].0, records[1].0, "两拍必须在同一条常驻线程上");
    assert_eq!(records[0].1.as_deref(), Some("rt-capture"));
    worker.shutdown();
}

/// 假编码器工厂记录调用线程的日志类型。
type ProbeLog = Arc<Mutex<Vec<(std::thread::ThreadId, Option<String>, &'static str)>>>;

/// 记录创建/编码调用线程的假编码器工厂（`kind`：`"create"` / `"encode"`）。
#[derive(Debug)]
struct ProbeEncoderFactory {
    log: ProbeLog,
}

/// 与 [`ProbeEncoderFactory`] 配套的假编码器。
struct ProbeEncoder {
    log: ProbeLog,
}

impl VideoEncoderFactory for ProbeEncoderFactory {
    fn codec(&self) -> CodecId {
        CodecId::H264
    }

    fn create(
        &self,
        _width: u32,
        _height: u32,
        _target_bitrate_kbps: u32,
        _max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        let mut log = self.log.lock().unwrap_or_else(PoisonError::into_inner);
        log.push((
            std::thread::current().id(),
            std::thread::current().name().map(str::to_owned),
            "create",
        ));
        drop(log);
        Ok(Box::new(ProbeEncoder {
            log: Arc::clone(&self.log),
        }))
    }
}

impl VideoEncoderApi for ProbeEncoder {
    fn dimensions(&self) -> (u32, u32) {
        (64, 48)
    }

    fn bitrate_kbps(&self) -> u32 {
        2000
    }

    fn fps(&self) -> u32 {
        30
    }

    fn set_bitrate(&mut self, _kbps: u32) -> RemoteResult<()> {
        Ok(())
    }

    fn set_fps(&mut self, _fps: u8) -> RemoteResult<()> {
        Ok(())
    }

    fn encode(
        &mut self,
        _rgba: &[u8],
        _src_width: u32,
        _src_height: u32,
        force_keyframe: bool,
    ) -> RemoteResult<EncodedVideo> {
        let mut log = self.log.lock().unwrap_or_else(PoisonError::into_inner);
        log.push((
            std::thread::current().id(),
            std::thread::current().name().map(str::to_owned),
            "encode",
        ));
        drop(log);
        Ok(EncodedVideo {
            data: vec![0, 0, 0, 1, 0x65],
            keyframe: force_keyframe,
        })
    }
}

/// 常驻编码线程：编码器实例整个会话固定在同一条具名 `rt-encode` 线程上——复用、几何重建
/// 与编码都在那里，绝不回到 tokio/测试线程执行。
#[tokio::test]
async fn encode_worker_keeps_encoder_on_one_dedicated_thread_across_rebuilds() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(4);
    let cancel = CancellationToken::new();
    let task = spawn_encode(
        CodecId::H264,
        Arc::new(ProbeEncoderFactory {
            log: Arc::clone(&log),
        }),
        no_fallback(CodecId::H264),
        out_tx,
        job_rx,
        cancel,
    );
    let caller_thread = std::thread::current().id();
    // 首帧：创建编码器 + 编码。
    job_tx
        .send(encode_job(solid(0, 64, 48), true))
        .await
        .expect("投递首帧");
    assert_eq!(next_video(&mut out_rx).await.1, 64);
    // 第二帧同几何、内容变化：复用同一个编码器实例，不重建。
    job_tx
        .send(encode_job(shaded(0, 64, 48, 1), false))
        .await
        .expect("投递第二帧");
    assert_eq!(next_video(&mut out_rx).await.1, 64);
    // 第三帧几何变化：重建编码器（仍在同一条 rt-encode 线程上）+ 编码。
    job_tx
        .send(encode_job(shaded(0, 128, 96, 2), false))
        .await
        .expect("投递几何变化帧");
    assert_eq!(next_video(&mut out_rx).await.1, 128);
    drop(job_tx);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应退出")
        .expect("编码任务不应 panic");
    let records = log.lock().expect("锁未中毒").clone();
    let kinds: Vec<&str> = records.iter().map(|(_, _, kind)| *kind).collect();
    assert_eq!(kinds, ["create", "encode", "encode", "create", "encode"]);
    let encoder_thread = records[0].0;
    for (id, name, kind) in &records {
        assert_eq!(
            *id, encoder_thread,
            "{kind} 必须在同一条常驻 rt-encode 线程上"
        );
        assert_eq!(name.as_deref(), Some("rt-encode"));
        assert_ne!(*id, caller_thread, "编码不得在 tokio/测试线程上执行");
    }
}

// ───────────────── deferred 两段式流水（W2-4 收尾） ─────────────────

/// 由 RGBA 内容派生的帧标签（mock deferred 编码器的「码流」）：用于断言输出与提交帧
/// 的严格配对（没有错位一帧）。
fn deferred_frame_tag(frame: &RawFrame) -> Vec<u8> {
    let tag = frame.rgba.iter().fold(0u32, |acc, &byte| {
        acc.wrapping_mul(31).wrapping_add(u32::from(byte))
    });
    let mut data = vec![0, 0, 0, 1];
    data.extend_from_slice(&tag.to_be_bytes());
    data
}

/// mock deferred 编码器共享状态（跨重建保留，便于断言调用序列）。
#[derive(Debug, Default)]
struct DeferredMockState {
    events: Vec<String>,
    /// 每次提交的 `(data, keyframe)`（按提交顺序）。
    submitted: Vec<(Vec<u8>, bool)>,
    creates: usize,
    /// 下一次 `deferred_submit` 是否失败（测试提交失败 → 重建）。
    fail_next_submit: bool,
    /// 提交后输出立即就绪（模拟同步产出的输出/引擎同步回退）：非阻塞收集也能取到。
    ready_on_submit: bool,
}

/// 假 deferred 编码器工厂：产出支持两段式流水的 [`DeferredMockEncoder`]。
#[derive(Debug)]
struct DeferredMockFactory {
    shared: Arc<Mutex<DeferredMockState>>,
    /// 编码器声明的本拍内收集预算（见 `VideoEncoderApi::deferred_frame_wait_budget`）。
    /// 缺省 0 保持旧流水语义；低延迟用例传非零值验证「同一拍内收集当前帧」。
    wait_budget: Duration,
}

impl DeferredMockFactory {
    fn new() -> (Arc<Self>, Arc<Mutex<DeferredMockState>>) {
        Self::with_wait_budget(Duration::ZERO)
    }

    fn with_wait_budget(wait_budget: Duration) -> (Arc<Self>, Arc<Mutex<DeferredMockState>>) {
        let shared = Arc::new(Mutex::new(DeferredMockState::default()));
        (
            Arc::new(Self {
                shared: Arc::clone(&shared),
                wait_budget,
            }),
            shared,
        )
    }
}

impl VideoEncoderFactory for DeferredMockFactory {
    fn codec(&self) -> CodecId {
        CodecId::H264
    }

    fn create(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        {
            let mut state = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
            state.creates += 1;
            state.events.push(format!(
                "create:{width}x{height}:{target_bitrate_kbps}:{max_fps}"
            ));
        }
        Ok(Box::new(DeferredMockEncoder {
            width,
            height,
            bitrate: target_bitrate_kbps,
            fps: u32::from(max_fps),
            shared: Arc::clone(&self.shared),
            wait_budget: self.wait_budget,
            ready: VecDeque::new(),
            in_flight: VecDeque::new(),
        }))
    }
}

/// mock deferred 编码器：`deferred_submit` 只把帧放进「在飞」队列；阻塞
/// `deferred_collect` 才吐出最老一帧（模拟硬件编码延迟），非阻塞收集恒返回 `Pending`。
struct DeferredMockEncoder {
    width: u32,
    height: u32,
    bitrate: u32,
    fps: u32,
    shared: Arc<Mutex<DeferredMockState>>,
    wait_budget: Duration,
    ready: VecDeque<(Vec<u8>, bool)>,
    in_flight: VecDeque<(Vec<u8>, bool)>,
}

impl VideoEncoderApi for DeferredMockEncoder {
    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn bitrate_kbps(&self) -> u32 {
        self.bitrate
    }

    fn fps(&self) -> u32 {
        self.fps
    }

    fn set_bitrate(&mut self, kbps: u32) -> RemoteResult<()> {
        self.bitrate = kbps;
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .events
            .push(format!("set_bitrate:{kbps}"));
        Ok(())
    }

    fn set_fps(&mut self, fps: u8) -> RemoteResult<()> {
        self.fps = u32::from(fps);
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .events
            .push(format!("set_fps:{fps}"));
        Ok(())
    }

    fn encode(
        &mut self,
        rgba: &[u8],
        _src_width: u32,
        _src_height: u32,
        force_keyframe: bool,
    ) -> RemoteResult<EncodedVideo> {
        // 同一套标签口径，便于环境变量关闭 deferred 时测试仍能跑通。
        let tag = rgba.iter().fold(0u32, |acc, &byte| {
            acc.wrapping_mul(31).wrapping_add(u32::from(byte))
        });
        let mut data = vec![0, 0, 0, 1];
        data.extend_from_slice(&tag.to_be_bytes());
        Ok(EncodedVideo {
            data,
            keyframe: force_keyframe,
        })
    }

    fn supports_deferred_output(&self) -> bool {
        true
    }

    fn deferred_frame_wait_budget(&self) -> Duration {
        self.wait_budget
    }

    fn deferred_pending(&self) -> usize {
        self.ready.len() + self.in_flight.len()
    }

    fn deferred_submit(&mut self, frame: &RawFrame, force_keyframe: bool) -> RemoteResult<()> {
        let data = deferred_frame_tag(frame);
        let ready_on_submit;
        {
            let mut state = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
            if state.fail_next_submit {
                state.fail_next_submit = false;
                state.events.push("submit-fail".to_owned());
                return Err(RemoteError::Encode("mock deferred submit 失败".to_owned()));
            }
            let mut hex = String::with_capacity(data.len() * 2);
            for byte in &data {
                let _ = write!(hex, "{byte:02x}");
            }
            state.events.push(format!("submit:{hex}:{force_keyframe}"));
            state.submitted.push((data.clone(), force_keyframe));
            ready_on_submit = state.ready_on_submit;
        }
        if ready_on_submit {
            self.ready.push_back((data, force_keyframe));
        } else {
            self.in_flight.push_back((data, force_keyframe));
        }
        Ok(())
    }

    fn deferred_collect(&mut self, timeout: Duration) -> RemoteResult<DeferredCollect> {
        if let Some((data, keyframe)) = self.ready.pop_front() {
            return Ok(DeferredCollect::Ready(EncodedVideo { data, keyframe }));
        }
        if timeout.is_zero() {
            return Ok(DeferredCollect::Pending);
        }
        match self.in_flight.pop_front() {
            Some((data, keyframe)) => {
                self.shared
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .events
                    .push("collect".to_owned());
                Ok(DeferredCollect::Ready(EncodedVideo { data, keyframe }))
            }
            None => Ok(DeferredCollect::Pending),
        }
    }
}

/// 造一帧带时间戳/码率的编码任务。
fn deferred_job(
    frame: RawFrame,
    force_keyframe: bool,
    capture_ts_us: u64,
    rates: EncodeRates,
) -> EncodeJob {
    EncodeJob {
        display: 0,
        rates,
        keyframe_bitrate_kbps: rates.bitrate_kbps,
        force_keyframe,
        force_encode: false,
        capture_us: 0,
        capture_wait_us: None,
        capture_ts_us,
        input_to_capture_us: None,
        input_to_change_us: None,
        frame,
    }
}

/// 从出站队列取一条消息（带上限超时）。
async fn next_frame(out_rx: &mut mpsc::Receiver<SessionFrame>) -> SessionMessage {
    tokio::time::timeout(WAIT, out_rx.recv())
        .await
        .expect("出站队列等待超时")
        .expect("出站队列已关闭")
        .message
}

/// 从出站队列取一个视频包，返回 `(flags, width, height, capture_ts_us, data)`。
async fn next_packet(out_rx: &mut mpsc::Receiver<SessionFrame>) -> (u8, u32, u32, u64, Vec<u8>) {
    loop {
        if let SessionMessage::VideoPacket {
            flags,
            width,
            height,
            capture_ts_us,
            data,
            ..
        } = next_frame(out_rx).await
        {
            return (flags, width, height, capture_ts_us, data);
        }
    }
}

/// **deferred 流水核心回归锁**：4 帧连续编码——首帧只提交不出包；之后每帧提交本帧、
/// 取回上一帧输出；每个 `VideoPacket` 的 `capture_ts_us` / 数据标签 / 关键帧标志必须与
/// **被编码的那一帧**严格配对（不能错位一帧），任务结束时收尾 flush 出最后一帧。
#[tokio::test]
async fn deferred_encode_pipeline_pairs_outputs_with_frame_metadata_and_flushes_on_exit() {
    let (factory, state) = DeferredMockFactory::new();
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(8);
    let cancel = CancellationToken::new();
    let task = spawn_encode(
        CodecId::H264,
        factory,
        no_fallback(CodecId::H264),
        out_tx,
        job_rx,
        cancel,
    );
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    let frames: Vec<RawFrame> = (0..4)
        .map(|i| shaded(0, 64, 48, u8::try_from(10 + i).unwrap_or(0)))
        .collect();
    let expected_tags: Vec<Vec<u8>> = frames.iter().map(deferred_frame_tag).collect();
    for (i, frame) in frames.into_iter().enumerate() {
        let ts = 1000 + u64::try_from(i).unwrap_or(0);
        job_tx
            .send(deferred_job(frame, i == 0, ts, rates))
            .await
            .expect("投递编码任务");
    }
    // 首帧前应有 ScreenConfig。
    assert!(matches!(
        next_frame(&mut out_rx).await,
        SessionMessage::ScreenConfig {
            width: 64,
            height: 48,
            ..
        }
    ));
    // 前 3 帧的输出随后续帧的提交返回（第 4 帧还挂在编码器里）。
    let mut got = Vec::new();
    for _ in 0..3 {
        got.push(next_packet(&mut out_rx).await);
    }
    // 关闭任务队列：收尾 flush 必须把最后一帧发出来。
    drop(job_tx);
    got.push(next_packet(&mut out_rx).await);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应退出")
        .expect("编码任务不应 panic");

    assert_eq!(got.len(), 4);
    for (i, (flags, width, height, capture_ts_us, data)) in got.iter().enumerate() {
        let i_u64 = u64::try_from(i).unwrap_or(0);
        assert_eq!(
            *capture_ts_us,
            1000 + i_u64,
            "第 {i} 帧时间戳必须与输出配对"
        );
        assert_eq!((*width, *height), (64, 48));
        assert_eq!(data, &expected_tags[i], "第 {i} 帧码流必须属于该帧内容");
        let key = flags & VIDEO_FLAG_KEYFRAME != 0;
        assert_eq!(key, i == 0, "第 {i} 帧关键帧标志必须跟随被编码帧");
    }
    let st = state.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(st.creates, 1, "同几何不应重建编码器");
    assert_eq!(st.submitted.len(), 4, "4 帧都应被提交编码");
    let submitted_keys: Vec<bool> = st.submitted.iter().map(|(_, key)| *key).collect();
    assert_eq!(submitted_keys, [true, false, false, false]);
    assert_eq!(
        st.submitted
            .iter()
            .map(|(data, _)| data.clone())
            .collect::<Vec<_>>(),
        expected_tags,
        "提交顺序与内容必须与输入帧一致"
    );
}

/// 低延迟 deferred 收集：编码器声明了本拍内预算时，**同一拍就收回当前帧输出**，
/// 不再等下一帧的提交（否则每帧白等一个采集周期）；顺序、时间戳与关键帧标志仍按提交配对。
#[tokio::test]
async fn deferred_encode_low_latency_budget_collects_current_frame_in_same_round() {
    let (factory, state) = DeferredMockFactory::with_wait_budget(Duration::from_millis(50));
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(8);
    let cancel = CancellationToken::new();
    let task = spawn_encode(
        CodecId::H264,
        factory,
        no_fallback(CodecId::H264),
        out_tx,
        job_rx,
        cancel,
    );
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    let first = shaded(0, 64, 48, 21);
    let second = shaded(0, 64, 48, 22);
    let first_tag = deferred_frame_tag(&first);
    let second_tag = deferred_frame_tag(&second);

    job_tx
        .send(deferred_job(first, true, 1, rates))
        .await
        .expect("投递首帧");
    assert!(matches!(
        next_frame(&mut out_rx).await,
        SessionMessage::ScreenConfig { .. }
    ));
    // 不关闭任务队列、也不再提交下一帧：首帧输出必须在同一拍内到达。
    let (flags, _, _, ts, data) = next_packet(&mut out_rx).await;
    assert_eq!(flags & VIDEO_FLAG_KEYFRAME, VIDEO_FLAG_KEYFRAME);
    assert_eq!(ts, 1);
    assert_eq!(data, first_tag);

    job_tx
        .send(deferred_job(second, false, 2, rates))
        .await
        .expect("投递第二帧");
    let (flags, _, _, ts, data) = next_packet(&mut out_rx).await;
    assert_eq!(flags & VIDEO_FLAG_KEYFRAME, 0);
    assert_eq!(ts, 2);
    assert_eq!(data, second_tag);

    drop(job_tx);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应退出")
        .expect("编码任务不应 panic");
    let st = state.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(st.submitted.len(), 2);
}

/// deferred 模式去重跳过：跳过帧不提交、不消费元数据，但会把上一帧挂起的输出排空发出去
/// （画面停止变化后最后一帧不会等到下一次保活补编才送达）。
#[tokio::test]
async fn deferred_encode_tail_drains_on_dedup_skip_without_resubmitting() {
    let (factory, state) = DeferredMockFactory::new();
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(8);
    let cancel = CancellationToken::new();
    let task = spawn_encode(
        CodecId::H264,
        factory,
        no_fallback(CodecId::H264),
        out_tx,
        job_rx,
        cancel,
    );
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    let frame = shaded(0, 64, 48, 7);
    let tag = deferred_frame_tag(&frame);
    let first_rgba = frame.rgba.clone();
    job_tx
        .send(deferred_job(frame, true, 111, rates))
        .await
        .expect("投递首帧");
    assert!(matches!(
        next_frame(&mut out_rx).await,
        SessionMessage::ScreenConfig { .. }
    ));
    wait_for(|| {
        state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .submitted
            .len()
            == 1
    })
    .await;
    // 第二帧内容完全相同、无强制请求：被去重跳过，但要排空上一帧输出。
    let same = RawFrame {
        display: 0,
        width: 64,
        height: 48,
        rgba: first_rgba,
        gpu: None,
        changed: true,
        changed_permille: 1000,
    };
    job_tx
        .send(deferred_job(same, false, 222, rates))
        .await
        .expect("投递重复帧");
    let (flags, _, _, ts, data) = next_packet(&mut out_rx).await;
    assert_eq!(ts, 111, "排空的是上一帧自己的时间戳");
    assert_ne!(flags & VIDEO_FLAG_KEYFRAME, 0);
    assert_eq!(data, tag);
    {
        let st = state.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(st.submitted.len(), 1, "去重跳过的帧不得提交编码");
    }
    drop(job_tx);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应退出")
        .expect("编码任务不应 panic");
    let extra = tokio::time::timeout(Duration::from_millis(100), out_rx.recv()).await;
    assert!(
        matches!(extra, Err(_) | Ok(None)),
        "排空后不应再有输出：{extra:?}"
    );
}

/// deferred 模式几何变化：旧几何的挂起帧必须先发出去、且排在新 `ScreenConfig` 之前；
/// 随后重建编码器、新几何的首帧以 IDR 提交并在收尾 flush 时送达。
#[tokio::test]
async fn deferred_encode_flushes_old_geometry_before_new_screen_config() {
    let (factory, state) = DeferredMockFactory::new();
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(8);
    let cancel = CancellationToken::new();
    let task = spawn_encode(
        CodecId::H264,
        factory,
        no_fallback(CodecId::H264),
        out_tx,
        job_rx,
        cancel,
    );
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    let old_frame = shaded(0, 64, 48, 21);
    let old_tag = deferred_frame_tag(&old_frame);
    let new_frame = shaded(0, 128, 96, 22);
    let new_tag = deferred_frame_tag(&new_frame);
    job_tx
        .send(deferred_job(old_frame, true, 501, rates))
        .await
        .expect("投递旧几何首帧");
    assert!(matches!(
        next_frame(&mut out_rx).await,
        SessionMessage::ScreenConfig {
            width: 64,
            height: 48,
            ..
        }
    ));
    wait_for(|| {
        state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .submitted
            .len()
            == 1
    })
    .await;
    job_tx
        .send(deferred_job(new_frame, false, 502, rates))
        .await
        .expect("投递几何变化帧");
    // 旧几何的包先于新几何的 ScreenConfig。
    let (flags, width, height, ts, data) = next_packet(&mut out_rx).await;
    assert_eq!((width, height), (64, 48));
    assert_eq!(ts, 501);
    assert_ne!(flags & VIDEO_FLAG_KEYFRAME, 0);
    assert_eq!(data, old_tag);
    assert!(
        matches!(
            next_frame(&mut out_rx).await,
            SessionMessage::ScreenConfig {
                width: 128,
                height: 96,
                ..
            }
        ),
        "旧几何包之后才应下发新几何 ScreenConfig"
    );
    drop(job_tx);
    let (flags, width, height, ts, data) = next_packet(&mut out_rx).await;
    assert_eq!((width, height), (128, 96));
    assert_eq!(ts, 502, "新几何首帧时间戳必须与自己配对");
    assert_ne!(flags & VIDEO_FLAG_KEYFRAME, 0, "几何变化后首帧必须 IDR");
    assert_eq!(data, new_tag);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应退出")
        .expect("编码任务不应 panic");
    let st = state.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(st.creates, 2, "几何变化必须重建编码器");
    assert_eq!(st.submitted.len(), 2);
    assert!(st.submitted[1].1, "新几何首帧必须以 IDR 提交");
}

/// deferred 模式在线重配置：先排空上一帧输出，再 `set_bitrate`，然后提交新帧；
/// 输出顺序/时间戳/内容仍严格配对。
#[tokio::test]
async fn deferred_encode_drains_before_online_reconfigure() {
    let (factory, state) = DeferredMockFactory::new();
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(8);
    let cancel = CancellationToken::new();
    let task = spawn_encode(
        CodecId::H264,
        factory,
        no_fallback(CodecId::H264),
        out_tx,
        job_rx,
        cancel,
    );
    let rates_a = EncodeRates::ceiling(EncodeOptions::default());
    let rates_b = EncodeRates {
        bitrate_kbps: 777,
        ..rates_a
    };
    let f1 = shaded(0, 64, 48, 31);
    let f2 = shaded(0, 64, 48, 32);
    let f3 = shaded(0, 64, 48, 33);
    let tags: Vec<Vec<u8>> = [&f1, &f2, &f3]
        .iter()
        .map(|f| deferred_frame_tag(f))
        .collect();
    job_tx
        .send(deferred_job(f1, false, 701, rates_a))
        .await
        .expect("投递首帧");
    assert!(matches!(
        next_frame(&mut out_rx).await,
        SessionMessage::ScreenConfig { .. }
    ));
    wait_for(|| {
        state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .submitted
            .len()
            == 1
    })
    .await;
    // 改码率：必须先排空第 1 帧输出，再 set_bitrate，再提交第 2 帧。
    job_tx
        .send(deferred_job(f2, false, 702, rates_b))
        .await
        .expect("投递改码率帧");
    let (_, width, height, ts, data) = next_packet(&mut out_rx).await;
    assert_eq!((width, height, ts), (64, 48, 701));
    assert_eq!(data, tags[0]);
    job_tx
        .send(deferred_job(f3, false, 703, rates_b))
        .await
        .expect("投递第三帧");
    let (_, _, _, ts, data) = next_packet(&mut out_rx).await;
    assert_eq!(ts, 702);
    assert_eq!(data, tags[1]);
    drop(job_tx);
    let (_, _, _, ts, data) = next_packet(&mut out_rx).await;
    assert_eq!(ts, 703);
    assert_eq!(data, tags[2]);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应退出")
        .expect("编码任务不应 panic");
    let st = state.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(st.creates, 1, "码率变化不得重建编码器");
    let collect_pos = st
        .events
        .iter()
        .position(|event| event == "collect")
        .expect("改码率前必须排空上一帧（应有 collect）");
    let reconfig_pos = st
        .events
        .iter()
        .position(|event| event == "set_bitrate:777")
        .expect("应在线 set_bitrate 到新码率");
    assert!(
        collect_pos < reconfig_pos,
        "必须先排空上一帧输出再在线重配置，事件序列：{:?}",
        st.events
    );
}

/// deferred 模式提交失败：编码器被释放、下一帧重建；被丢弃挂起帧（首帧曾要求 IDR）的
/// 关键帧请求必须保留给重建后的第一帧。
#[tokio::test]
async fn deferred_encode_submit_failure_rebuilds_and_rearms_keyframe() {
    let (factory, state) = DeferredMockFactory::new();
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(8);
    let cancel = CancellationToken::new();
    let task = spawn_encode(
        CodecId::H264,
        factory,
        no_fallback(CodecId::H264),
        out_tx,
        job_rx,
        cancel,
    );
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    job_tx
        .send(deferred_job(shaded(0, 64, 48, 41), true, 901, rates))
        .await
        .expect("投递首帧");
    assert!(matches!(
        next_frame(&mut out_rx).await,
        SessionMessage::ScreenConfig { .. }
    ));
    wait_for(|| {
        state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .submitted
            .len()
            == 1
    })
    .await;
    state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .fail_next_submit = true;
    job_tx
        .send(deferred_job(shaded(0, 64, 48, 42), false, 902, rates))
        .await
        .expect("投递失败帧");
    let frame3 = shaded(0, 64, 48, 43);
    let tag3 = deferred_frame_tag(&frame3);
    job_tx
        .send(deferred_job(frame3, false, 903, rates))
        .await
        .expect("投递重建后的帧");
    drop(job_tx);
    let (flags, width, height, ts, data) = next_packet(&mut out_rx).await;
    assert_eq!((width, height), (64, 48));
    assert_eq!(ts, 903, "重建后的首帧必须带着自己的时间戳");
    assert_ne!(
        flags & VIDEO_FLAG_KEYFRAME,
        0,
        "被丢弃的首帧曾要求 IDR，重建后的第一帧必须补上关键帧"
    );
    assert_eq!(data, tag3);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应退出")
        .expect("编码任务不应 panic");
    let st = state.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(st.creates, 2, "提交失败后必须重建编码器");
    assert_eq!(st.submitted.len(), 2, "第 2 帧提交失败不得进入在飞队列");
    assert!(st.submitted[1].1, "重建后的首帧必须以 IDR 提交");
}

/// deferred 模式下输出「提交即就绪」（同步产出的缩放直通 / 引擎同步回退）：同一轮返回的
/// `outputs` 可能同时包含上一帧与**本帧**的输出——FIFO 配对必须让每帧拿到自己的元数据。
#[tokio::test]
async fn deferred_encode_immediate_outputs_pair_current_frame_in_same_round() {
    let (factory, state) = DeferredMockFactory::new();
    state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .ready_on_submit = true;
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(8);
    let cancel = CancellationToken::new();
    let task = spawn_encode(
        CodecId::H264,
        factory,
        no_fallback(CodecId::H264),
        out_tx,
        job_rx,
        cancel,
    );
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    let frames: Vec<RawFrame> = (0..3)
        .map(|i| shaded(0, 64, 48, u8::try_from(50 + i).unwrap_or(0)))
        .collect();
    let tags: Vec<Vec<u8>> = frames.iter().map(deferred_frame_tag).collect();
    for (i, frame) in frames.into_iter().enumerate() {
        let ts = 2000 + u64::try_from(i).unwrap_or(0);
        job_tx
            .send(deferred_job(frame, i == 0, ts, rates))
            .await
            .expect("投递编码任务");
    }
    assert!(matches!(
        next_frame(&mut out_rx).await,
        SessionMessage::ScreenConfig { .. }
    ));
    let mut got = Vec::new();
    for _ in 0..2 {
        got.push(next_packet(&mut out_rx).await);
    }
    drop(job_tx);
    got.push(next_packet(&mut out_rx).await);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应退出")
        .expect("编码任务不应 panic");
    assert_eq!(got.len(), 3);
    for (i, (flags, _, _, ts, data)) in got.iter().enumerate() {
        let i_u64 = u64::try_from(i).unwrap_or(0);
        assert_eq!(*ts, 2000 + i_u64, "第 {i} 帧时间戳必须与输出配对");
        assert_eq!(data, &tags[i], "第 {i} 帧码流必须属于该帧内容");
        assert_eq!(flags & VIDEO_FLAG_KEYFRAME != 0, i == 0);
    }
}

/// deferred 模式背压跳过：出站队列满时跳过编码（不提交、不消费挂起元数据）；队列腾空后
/// 挂起的上一帧按**它自己的**时间戳/内容送出，跳过的帧不会被错配或补发。
#[tokio::test]
async fn deferred_encode_backpressure_skips_keep_pending_timestamps_aligned() {
    let (factory, state) = DeferredMockFactory::new();
    // 画面队列深度 2：ScreenConfig + 第一帧输出正好填满，后续作业命中背压出口。
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(2);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(8);
    let cancel = CancellationToken::new();
    let task = spawn_encode(
        CodecId::H264,
        factory,
        no_fallback(CodecId::H264),
        out_tx,
        job_rx,
        cancel,
    );
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    let frames: Vec<RawFrame> = (0..5)
        .map(|i| shaded(0, 64, 48, u8::try_from(60 + i).unwrap_or(0)))
        .collect();
    let tags: Vec<Vec<u8>> = frames.iter().map(deferred_frame_tag).collect();
    for (i, frame) in frames.into_iter().enumerate() {
        let ts = 3001 + u64::try_from(i).unwrap_or(0);
        job_tx
            .send(deferred_job(frame, false, ts, rates))
            .await
            .expect("投递编码任务");
    }
    // 等编码任务把所有作业都从队列里取走（此时画面队列已满，后 3 帧被背压跳过）。
    wait_for(|| job_tx.capacity() == 8).await;
    wait_for(|| {
        state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .submitted
            .len()
            == 2
    })
    .await;
    assert!(matches!(
        next_frame(&mut out_rx).await,
        SessionMessage::ScreenConfig { .. }
    ));
    let (_, _, _, ts, data) = next_packet(&mut out_rx).await;
    assert_eq!(ts, 3001);
    assert_eq!(data, tags[0]);
    // 队列腾空后结束任务：收尾 flush 送出的是仍挂在编码器里的第 2 帧（它自己的元数据）。
    drop(job_tx);
    let (flags, _, _, ts, data) = next_packet(&mut out_rx).await;
    assert_eq!(ts, 3002, "挂起帧必须按自己的时间戳送出，不能被跳过帧顶替");
    assert_eq!(data, tags[1]);
    assert_eq!(flags & VIDEO_FLAG_KEYFRAME, 0);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应退出")
        .expect("编码任务不应 panic");
    let submitted = state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .submitted
        .len();
    assert_eq!(submitted, 2, "被背压跳过的 3 帧不得提交编码");
}

/// 排障开关解析：只有显式的 `0` / `false`（大小写不敏感）才关闭 deferred 流水。
#[test]
fn deferred_env_switch_only_disables_on_explicit_falsy_values() {
    assert!(deferred_env_value_enabled(None));
    assert!(deferred_env_value_enabled(Some("1")));
    assert!(deferred_env_value_enabled(Some("true")));
    assert!(deferred_env_value_enabled(Some("")));
    assert!(!deferred_env_value_enabled(Some("0")));
    assert!(!deferred_env_value_enabled(Some("false")));
    assert!(!deferred_env_value_enabled(Some("FALSE")));
    assert!(!deferred_env_value_enabled(Some("False")));
}

// ───────────────── 编码线程看门狗：驱动调用挂死 → 超时重启 → 自动恢复 ─────────────────

/// 可控阻塞闸门：放行前阻塞调用它的编码线程（模拟驱动调用永不返回）。
#[derive(Debug, Default)]
struct EncodeGate {
    open: Mutex<bool>,
    cv: std::sync::Condvar,
}

impl EncodeGate {
    /// 阻塞到 [`Self::release`] 被调用（只应在编码线程上调用）。
    fn wait(&self) {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        while !*open {
            open = self.cv.wait(open).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// 放行所有等待者。
    fn release(&self) {
        *self.open.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.cv.notify_all();
    }
}

/// 同步编码看门狗用例的共享记录。
#[derive(Debug, Default)]
struct HangingEncodeLog {
    creates: Vec<std::thread::ThreadId>,
    /// 每次 `encode` 真正开始时的 `(线程, 帧标签)`（标签 = RGBA 首字节）。
    encodes: Vec<(std::thread::ThreadId, u8)>,
}

/// 首个实例的 `encode` 会阻塞在闸门上的假编码器工厂（模拟驱动调用挂死）。
#[derive(Debug)]
struct HangingEncoderFactory {
    log: Arc<Mutex<HangingEncodeLog>>,
    gate: Arc<EncodeGate>,
    creates: Arc<AtomicUsize>,
}

impl VideoEncoderFactory for HangingEncoderFactory {
    fn codec(&self) -> CodecId {
        CodecId::H264
    }

    fn create(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        let index = self.creates.fetch_add(1, Ordering::SeqCst);
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .creates
            .push(std::thread::current().id());
        Ok(Box::new(HangingEncoder {
            width,
            height,
            bitrate: target_bitrate_kbps,
            fps: u32::from(max_fps),
            hang: index == 0,
            log: Arc::clone(&self.log),
            gate: Arc::clone(&self.gate),
        }))
    }
}

/// 与 [`HangingEncoderFactory`] 配套的假编码器：`hang == true` 时 `encode` 永久阻塞在
/// 闸门上；否则吐 `[0,0,0,1, 帧标签, 关键帧标志]`。
struct HangingEncoder {
    width: u32,
    height: u32,
    bitrate: u32,
    fps: u32,
    hang: bool,
    log: Arc<Mutex<HangingEncodeLog>>,
    gate: Arc<EncodeGate>,
}

impl VideoEncoderApi for HangingEncoder {
    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn bitrate_kbps(&self) -> u32 {
        self.bitrate
    }

    fn fps(&self) -> u32 {
        self.fps
    }

    fn set_bitrate(&mut self, kbps: u32) -> RemoteResult<()> {
        self.bitrate = kbps;
        Ok(())
    }

    fn set_fps(&mut self, fps: u8) -> RemoteResult<()> {
        self.fps = u32::from(fps);
        Ok(())
    }

    fn encode(
        &mut self,
        rgba: &[u8],
        _src_width: u32,
        _src_height: u32,
        force_keyframe: bool,
    ) -> RemoteResult<EncodedVideo> {
        let tag = rgba.first().copied().unwrap_or(0);
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .encodes
            .push((std::thread::current().id(), tag));
        if self.hang {
            self.gate.wait();
        }
        Ok(EncodedVideo {
            data: vec![0, 0, 0, 1, tag, if force_keyframe { 0x65 } else { 0x41 }],
            keyframe: force_keyframe,
        })
    }
}

/// 编码线程挂死（驱动调用永不返回）→ 看门狗超时 → 放弃在飞帧（IDR 计数归零、保留关键帧
/// 请求）→ 重启 `rt-encode` 线程 → 新编码器创建并强制 IDR 恢复出帧；旧线程的迟到回执被
/// 丢弃，不影响后续帧。
#[expect(
    clippy::too_many_lines,
    reason = "挂死→超时→恢复→迟到回执丢弃是一条连续时序，拆开反而要把同一组通道/工厂反复传参"
)]
#[tokio::test]
async fn encode_watchdog_timeout_restarts_thread_and_recovers_with_new_encoder() {
    let log = Arc::new(Mutex::new(HangingEncodeLog::default()));
    let gate = Arc::new(EncodeGate::default());
    let creates = Arc::new(AtomicUsize::new(0));
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(4);
    let cancel = CancellationToken::new();
    let tracker = IdrTracker::new();
    let task = spawn_encode_with(
        Duration::from_millis(100),
        Arc::clone(&tracker),
        CodecId::H264,
        Arc::new(HangingEncoderFactory {
            log: Arc::clone(&log),
            gate: Arc::clone(&gate),
            creates: Arc::clone(&creates),
        }),
        no_fallback(CodecId::H264),
        out_tx,
        job_rx,
        cancel,
    );

    // 首帧：创建编码器后在 `encode` 里挂死（模拟驱动调用永不返回）。
    job_tx
        .send(encode_job(shaded(0, 64, 48, 0xA1), true))
        .await
        .expect("投递首帧");
    assert!(matches!(
        next_frame(&mut out_rx).await,
        SessionMessage::ScreenConfig { .. }
    ));
    wait_for(|| {
        log.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .encodes
            .len()
            == 1
    })
    .await;
    assert_eq!(tracker.in_flight(), 1, "挂起首帧的 IDR 应已登记在途");

    // 看门狗超时：放弃在飞帧、IDR 守卫由 Drop 销账一次（计数归零），编码线程重启。
    wait_for(|| tracker.in_flight() == 0).await;
    assert_eq!(
        creates.load(Ordering::SeqCst),
        1,
        "超时前只创建过一次编码器"
    );

    // 第二帧：在**新**线程上重建编码器（create），并因保留的关键帧请求强制 IDR。
    job_tx
        .send(encode_job(shaded(0, 64, 48, 0xB2), false))
        .await
        .expect("投递恢复帧");
    assert!(
        matches!(
            next_frame(&mut out_rx).await,
            SessionMessage::ScreenConfig { .. }
        ),
        "超时清空已下发状态后应重发 ScreenConfig"
    );
    let (flags, width, height, _, data) = next_packet(&mut out_rx).await;
    assert_eq!((width, height), (64, 48));
    assert_ne!(
        flags & VIDEO_FLAG_KEYFRAME,
        0,
        "重建后的首帧必须补上保留的关键帧请求（IDR）"
    );
    assert_eq!(data[4], 0xB2, "恢复帧必须来自第二帧内容（不是挂死那一帧）");
    assert_eq!(creates.load(Ordering::SeqCst), 2, "超时恢复应重建编码器");
    assert_eq!(
        tracker.in_flight(),
        1,
        "只有恢复帧这一张 IDR 交到写任务（旧帧的已销账，不重复/不泄漏）"
    );
    tracker.on_idr_written(crate::clock::now_us());
    assert_eq!(tracker.in_flight(), 0, "写任务完成后 IDR 计数应归零");

    // 放行挂死的旧线程：它迟到的回执必须被丢弃，且不干扰后续帧。
    gate.release();
    job_tx
        .send(encode_job(shaded(0, 64, 48, 0xC3), false))
        .await
        .expect("投递后续帧");
    let (flags, _, _, _, data) = next_packet(&mut out_rx).await;
    assert_eq!(
        flags & VIDEO_FLAG_KEYFRAME,
        0,
        "后续帧同几何且无关键帧请求，应是 P 帧"
    );
    assert_eq!(data[4], 0xC3);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), out_rx.recv())
            .await
            .is_err(),
        "旧线程迟到回执不得变成出站帧"
    );

    drop(job_tx);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应退出")
        .expect("编码任务不应 panic");
    let log = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(log.encodes.len(), 3, "三帧各自只应进入 encode 一次");
    assert_eq!(
        log.encodes.iter().map(|(_, tag)| *tag).collect::<Vec<_>>(),
        [0xA1, 0xB2, 0xC3]
    );
    assert_ne!(
        log.encodes[1].0, log.encodes[0].0,
        "恢复后的编码必须在重启后的新 rt-encode 线程上执行"
    );
    assert_eq!(
        log.encodes[2].0, log.encodes[1].0,
        "恢复后的后续帧复用同一条新线程"
    );
    assert_eq!(log.creates.len(), 2);
    assert_eq!(
        log.creates[1], log.encodes[1].0,
        "新编码器必须在新 rt-encode 线程上创建"
    );
    assert_eq!(tracker.in_flight(), 0, "收尾后不应残留 IDR 在途计数");
}

/// deferred 编码看门狗用例的共享记录。
#[derive(Debug, Default)]
struct HangingDeferredLog {
    creates: Vec<std::thread::ThreadId>,
    events: Vec<String>,
}

/// 首个实例在第一次阻塞收集（`deferred_collect`）里挂死在闸门上的假 deferred 编码器工厂。
#[derive(Debug)]
struct HangingDeferredFactory {
    log: Arc<Mutex<HangingDeferredLog>>,
    gate: Arc<EncodeGate>,
}

impl VideoEncoderFactory for HangingDeferredFactory {
    fn codec(&self) -> CodecId {
        CodecId::H264
    }

    fn create(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        let index = {
            let mut log = self.log.lock().unwrap_or_else(PoisonError::into_inner);
            let index = log.creates.len();
            log.creates.push(std::thread::current().id());
            index
        };
        Ok(Box::new(HangingDeferredEncoder {
            width,
            height,
            bitrate: target_bitrate_kbps,
            fps: u32::from(max_fps),
            hang: index == 0,
            hung: false,
            log: Arc::clone(&self.log),
            gate: Arc::clone(&self.gate),
            in_flight: VecDeque::new(),
        }))
    }
}

/// 与 [`HangingDeferredFactory`] 配套的假 deferred 编码器：`deferred_submit` 进在飞队列，
/// 阻塞 `deferred_collect` 弹出最老一帧；首个实例的第一次阻塞收集挂死在闸门上。
struct HangingDeferredEncoder {
    width: u32,
    height: u32,
    bitrate: u32,
    fps: u32,
    hang: bool,
    hung: bool,
    log: Arc<Mutex<HangingDeferredLog>>,
    gate: Arc<EncodeGate>,
    in_flight: VecDeque<(u8, bool)>,
}

impl VideoEncoderApi for HangingDeferredEncoder {
    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn bitrate_kbps(&self) -> u32 {
        self.bitrate
    }

    fn fps(&self) -> u32 {
        self.fps
    }

    fn set_bitrate(&mut self, kbps: u32) -> RemoteResult<()> {
        self.bitrate = kbps;
        Ok(())
    }

    fn set_fps(&mut self, fps: u8) -> RemoteResult<()> {
        self.fps = u32::from(fps);
        Ok(())
    }

    fn encode(
        &mut self,
        rgba: &[u8],
        _src_width: u32,
        _src_height: u32,
        force_keyframe: bool,
    ) -> RemoteResult<EncodedVideo> {
        let tag = rgba.first().copied().unwrap_or(0);
        Ok(EncodedVideo {
            data: vec![0, 0, 0, 1, tag, if force_keyframe { 0x65 } else { 0x41 }],
            keyframe: force_keyframe,
        })
    }

    fn supports_deferred_output(&self) -> bool {
        true
    }

    fn deferred_pending(&self) -> usize {
        self.in_flight.len()
    }

    fn deferred_submit(&mut self, frame: &RawFrame, force_keyframe: bool) -> RemoteResult<()> {
        let tag = frame.rgba.first().copied().unwrap_or(0);
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .events
            .push(format!("submit:{tag:02x}:{force_keyframe}"));
        self.in_flight.push_back((tag, force_keyframe));
        Ok(())
    }

    fn deferred_collect(&mut self, timeout: Duration) -> RemoteResult<DeferredCollect> {
        if self.hang && !self.hung {
            self.hung = true;
            self.log
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .events
                .push("collect-hang".to_owned());
            self.gate.wait();
        }
        if timeout.is_zero() {
            return Ok(DeferredCollect::Pending);
        }
        match self.in_flight.pop_front() {
            Some((tag, keyframe)) => Ok(DeferredCollect::Ready(EncodedVideo {
                data: vec![0, 0, 0, 1, tag, if keyframe { 0x65 } else { 0x41 }],
                keyframe,
            })),
            None => Ok(DeferredCollect::Pending),
        }
    }
}

/// deferred 流水下编码线程在收集输出时挂死：看门狗超时放弃**挂起元数据**并保留其关键帧
/// 请求（IDR 计数归零），重启线程；重建后的新编码器以 IDR 提交首帧，后续配对/收尾 flush
/// 均正常，旧线程迟到回执被丢弃。
#[expect(
    clippy::too_many_lines,
    reason = "deferred 挂死→超时放弃挂起元数据→重建→配对/收尾 flush 是一条连续时序，拆开反而要反复传参"
)]
#[tokio::test]
async fn encode_watchdog_timeout_abandons_deferred_metas_and_rearms_keyframe() {
    let log = Arc::new(Mutex::new(HangingDeferredLog::default()));
    let gate = Arc::new(EncodeGate::default());
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(16);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(8);
    let cancel = CancellationToken::new();
    let tracker = IdrTracker::new();
    let task = spawn_encode_with(
        Duration::from_millis(100),
        Arc::clone(&tracker),
        CodecId::H264,
        Arc::new(HangingDeferredFactory {
            log: Arc::clone(&log),
            gate: Arc::clone(&gate),
        }),
        no_fallback(CodecId::H264),
        out_tx,
        job_rx,
        cancel,
    );
    let rates = EncodeRates::ceiling(EncodeOptions::default());

    // 首帧（IDR）：只提交不出包，元数据与 IDR 守卫挂在 `pending_metas`。
    job_tx
        .send(deferred_job(shaded(0, 64, 48, 0xA1), true, 11, rates))
        .await
        .expect("投递首帧");
    assert!(matches!(
        next_frame(&mut out_rx).await,
        SessionMessage::ScreenConfig { .. }
    ));
    wait_for(|| {
        log.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .events
            .iter()
            .any(|event| event == "submit:a1:true")
    })
    .await;
    assert_eq!(tracker.in_flight(), 1, "挂起首帧的 IDR 应已入账");

    // 第二帧：提交后进入阻塞收集，挂死在闸门上。
    job_tx
        .send(deferred_job(shaded(0, 64, 48, 0xB2), false, 12, rates))
        .await
        .expect("投递第二帧");
    wait_for(|| {
        log.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .events
            .iter()
            .any(|event| event == "collect-hang")
    })
    .await;
    // 看门狗超时：挂起元数据（首帧 IDR）的守卫被销账，计数归零。
    wait_for(|| tracker.in_flight() == 0).await;
    assert_eq!(
        tracker.in_flight(),
        0,
        "超时放弃挂起元数据后 IDR 计数必须归零"
    );

    // 放行旧线程：它迟到回执里的首帧输出必须被丢弃。
    gate.release();

    // 第三帧：重发 ScreenConfig → 新线程重建编码器 → 以保留的关键帧请求（IDR）提交。
    job_tx
        .send(deferred_job(shaded(0, 64, 48, 0xC3), false, 13, rates))
        .await
        .expect("投递重建帧");
    assert!(matches!(
        next_frame(&mut out_rx).await,
        SessionMessage::ScreenConfig { .. }
    ));
    // 第四帧：提交本帧并取回上一帧（第三帧）的输出。
    job_tx
        .send(deferred_job(shaded(0, 64, 48, 0xD4), false, 14, rates))
        .await
        .expect("投递第四帧");
    let (flags, width, height, ts, data) = next_packet(&mut out_rx).await;
    assert_eq!(
        (width, height, ts),
        (64, 48, 13),
        "取回的必须是重建后首帧（不是旧帧）"
    );
    assert_ne!(
        flags & VIDEO_FLAG_KEYFRAME,
        0,
        "被放弃的挂起帧曾要求 IDR，重建首帧必须补上"
    );
    assert_eq!(data[4], 0xC3, "重建首帧的码流必须属于第三帧内容");
    assert_eq!(tracker.in_flight(), 1, "只有重建首帧的 IDR 交到写任务");
    tracker.on_idr_written(crate::clock::now_us());
    assert_eq!(tracker.in_flight(), 0);

    // 收尾 flush 取回第四帧（普通 P 帧）。
    drop(job_tx);
    let (flags, _, _, ts, data) = next_packet(&mut out_rx).await;
    assert_eq!(ts, 14);
    assert_eq!(flags & VIDEO_FLAG_KEYFRAME, 0);
    assert_eq!(data[4], 0xD4);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应退出")
        .expect("编码任务不应 panic");
    assert_eq!(tracker.in_flight(), 0, "收尾后不应残留 IDR 在途计数");
    let log = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        log.creates.len(),
        2,
        "超时恢复必须重建编码器（且只重建一次）"
    );
    assert_ne!(
        log.creates[0], log.creates[1],
        "重建编码器必须在新 rt-encode 线程上"
    );
    assert!(
        log.events.iter().any(|event| event == "submit:c3:true"),
        "重建首帧必须以 IDR 提交：{:?}",
        log.events
    );
    assert!(
        log.events.iter().any(|event| event == "submit:d4:false"),
        "第四帧应正常提交：{:?}",
        log.events
    );
}

/// 推送模式 mock 编码器共享状态。
#[derive(Debug, Default)]
struct PushMockState {
    events: Vec<String>,
    submitted: Vec<(Vec<u8>, bool)>,
    creates: usize,
    /// 下一次 `deferred_submit` 失败（验证推送错误事件 → 重建并保留关键帧请求）。
    fail_next_submit: bool,
    collects: usize,
}

/// 假推送编码器工厂：声明 `supports_deferred_output` + `supports_push_output`，输出在
/// `deferred_collect` 被调用时立刻可取（模拟完成事件已置位）。
#[derive(Debug)]
struct PushMockFactory {
    shared: Arc<Mutex<PushMockState>>,
}

impl PushMockFactory {
    fn new() -> (Arc<Self>, Arc<Mutex<PushMockState>>) {
        let shared = Arc::new(Mutex::new(PushMockState::default()));
        (
            Arc::new(Self {
                shared: Arc::clone(&shared),
            }),
            shared,
        )
    }
}

impl VideoEncoderFactory for PushMockFactory {
    fn codec(&self) -> CodecId {
        CodecId::H264
    }

    fn create(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .creates += 1;
        Ok(Box::new(PushMockEncoder {
            width,
            height,
            bitrate: target_bitrate_kbps,
            fps: u32::from(max_fps),
            shared: Arc::clone(&self.shared),
            in_flight: VecDeque::new(),
        }))
    }
}

/// 推送模式 mock 编码器：提交即入在飞队列，`deferred_collect` 立刻弹出最老一帧。
struct PushMockEncoder {
    width: u32,
    height: u32,
    bitrate: u32,
    fps: u32,
    shared: Arc<Mutex<PushMockState>>,
    in_flight: VecDeque<(Vec<u8>, bool)>,
}

impl VideoEncoderApi for PushMockEncoder {
    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn bitrate_kbps(&self) -> u32 {
        self.bitrate
    }

    fn fps(&self) -> u32 {
        self.fps
    }

    fn set_bitrate(&mut self, kbps: u32) -> RemoteResult<()> {
        self.bitrate = kbps;
        Ok(())
    }

    fn set_fps(&mut self, fps: u8) -> RemoteResult<()> {
        self.fps = u32::from(fps);
        Ok(())
    }

    fn encode(
        &mut self,
        rgba: &[u8],
        _src_width: u32,
        _src_height: u32,
        force_keyframe: bool,
    ) -> RemoteResult<EncodedVideo> {
        let tag = rgba.iter().fold(0u32, |acc, &byte| {
            acc.wrapping_mul(31).wrapping_add(u32::from(byte))
        });
        let mut data = vec![0, 0, 0, 1];
        data.extend_from_slice(&tag.to_be_bytes());
        Ok(EncodedVideo {
            data,
            keyframe: force_keyframe,
        })
    }

    fn supports_deferred_output(&self) -> bool {
        true
    }

    fn supports_push_output(&self) -> bool {
        true
    }

    fn deferred_pending(&self) -> usize {
        self.in_flight.len()
    }

    fn deferred_submit(&mut self, frame: &RawFrame, force_keyframe: bool) -> RemoteResult<()> {
        let data = deferred_frame_tag(frame);
        {
            let mut state = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
            if state.fail_next_submit {
                state.fail_next_submit = false;
                state.events.push("submit-fail".to_owned());
                return Err(RemoteError::Encode("mock 推送提交失败".to_owned()));
            }
            state.events.push("submit".to_owned());
            state.submitted.push((data.clone(), force_keyframe));
        }
        self.in_flight.push_back((data, force_keyframe));
        Ok(())
    }

    fn deferred_collect(&mut self, _timeout: Duration) -> RemoteResult<DeferredCollect> {
        let Some((data, keyframe)) = self.in_flight.pop_front() else {
            return Ok(DeferredCollect::Pending);
        };
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .collects += 1;
        Ok(DeferredCollect::Ready(EncodedVideo { data, keyframe }))
    }
}

/// **推送模型核心**：提交一帧后不等下一帧/不关任务队列，输出就必须立刻推回并写出；
/// 事件循环用 `select!` 在等待采集任务的同时消费推送事件。
#[tokio::test]
async fn push_encode_emits_packet_without_followup_frame() {
    let (factory, state) = PushMockFactory::new();
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(8);
    let cancel = CancellationToken::new();
    let task = spawn_encode(
        CodecId::H264,
        factory,
        no_fallback(CodecId::H264),
        out_tx,
        job_rx,
        cancel,
    );
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    let frame0 = shaded(0, 64, 48, 10);
    let tag0 = deferred_frame_tag(&frame0);
    job_tx
        .send(deferred_job(frame0, true, 1000, rates))
        .await
        .expect("投递首帧");
    assert!(matches!(
        next_frame(&mut out_rx).await,
        SessionMessage::ScreenConfig {
            width: 64,
            height: 48,
            ..
        }
    ));
    // 还没投第二帧：推送路径必须在首帧编码完成时立刻发出来（旧 deferred 预算为 0 会挂到下一帧）。
    let (flags, width, height, capture_ts_us, data) = next_packet(&mut out_rx).await;
    assert_eq!((width, height, capture_ts_us), (64, 48, 1000));
    assert_eq!(data, tag0);
    assert_ne!(flags & VIDEO_FLAG_KEYFRAME, 0);

    // 再连续投两帧，各自编码完成即出包，顺序/元数据按提交配对。
    for (i, shade) in [(1u64, 11u8), (2, 12)] {
        let frame = shaded(0, 64, 48, shade);
        let tag = deferred_frame_tag(&frame);
        job_tx
            .send(deferred_job(frame, false, 1000 + i, rates))
            .await
            .expect("投递后续帧");
        let (flags, width, height, capture_ts_us, data) = next_packet(&mut out_rx).await;
        assert_eq!((width, height, capture_ts_us), (64, 48, 1000 + i));
        assert_eq!(data, tag);
        assert_eq!(flags & VIDEO_FLAG_KEYFRAME, 0);
    }
    drop(job_tx);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应退出")
        .expect("编码任务不应 panic");
    let st = state.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(st.creates, 1, "同几何不应重建编码器");
    assert_eq!(st.submitted.len(), 3);
    assert_eq!(st.collects, 3, "三帧输出均应在各自提交轮次被推送取走");
}

/// 推送错误事件：编码失败 → 放弃挂起元数据、保留关键帧请求、下一帧重建编码器并以 IDR 出包。
#[tokio::test]
async fn push_encode_error_rebuilds_and_rearms_keyframe() {
    let (factory, state) = PushMockFactory::new();
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(8);
    let cancel = CancellationToken::new();
    let task = spawn_encode(
        CodecId::H264,
        factory,
        no_fallback(CodecId::H264),
        out_tx,
        job_rx,
        cancel,
    );
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    let frame0 = shaded(0, 64, 48, 20);
    job_tx
        .send(deferred_job(frame0, true, 2000, rates))
        .await
        .expect("投递首帧");
    assert!(matches!(
        next_frame(&mut out_rx).await,
        SessionMessage::ScreenConfig { .. }
    ));
    let (_, _, _, ts0, data0) = next_packet(&mut out_rx).await;
    assert_eq!(ts0, 2000);
    assert_eq!(data0, deferred_frame_tag(&shaded(0, 64, 48, 20)));

    state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .fail_next_submit = true;
    // 这一帧要求 IDR 但提交失败：请求必须保留到重建后的下一帧。
    let frame1 = shaded(0, 64, 48, 21);
    job_tx
        .send(deferred_job(frame1, true, 2100, rates))
        .await
        .expect("投递失败帧");
    // 等推送错误事件回到编码任务（真实场景下一采集拍自然隔开 16.7 ms）。
    tokio::time::sleep(Duration::from_millis(50)).await;
    let frame2 = shaded(0, 64, 48, 22);
    let tag2 = deferred_frame_tag(&frame2);
    job_tx
        .send(deferred_job(frame2, false, 2200, rates))
        .await
        .expect("投递重建帧");
    let (flags, _, _, ts, data) = next_packet(&mut out_rx).await;
    assert_eq!(ts, 2200, "失败帧不应出包，下一帧必须带重建后的 IDR");
    assert_eq!(data, tag2);
    assert_ne!(
        flags & VIDEO_FLAG_KEYFRAME,
        0,
        "重建首帧必须兑现保留的 IDR 请求"
    );
    drop(job_tx);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应退出")
        .expect("编码任务不应 panic");
    let st = state.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(st.creates, 2, "推送提交错误后必须重建编码器");
    assert!(st.events.iter().any(|event| event == "submit-fail"));
    assert_eq!(st.submitted.len(), 2, "失败帧未入编码，两帧成功提交");
}

/// 推送模式下几何变化：旧几何输出必须先于新 `ScreenConfig` 发出，随后新编码器按新尺寸
/// 重建并推送首帧。
#[tokio::test]
async fn push_encode_drains_old_geometry_before_new_screen_config() {
    let (factory, state) = PushMockFactory::new();
    let (out_tx, mut out_rx) = mpsc::channel::<SessionFrame>(8);
    let (job_tx, job_rx) = mpsc::channel::<EncodeJob>(8);
    let cancel = CancellationToken::new();
    let task = spawn_encode(
        CodecId::H264,
        factory,
        no_fallback(CodecId::H264),
        out_tx,
        job_rx,
        cancel,
    );
    let rates = EncodeRates::ceiling(EncodeOptions::default());
    let frame0 = shaded(0, 64, 48, 30);
    let tag0 = deferred_frame_tag(&frame0);
    let frame1 = shaded(0, 32, 24, 31);
    let tag1 = deferred_frame_tag(&frame1);
    job_tx
        .send(deferred_job(frame0, true, 3000, rates))
        .await
        .expect("投递首帧");
    job_tx
        .send(deferred_job(frame1, false, 3100, rates))
        .await
        .expect("投递几何变化帧");

    // 事件顺序：64x48 配置 → 旧帧包 → 32x24 配置 → 新帧包。
    let mut seen = Vec::new();
    for _ in 0..4 {
        match next_frame(&mut out_rx).await {
            SessionMessage::ScreenConfig { width, height, .. } => {
                seen.push(format!("cfg:{width}x{height}"));
            }
            SessionMessage::VideoPacket {
                width,
                height,
                capture_ts_us,
                data,
                ..
            } => {
                seen.push(format!("pkt:{width}x{height}:{capture_ts_us}"));
                if capture_ts_us == 3000 {
                    assert_eq!(data, tag0);
                } else {
                    assert_eq!(data, tag1);
                }
            }
            other => panic!("未预期的消息: {other:?}"),
        }
    }
    assert_eq!(
        seen,
        [
            "cfg:64x48".to_owned(),
            "pkt:64x48:3000".to_owned(),
            "cfg:32x24".to_owned(),
            "pkt:32x24:3100".to_owned()
        ]
    );
    drop(job_tx);
    tokio::time::timeout(WAIT, task)
        .await
        .expect("编码任务应退出")
        .expect("编码任务不应 panic");
    let st = state.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(st.creates, 2, "几何变化必须重建编码器");
}
