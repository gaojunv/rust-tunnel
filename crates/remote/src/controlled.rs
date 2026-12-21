//! 被控端会话循环：握手鉴权 → 采集编码 → 注入输入 → 心跳。
//!
//! 只在 `enabled == true` 且收到合法 [`rust_tunnel_common::protocol::ControlMessage::RemoteSessionIncoming`]
//! 时才由 [`crate::manager::RemoteManager`] 启动。握手校验失败一律拒绝并记原因；会话结束/
//! 中断立即停循环、关连接。
//!
//! # 采集/编码流水线与常驻线程（阶段 2 / W2-4）
//!
//! 每个被控端会话除 tokio 主循环与 [`writer_loop`] 外，还有两条**常驻 OS 线程**，
//! 分别独占采集调用（[`ScreenSource`]）与编码器实例（[`VideoEncoderApi`]）：
//!
//! ```text
//! 主循环/pacer --std mpsc(串行,至多 1 在途)--> rt-capture(独占 ScreenSource: 采集/补丁压缩/光标)
//!     ^  tokio mpsc(1) 回传结果                         |
//!     +------------------------------------------------+
//!     |-- tokio mpsc(2: EncodeJob) --> 编码任务([`encode_loop`], tokio：去重/重建/退避/统计)
//!                                         |  std mpsc(EncodeWork) + oneshot(结果)
//!                                         v
//!                                      rt-encode(独占 VideoEncoderApi / 工厂创建)
//!     编码任务 --有界(SCREEN_QUEUE)--> 发送(独占 writer_loop)
//! ```
//!
//! - **rt-capture**（每会话一条，`CaptureWorker`）：主循环只在没有采集在途时经标准库通道
//!   投递一个 [`CaptureJob`]（串行语义不变，通道因此不会堆积）；线程里跑 [`run_capture`]
//!   （含补丁 zstd 压缩与光标采样），结果仍经有界(1) tokio 通道回传。看门狗判定某次采集
//!   丢失（panic/挂死）时主循环调用 [`CaptureWorker::restart`]：旧线程受控分离（阻塞调用
//!   返回后因通道关闭自行退出），换一条新线程继续下一拍——与旧 `spawn_blocking` 超时后
//!   仍能重试的语义一致。panic 在 [`catch_unwind`](std::panic::catch_unwind) 内被吞掉，
//!   线程本身存活。
//! - **rt-encode**（每会话一条）：编码器实例从创建到销毁**始终留在同一条线程**，不再每帧
//!   随 `spawn_blocking` 在阻塞线程池间迁移，也消除了每帧一次的任务调度开销。编码任务
//!   （[`encode_loop`]，仍是 tokio 任务）只把「创建（可选）+ 在线重配置 + 编码」打成一个
//!   [`EncodeWork`] 发过去并 `await` 对应的 oneshot 结果；去重、几何重建判定、码率/帧率
//!   在线重配置决策、关键帧去重、静止保活退避、统计窗口、出站背压与 `send_video` 全部留在
//!   tokio 侧。
//! - **编码线程看门狗**：[`encode_loop`] 等编码回执带 [`ENCODE_REPLY_TIMEOUT`]（3 s）上限。
//!   驱动调用挂死（NVENC 提交/收集、重配置等永不返回）时按编码失败处理：放弃在飞挂起元数据
//!   （保留关键帧/强制编码请求）、清空去重基准与已下发状态，并 [`EncodeWorker::restart`] 换
//!   一条新线程；下一帧带 `create` 重建编码器并强制 IDR，会话无需等控制器冻结看门狗断线
//!   重连即可恢复出帧。
//! - **虚拟时钟测试**：所有时间判据（`tokio::time::Instant`、`advance`、保活/退避计时、
//!   看门狗）都留在 tokio 任务里；两条常驻线程只做阻塞调用与通道收发，**不读时钟也不
//!   sleep**，由主循环派发/编码任务逐帧请求驱动。`start_paused` 单测给编码回执看门狗传
//!   `None`（不注册定时器，避免 tokio 自动推进虚拟时间），故其时间语义与改造前完全一致。
//!
//! 采集结果回传后，主循环做补丁状态机/带宽预算/入队，再经有界 [`EncodeJob`] 队列（深度 2）
//! 交给编码任务。背压与丢弃语义不变：见下文「丢弃策略」与 [`encode_loop`]。
//!
//! # 出站五档队列（阶段 10 起）
//!
//! 写半边由**独立写任务**独占（[`writer_loop`]），主循环只投递帧。队列按优先级分成五档，
//! 写任务用 `select! { biased; ... }` 固定按 **close → ctrl → audio → screen → file** 取帧：
//!
//! - **close**：收尾 `Bye`，无界通道，最高优先，不理会取消令牌；
//! - **ctrl**（深度 [`CTRL_QUEUE`]）：心跳/输入/QoS/剪贴板/文件协议小消息，可取消地等、绝不丢；
//! - **audio**（深度 [`AUDIO_QUEUE`]）：`AudioPacket`，只 `try_send`，满则丢最新包（播放侧 PLC
//!   抹平）。排在画面之前，因为音频对时延更敏感，而 96 kbps 的体量不可能饿死画面；
//! - **screen**（深度 [`SCREEN_QUEUE`]）：`VideoPacket`/`RegionUpdate`/`ScreenConfig`，可取消地等、
//!   绝不丢（时域参考链不能断）；
//! - **file**（深度 [`FILE_QUEUE`]）：只有 `FileChunk` 及其收尾（`FileDone`/`FileError`）。主循环
//!   **只在有容量时**用 `try_send` 投递，满了就留在 `file_staging` 下一拍重试——文件分块的生产
//!   因此**永不阻塞主循环**（否则采集会停拍、输入/心跳会停摆）。
//!
//! 分类由纯函数 [`outbound_class`] 决定，新增 `SessionMessage` 变体时编译器会强制在这里归类。
//!
//! **大帧 pacing 只削峰、不重复限速**：真实限速是传输层（UDP 可靠层接收窗口 ≈1.2 MB、TCP
//! 内核流控），应用层按静态码率摊开只会加延迟。所以块间等待的总量被
//! [`PACING_MAX_TOTAL_WAIT`]（20 ms）封住：一帧 392 KB 的 IDR 不再付 310 ms 的 sleep，IDR
//! 期间输入/心跳最多等「一块 + 传输时间」。
//!
//! **丢弃策略是这个管线里最关键的正确性决定**：时域编码的参考链是串起来的，丢掉一个**已编码**
//! 的 P 帧，后续引用它的帧在解码端永远解不出来（花屏且不自愈，只能等下一个 IDR）。所以背压的
//! 出口只能放在**编码之前**——输出队列满就跳过这一帧（等价于降帧率，语义合法），绝不在编码之后
//! 丢弃。**不要把这条改成「编码后丢弃」，那不是优化，是花屏。**
//!
//! 但「静止就不发」不能是绝对的。变化检测是**点采样**网格、存在盲区；编码前的背压出口、
//! 采集看门狗作废结果（此时 `changed` 水位已经推进）也会让「变化确实发生了」却一帧都没
//! 发出去。故静止时仍按 [`UNCHANGED_RESEND_INTERVAL`]（66 ms，见该常量里的实测依据）补编一帧
//! **普通 P 帧**作为
//! 保活——它只绕过「无变化就跳过」这一道闸门，**不会带出 IDR**。少了它，用户看到的是
//! 「远端静止一段时间后，第一次变化要反复几次才出现」。
//!
//! **静止保活自适应退避（阶段 W3-1）**：长期静止时 66 ms 一拍（≈15 fps）的整帧保活仍要
//! ~1–2 Mbps 与可观的编码 CPU，所以静止不是永远按 66 ms 补编。自 [`IDLE_BACKOFF_AFTER`]
//! （1.5 s 无变化、无输入、无强制编码）起，有效保活间隔由 [`effective_resend_interval`]
//! 从 [`UNCHANGED_RESEND_INTERVAL`]（66 ms）每 250 ms 翻一档逐级拉长：
//! 66 → 132 → 264 → 528 → [`IDLE_UNCHANGED_RESEND_MAX`]（1 s，约 2.5 s 到达上限）。
//! 1 s 上限**远低于控制器 3 s 无帧看门狗**（`controller.rs` 的 `NO_FRAME_TIMEOUT`，留 3 倍
//! 余量），所以静止画面不会触发「无帧 → RequestKeyframe → 每 3 s 一张 IDR」的反向恶化；
//! 退避后的保活仍是**普通 P 帧、绝不带 IDR**（不参与 `idr` 计算），静止态编码/发送帧数降
//! ≈15×（静止码率降约一个数量级，真机数值需复测）。
//!
//! **快速唤醒**：任何真实**变化**（编码任务看到 `!unchanged`）或任一**输入事件**（主循环
//! 在收到 `Input` 帧时推进 `input_activity` 代次，见 [`encode_loop`]）都立刻把退避复位回
//! 66 ms；变化帧本身还绕过「无变化就跳过」闸门立即编码。输入同时仍走下面的「输入触发
//! 采集」把下一拍提前到半个周期内，故第一次变化/交互仍及时上屏。退避**只**作用于「下一次
//! 静止保活是否到期」，不碰采集节拍、补丁模式、背压出口、链路预算与关键帧判定。
//!
//! # 输入触发采集
//!
//! 采集节拍是周期性的，而输入事件到达的时刻与节拍相位无关：拖动窗口时最多白等一个周期
//! （30 fps 下 33 ms，且逐次随机），这正是「拖动延迟忽大忽小」的来源。故每次输入注入后
//! 都把下一拍提前到「上一拍之后半个周期」（见 [`input_capture_target`]），交互期间有效
//! 帧率最多翻倍；静止时仍按档位节拍，采集层的像素级变化检测会跳过编码，不额外耗带宽。
//!
//! 提前后的**触发路径零额外等待**：若提前后的目标已到期（`target <= now`），输入分支
//! 结束即回到循环顶部立即派发（不经过 pacer 唤醒或下一轮 `select!`）；若目标在未来，由
//! 节拍线程按新相位到点经 `tick_rx` 唤醒；若输入到达时上一拍采集仍在途，只记
//! `input_capture_pending`，其结果一回传就把下一拍排到 `now`、循环顶部立刻派发。默认帧率仍是
//! 30 fps（用户可选 60/120/144），输入只把采样相位提前、不改帧率上限。
//!
//! # QoS 闭环（阶段 3）
//!
//! 主循环持有 [`RateController`]（AIMD）：每收到一条控制器的 `QosFeedback` 就决策一次，把新的
//! **生效值**（[`EncodeRates`]）交给下一次编码任务。码率/帧率变化由编码任务**在线重配置**
//! （vendor 补丁 6），**不重建、不插 IDR**；只有降编码分辨率（几何变化）才重建 + 强制 IDR。
//! 变化面积**逐帧**喂给 [`RateController::promote_activity`]（只升档，用户一开始操作就放量），
//! 降档仍由每秒反馈的 `observe_activity` 按迟滞处理。详见 [`crate::qos`] 的模块文档。
//!
//! # 编解码协商（阶段 5）
//!
//! 握手加密完成后，控制器先发 `CodecOffer` 声明自己能解码的 codec。被控端**等它到了才开始
//! 采集**（否则首帧可能用了对端解不了的 codec），按「本端有 H.264 编码工厂 && 对端支持 H.264」
//! 选 codec，回一条 `CodecSelect`，再用对应工厂创建编码器。等待有 [`CODEC_OFFER_TIMEOUT`]
//! 上限：超时只记 `warn` 并回退 VP9，绝不永久卡住。版本硬相等已经把老对端挡在握手阶段，
//! 故这里没有额外的兼容分支。
//!
//! # 脏矩形补丁模式（阶段 8，Windows H.264）
//!
//! 桌面静止、只有小面积变化（打字、光标、菜单）时，整帧编码是浪费：一帧 IDR/P 帧要覆盖整个
//! 画面，而实际变了的可能只有几十分之一。协商到 **H.264** 且平台采集源支持时
//! （[`ScreenSource::supports_patches`]），被控端可在连续多次低活跃采集后切到**补丁模式**：
//! 不再走编码器，而是把脏矩形的紧包 NV12（zstd level 1 压缩，压不下去就存原始）装进
//! [`SessionMessage::RegionUpdate`] 直接发出。控制器维护一块持久 NV12 帧缓冲，逐块覆写。
//!
//! 六条硬约束：
//! - **顺序**：补丁必须排在那块全帧基准**之后**。进入模式前先让一帧基准全帧**真正投进出站
//!   队列**（编码任务回报 `base_frame_sent`）之后才切模式；两者走**同一条画面队列**
//!   （`ScreenConfig` 也在其中），故顺序天然成立。发送补丁走 [`OutboundQueues::try_enqueue_screen_or_return`]
//!   （**非阻塞**：主循环绝不能在补丁投递上 `.await`，否则网络拥塞时输入/心跳一并被卡住）。
//! - **补丁先暂存，不因「队列瞬时满」退出**（[`PatchStaging`]）：画面队列只有
//!   [`SCREEN_QUEUE`] 两深，刚进补丁模式时排在前面的基准 IDR 往往还没写完（真机上一帧
//!   ~240 KB 的 IDR 要 190+ ms），第一条补丁必然投不进去。旧实现在这里直接退出补丁模式并
//!   强制 IDR，于是「进入 → 5 ms 后 abort → 再打一个 IDR」形成自激——真机 0.8 秒打出 4 个
//!   ~240 KB 的 IDR。现在整拍补丁整批进有界暂存区、每拍补投，只有暂存区**超龄
//!   （[`PATCH_STAGING_MAX_AGE`]）或超字节上限（[`PATCH_STAGING_MAX_BYTES`]）**才退出——那
//!   才是「写侧真的跟不上」。补丁模式期间**暂停 QoS 闭环**，写侧不会因降档突然变快，所以
//!   上限必须按「一帧 IDR 的写出时间」量级取，不能按一帧补丁的大小取。
//!   退出时：若有**半批**横条已经发出（同批更早的已投递、其余仍暂存），控制端合成缓冲缺块，
//!   必须强制一帧完整 IDR；整批未发的直接丢弃即可——退出后那一帧全帧会整体覆盖。
//! - **进补丁模式用 IDR，退出用 P 帧**：补丁只改控制器侧的合成帧缓冲，**不碰 H.264 参考链**
//!   （补丁模式期间编码器根本不编码），退出后的第一帧只需普通 P 帧。但**基准帧必须是 IDR**：
//!   补丁只覆盖变化矩形，静态区域会长期沿用这一帧，若它继承了一张糊的参考（典型场景：
//!   切浏览器标签导致整页重绘，那一帧被单帧预算压过），整页就再也不会自愈——补丁模式里
//!   编码器不跑，intra refresh 也停了。这里付一个关键帧换「基底一定是整幅重编的」。
//!   其余让参考链/几何失效的事件同样 IDR：会话首帧、`SelectDisplay` / `SetQuality`、
//!   显示器分辨率变化、QoS 降分辨率、编码器重建。
//!
//!   **控制器 `RequestKeyframe` 不退出补丁模式**：它要的正是一张整幅重编的 IDR，而那张 IDR
//!   本身就是合法的**新基准**。所以在补丁模式里收到请求时走 [`PatchMode::begin_rebase`]：
//!   采集切回全帧 → 发一张 IDR → [`PatchMode::poll_base`] 确认它进了画面队列 → 继续补丁。
//!   旧实现把它当退出信号并进 10–20 s 冷却，真机 5 次进入里 3 次被它打断（存活
//!   38/203/292 ms），补丁占比从 28% 掉到 2%——「越改越卡」的直接原因。
//!
//!   顺序不变量在重设时同样成立：暂存区清空（旧补丁会把旧内容盖到新基准上），重设期间到达
//!   的补丁采集结果丢弃（它们的采集时刻早于新基准），补丁要等 `base_frame_sent` 才恢复。
//! - **超预算先拆批，不退出**：单条 `RegionUpdate` 的上限是 32 KiB，单个脏矩形编码后超限时
//!   按行拆成若干横条分多条消息发出（同一拍总量 256 KiB / 最多 8 条）。只有**真的装不下**
//!   （矩形数、单拍总量或条数超限）才回全帧。
//! - **退出即全帧，冷却只惩罚自抖动**：补丁采集失败、活跃度过高、装不下等只回到全帧并
//!   **立刻抓帧**（不插 IDR）；几何真的变了（显示器/缩放）才连带强制 IDR。退出后
//!   [`PATCH_REENTRY_HOLDOFF`]（基础 5 s）内不重新进入，避免「退出 → 整帧 → 再进入 → 再整帧」
//!   的抖动正反馈；若上一次补丁模式**寿命太短**（[`PATCH_SHORT_SESSION`]），冷却按
//!   [`PATCH_REENTRY_HOLDOFF_MAX`] 封顶指数退避——反复抖动的场景正是「每 3 秒一张基准 IDR」
//!   的来源（见 [`PATCH_ENTER_TICKS`] 的真机数据）。**只有内容自己抖**（活跃度/矩形数/预算/
//!   写侧跟不上）才退避；被控制器关键帧请求打断已不再退出，切显示器/画质这类几何重建连冷却
//!   都不设（见 [`PatchExitReason::penalizes_reentry`]）。退出原因经 [`PatchExitReason`] 记一条
//!   `info!`，现场日志不必靠 IDR 间隔反推。
//! - **QoS 闭环在补丁模式下暂停**：控制器此时不解码视频，`decode_ms`/`recv_kbps` 是陈旧值，
//!   喂给 AIMD 只会制造假拥塞。回到全帧后的下一条 `QosFeedback` 自然恢复闭环。

use crate::audio::{AudioSource, AudioState};
use crate::auth::{ack_mac, PendingSessions};
use crate::bw::{BandwidthEstimate, TrendState};
use crate::codec::{vp9_encoder_factory, DeferredCollect, VideoEncoderApi, VideoEncoderFactory};
use crate::crypto::{derive_session_keys, Cipher, EphemeralKeyPair};
use crate::error::{RemoteError, RemoteResult};
use crate::latency::{self, LatencyWindow, Side, Stage};
use crate::migrate::{
    execute_actions, ActionContext, MigratableDuplex, MigrateAction, MigrateEvent, MigrateHandle,
    MigrateMachine, MigrateRuntime,
};
use crate::qos::{Feedback, QosAction, QosDecision, RateController};
use crate::screen::{
    bitrate_permille_for_pixels, scale_bitrate, CaptureInfo, CapturedPatches, Clipboard,
    CursorShape, DisplayInfo, EncodeOptions, EncodeRates, EncoderInfo, InputSink, QualityPreset,
    RawFrame, ScreenPatch, ScreenSource, NATIVE_BITRATE_FACTOR,
};
use crate::session::{
    trusted_rtt, CodecId, HostActivity, HostStats, RegionRect, SessionCodec, SessionEnd,
    SessionFrame, SessionMessage, HEARTBEAT_INTERVAL, LIVENESS_TIMEOUT, MAX_REGION_RECTS,
    QOS_TREND_OVERUSE, QOS_TREND_UNDERUSE, REGION_FLAG_ZSTD, SESSION_PROTO_VERSION,
    VIDEO_FLAG_CONFIG, VIDEO_FLAG_KEYFRAME,
};
use crate::stats::{SessionStats, SessionStatsReporter};
use crate::transfer::{TransferHub, CHUNK_PAUSE};
use crate::transport::{BoxDuplex, TransportPath};
use crate::video::{encode_dimensions, EncodedVideo, MAX_ENCODE_WIDTH, NATIVE_MAX_ENCODE_WIDTH};
use futures_util::{SinkExt as _, StreamExt as _};
use rust_tunnel_common::protocol::RemoteMode;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::{mpsc, watch};
use tokio::time::{interval_at, sleep, timeout, Instant, MissedTickBehavior};
use tokio_util::codec::{FramedRead, FramedWrite};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// 是否启用脏矩形补丁模式。**当前关闭**：远程桌面始终走整帧视频，不再进入补丁模式。
///
/// 保留状态机与相关代码只为可回退/单测；生产路径在能力判定处直接短路。
const PATCH_MODE_ENABLED: bool = false;

/// 是否启用远程控制画面的网络流量限制。
///
/// **已启用**：QoS 闭环（AIMD + 延迟梯度估计）按控制器反馈下调/回升码率与帧率（解码
/// 饱和时降分辨率）；内容面积上限仅对 VP9 生效（H.264/H.265 是峰值受限 VBR，见
/// [`RateController::set_content_caps_enabled`]）；大帧分块 pacing 与出码链路预算令牌桶
/// 按生效码率动态收紧，避免大帧在慢上行上堆出秒级排队。起步用 `start_capacity_probe`
/// 按 [`crate::qos::STARTUP_PROBE_KBPS`] 保守探路，健康反馈再逐秒爬回档位上限。
const NETWORK_LIMITS_ENABLED: bool = true;

/// 等待 `Hello` 的超时。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// 等待控制器 `CodecOffer` 的超时。
///
/// 控制器在握手完成后**立刻**发 offer，正常路径下这个等待几乎不耗时。超时是防御性的：
/// 对端实现异常（或将来某个控制器忘了发）时不能永久卡住，回退 VP9 继续会话。版本硬相等已经
/// 把老对端挡在握手阶段，所以这里不需要兼容分支，只需要「不永久挂起」。
const CODEC_OFFER_TIMEOUT: Duration = Duration::from_secs(5);

/// 收尾 `Bye` 的发送上限。对端可能已停读（写缓冲满），不加限时会让 teardown 永久卡住；`Bye`
/// 只是尽力通知，超时丢弃即可。
const BYE_TIMEOUT: Duration = Duration::from_secs(2);

/// 控制队列深度。
///
/// 控制帧只有几十字节，32 深足以吸收突发，同时把写侧被卡住时的等待时间压在很小量级。
pub(crate) const CTRL_QUEUE: usize = 32;

/// 画面队列深度。
///
/// 这是**编码之后、绝不可丢弃**的队列（见模块文档的丢弃策略），所以它的深度**直接等于链路
/// 上的常驻排队延迟**：`深度 / fps`。4 深在 30 fps 下就是 133 ms 的稳态排队——链路吞吐一旦
/// 接近编码输出码率（QoS 闭环的目标正是如此），队列会长期装满，用户按一次键要等它排空。
///
/// 2 深把这段压到 66 ms，同时仍能吸收一次采集/心跳的抖动。**不必担心丢帧**：背压出口在
/// **编码之前**（编码队列满就跳过这一帧，等价降帧率，语义合法），所以队列浅只是让「编码前
/// 丢帧」更早发生，而不是让已编码的 P 帧丢失（那会断参考链）。
pub(crate) const SCREEN_QUEUE: usize = 2;

/// 文件队列深度。
///
/// 只放 `FileChunk`（[`crate::transfer::CHUNK_SIZE`] = 16 KiB）及其收尾，2 块 ≈ 32 KiB 在途。
/// 主循环只在有空位时取下一块，队列容量就是这个方向唯一的背压。
pub(crate) const FILE_QUEUE: usize = 2;

/// 音频队列深度。
///
/// 音频帧 20 ms、约 270 B；8 深 = 160 ms 的抖动吸收窗口。**满则丢最新包**（播放侧用
/// Opus PLC 抹平），绝不阻塞主循环、也不与画面抢队头——音频排在 ctrl 之后、screen 之前，
/// 因为它的时延比画面更敏感，而 96 kbps 的体量不可能饿死画面。
pub(crate) const AUDIO_QUEUE: usize = 8;

/// 音频写侧判定「陈旧积压」的队列深度（含当前取出的这一包）。
///
/// 4 包 × 20 ms = 80 ms：正常调度抖动攒下 2–3 包时不丢（照常按序写），达到它说明写任务
/// 被大画面帧/背压占住了一段，此时只保留最新包（见 [`writer_loop`] 的 audio 分支）。
const AUDIO_STALE_BACKLOG: usize = 4;

/// 编码侧读数的上报间隔（见 [`EncodeStatsWindow`]）。
const STATS_INTERVAL: Duration = Duration::from_secs(1);

/// 会话内路径迁移的驱动节拍（与控制器侧同一取值，见 `controller.rs` 的 `MIGRATE_TICK`）。
///
/// 被控端不主动发起迁移，tick 只用来判各等待态的超时；2 s 的状态超时因此最多晚 200 ms 生效。
const MIGRATE_TICK: Duration = Duration::from_millis(200);

/// 显示器枚举的复查间隔。
///
/// 窗口枚举在 Windows 上是 `EnumDisplayMonitors`，有可测开销（要进内核问桌面拓扑），所以
/// 不复用采集节拍、也不做每帧检查。热插拔/改分辨率在 5 秒内可见，对用户是可接受的延迟；
/// 当前采集的显示器消失时也不会长期冻结画面（见主循环的 `display_tick` 分支）。
const DISPLAY_RECHECK_INTERVAL: Duration = Duration::from_secs(5);

/// 在途心跳时刻队列的上限（1s 探测、10s 可信上限 ⇒ 8 个足够覆盖任何可信延迟）。
const HEARTBEAT_SENT_CAP: usize = 8;

/// 出站写队列的优先级分类（**控制器与被控端共用**）。
///
/// 分类是纯函数 [`outbound_class`] 的唯一职责：新增 [`SessionMessage`] 变体时，那个 `match`
/// 会因未覆盖而编译失败——避免新消息悄悄落进错误的队列。丢/不丢、能不能 `.await`、会不会
/// 打断参考链，全由类别决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutboundClass {
    /// 收尾 `Bye`：最高优先级，走独立无界通道，不理会取消令牌。
    Close,
    /// 小而敏感的控制帧：可取消地等空位，**绝不丢**。
    Control,
    /// 画面数据（`VideoPacket` / `RegionUpdate` / `ScreenConfig`）：可取消地等空位，**绝不丢**。
    Screen,
    /// 音频数据（`AudioPacket`）：只 `try_send`，满则**丢最新包**（播放侧 PLC 抹平）。
    Audio,
    /// 文件数据块与收尾（`FileChunk` / `FileDone` / `FileError`）：只用 `try_send`，满则暂存。
    File,
}

/// 把一条会话消息归入出站队列类别（纯函数，机械锁见单测）。
///
/// 两个容易归错的点：
/// - `ScreenConfig` 必须与 `VideoPacket` 同队列（它要排在第一个画面包之前）；
/// - `FileDone`/`FileError` 必须排在所有 `FileChunk` 之后，故与数据块同走 file 队列；
///   其余文件协议小消息（列目录/请求/受理）没有数据面顺序约束，走控制队列。
#[must_use]
pub(crate) fn outbound_class(msg: &SessionMessage) -> OutboundClass {
    match msg {
        SessionMessage::Bye { .. } => OutboundClass::Close,
        SessionMessage::VideoPacket { .. }
        | SessionMessage::RegionUpdate { .. }
        | SessionMessage::ScreenConfig { .. } => OutboundClass::Screen,
        SessionMessage::AudioPacket { .. } => OutboundClass::Audio,
        SessionMessage::FileChunk { .. }
        | SessionMessage::FileDone { .. }
        | SessionMessage::FileError { .. } => OutboundClass::File,
        SessionMessage::Hello { .. }
        | SessionMessage::HelloAck { .. }
        | SessionMessage::Input(_)
        | SessionMessage::SelectDisplay { .. }
        | SessionMessage::SetQuality { .. }
        | SessionMessage::Clipboard { .. }
        | SessionMessage::ClipboardRequest
        | SessionMessage::DisplayList(_)
        | SessionMessage::Heartbeat { .. }
        | SessionMessage::HeartbeatAck { .. }
        | SessionMessage::FileListRequest { .. }
        | SessionMessage::FileList { .. }
        | SessionMessage::FileDownloadRequest { .. }
        | SessionMessage::FileUploadRequest { .. }
        | SessionMessage::FileAccept { .. }
        | SessionMessage::RequestKeyframe { .. }
        | SessionMessage::QosFeedback { .. }
        | SessionMessage::CodecOffer { .. }
        | SessionMessage::CodecSelect { .. }
        | SessionMessage::SetFrameRate { .. }
        | SessionMessage::LockScreen
        // 音频状态与启停：小而关键，**绝不能丢**（丢了控制端会停在旧状态）。
        | SessionMessage::AudioStatus { .. }
        | SessionMessage::SetAudioEnabled { .. }
        // 被控端每秒一条的整机遥测：小结构、时延不敏感，但**绝不能丢**，否则控制器的角标
        // 会停在旧读数上——与其它控制帧同档。
        | SessionMessage::HostStats(_)
        // 远端光标形状：极小、**时延敏感**（拖过链接/输入框时用户立刻能看出图标没跟上），
        // 且丢一条就会让控制端一直显示旧光标直到下次变化——绝不能丢，与其它控制帧同档。
        | SessionMessage::CursorShape { .. }
        // 会话内路径迁移（v12）：数量极少、**顺序至关重要**（屏障帧必须是旧流上的最后一条
        // 字节），与其它控制帧同档，绝不能被 screen/audio/file 队列插队。
        | SessionMessage::PathMigratePrepare { .. }
        | SessionMessage::PathMigrateReady { .. }
        | SessionMessage::PathFreeze { .. }
        | SessionMessage::PathFrozen { .. }
        | SessionMessage::PathCommit { .. }
        | SessionMessage::PathAbort { .. } => OutboundClass::Control,
    }
}

/// 画面出码的**链路预算令牌桶**（编码前出口）。
///
/// 为什么需要它：编码器的目标码率 / VBV 管不住**单帧大小**——4K 下 QP 地板（20）优先，
/// 一次整屏重绘（切窗口、最小化回桌面）会连出 5–10 帧 80–120 KB 的 P 帧，60 fps 就是
/// **44–48 Mbps 的瞬时突发**。链路只能排 ~20–25 Mbps，于是中继 / Wi-Fi 缓冲堆 150–500 ms，
/// 平板解码队列（8 帧 = 133 ms）整队溢出 → 断链等 IDR（2026-12-16 真机 A/B：每次切窗口
/// 都丢 9–100 帧）。
///
/// 机制：按 [`RateController::link_budget_kbps`]（上次活跃交付峰值 × 1.25，钳在 4–40 Mbps）
/// 补充字节额度；编码产出 `bytes` 后扣账（可为负）。额度为负时编码任务**跳过可选帧**
/// （不编码、不发送；下一拍采集的新帧自然替换），参考链不受影响——与「出站队列满 → 编码前
/// 跳过」同一原则，只是把触发条件从队列深度换成了字节速率。关键帧 / 强制编码帧**不受限**
/// （恢复优先）。
///
/// `rate_kbps == 0` 表示关闭（控制器侧永远如此；单测默认为 0）。
pub(crate) struct EncodeBudget {
    rate_kbps: AtomicU32,
    state: Mutex<BudgetState>,
}

/// 令牌桶状态：`tokens` 以字节计（可为负 = 欠账），`last` 为上次结算时刻。
struct BudgetState {
    tokens: f64,
    last: std::time::Instant,
    primed: bool,
}

/// 令牌桶容量 = 预算速率 × 该秒数（500 ms 的突发额度；50 Mbps 预算时 ≈ 3.1 MB）。
///
/// 必须明显大于单张 VBV 上限帧（`win-video` 的 VBV 收到 100 ms 码率），且要留出
/// 「自适应 QP 从起步值爬到目标值」所需的几帧额度：4K 整屏滚动冷启动时 QP 每 60 ms 窗口
/// 升 3–6 档，约 3 个窗口（9 帧）才压进均值，期间帧可能持续超额；250 ms 额度会在这几帧里
/// 就欠账跳帧，反过来减少自适应 QP 能看到的帧数、把收敛拖成数秒。0.5 s 额度让收敛先完成，
/// 之后持续超预算（平移/长视频/切换风暴）仍会被跳帧兜底。
const BUDGET_BURST_SECS: f64 = 0.5;

impl EncodeBudget {
    fn new() -> Self {
        Self {
            rate_kbps: AtomicU32::new(0),
            state: Mutex::new(BudgetState {
                tokens: 0.0,
                last: std::time::Instant::now(),
                primed: false,
            }),
        }
    }

    /// 设置预算速率（kbps；0 = 关闭）。
    fn set_rate_kbps(&self, kbps: u32) {
        self.rate_kbps.store(kbps, Ordering::Relaxed);
    }

    /// 按经过的时间补充额度，返回 `(每秒钟字节数, 容量字节数)`；`None` = 关闭。
    fn refill(
        &self,
        now: std::time::Instant,
    ) -> Option<(f64, f64, std::sync::MutexGuard<'_, BudgetState>)> {
        let kbps = self.rate_kbps.load(Ordering::Relaxed);
        if kbps == 0 {
            return None;
        }
        // kbps → 字节/秒；预算数值有界（≤10^5 kbps），f64 精度足够。
        let rate = f64::from(kbps) * 1000.0 / 8.0;
        let capacity = rate * BUDGET_BURST_SECS;
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !st.primed {
            st.tokens = capacity;
            st.primed = true;
        }
        let dt = now.saturating_duration_since(st.last).as_secs_f64();
        st.last = now;
        st.tokens = (st.tokens + dt * rate).min(capacity);
        Some((rate, capacity, st))
    }

    /// 预算允许这一帧编码吗？`false` = 额度为负（欠账），调用方应跳过本帧（不编码）。
    fn admit(&self, now: std::time::Instant) -> bool {
        match self.refill(now) {
            None => true,
            Some((_, _, st)) => st.tokens >= 0.0,
        }
    }

    /// 编码产出 `bytes` 后扣账。
    fn charge(&self, bytes: usize, now: std::time::Instant) {
        if let Some((_, _, mut st)) = self.refill(now) {
            #[expect(
                clippy::cast_precision_loss,
                reason = "单帧字节数 ≤ 数 MB，远小于 2^53，f64 精确"
            )]
            {
                st.tokens -= bytes as f64;
            }
        }
    }
}

/// 出站写侧的四个发送端（会话主循环持有）。
///
/// `file_staging` 是文件类消息的**暂存区**：file 队列满时消息留在这里、下一拍重试，主循环
/// 因此永远不必为文件数据 `.await`。它保持 FIFO，所以 `FileDone`/`FileError` 不会越过尚未
/// 投递的 `FileChunk`。
///
/// `screen_pacing_kbps` 与接收端共享同一个原子：主循环在 QoS 生效值变化时写，写任务发送大帧
/// 时读（见 [`pacing_plan`]）。用共享原子而不是加一条控制消息，是因为它只是「一个数字」，且
/// 写任务不能为了拿到最新值而去等队列。
pub(crate) struct OutboundQueues {
    ctrl: mpsc::Sender<SessionFrame>,
    audio: mpsc::Sender<SessionFrame>,
    screen: mpsc::Sender<SessionFrame>,
    file: mpsc::Sender<SessionFrame>,
    close: mpsc::UnboundedSender<SessionFrame>,
    file_staging: VecDeque<SessionMessage>,
    screen_pacing_kbps: Arc<AtomicU32>,
    /// 编码任务与主循环共享：主循环写预算速率，编码任务做准入与扣账。
    encode_budget: Arc<EncodeBudget>,
}

/// [`OutboundQueues`] 的另一半：四个接收端，整体移交给 [`writer_loop`]。
pub(crate) struct OutboundReceivers {
    ctrl: mpsc::Receiver<SessionFrame>,
    audio: mpsc::Receiver<SessionFrame>,
    screen: mpsc::Receiver<SessionFrame>,
    file: mpsc::Receiver<SessionFrame>,
    close: mpsc::UnboundedReceiver<SessionFrame>,
    /// 画面发送 pacing 的目标码率（kbps，0 = 关闭；见 [`OutboundQueues::set_screen_pacing_kbps`]）。
    screen_pacing_kbps: Arc<AtomicU32>,
}

impl OutboundQueues {
    /// 建立四个通道。返回的接收端必须移交给 [`writer_loop`]。
    #[must_use]
    pub(crate) fn new() -> (Self, OutboundReceivers) {
        let (ctrl_tx, ctrl_rx) = mpsc::channel(CTRL_QUEUE);
        let (audio_tx, audio_rx) = mpsc::channel(AUDIO_QUEUE);
        let (screen_tx, screen_rx) = mpsc::channel(SCREEN_QUEUE);
        let (file_tx, file_rx) = mpsc::channel(FILE_QUEUE);
        let (close_tx, close_rx) = mpsc::unbounded_channel();
        // 0 = 不 pace：控制器侧从不设置它（大帧 pacing 是被控端的发送侧策略）。
        let screen_pacing_kbps = Arc::new(AtomicU32::new(0));
        (
            Self {
                ctrl: ctrl_tx,
                audio: audio_tx,
                screen: screen_tx,
                file: file_tx,
                close: close_tx,
                file_staging: VecDeque::new(),
                screen_pacing_kbps: Arc::clone(&screen_pacing_kbps),
                encode_budget: Arc::new(EncodeBudget::new()),
            },
            OutboundReceivers {
                ctrl: ctrl_rx,
                audio: audio_rx,
                screen: screen_rx,
                file: file_rx,
                close: close_rx,
                screen_pacing_kbps,
            },
        )
    }

    /// 设置画面大帧的分段 pacing 目标码率（kbps；0 = 关闭）。
    ///
    /// 只在被控端、且只在 `encode = rate.current()` 更新之后调用——它必须与编码器的在线码率
    /// 保持同一个值，否则 pacing 会按一个已经不存在的码率摊开。
    pub(crate) fn set_screen_pacing_kbps(&self, kbps: u32) {
        self.screen_pacing_kbps.store(kbps, Ordering::Relaxed);
    }

    /// 当前 pacing 目标码率（kbps；0 = 关闭）。只在单测里读回验证，线上没有读者。
    #[cfg(test)]
    pub(crate) fn screen_pacing_kbps(&self) -> u32 {
        self.screen_pacing_kbps.load(Ordering::Relaxed)
    }

    /// 设置画面出码的链路预算速率（kbps；0 = 关闭；见 [`EncodeBudget`]）。
    pub(crate) fn set_link_budget_kbps(&self, kbps: u32) {
        self.encode_budget.set_rate_kbps(kbps);
    }

    /// 编码任务持有的令牌桶（与主循环共享同一个 `Arc`）。
    pub(crate) fn encode_budget(&self) -> Arc<EncodeBudget> {
        Arc::clone(&self.encode_budget)
    }

    /// 画面发送端的克隆（编码任务需要独立持有）。
    pub(crate) fn screen_sender(&self) -> mpsc::Sender<SessionFrame> {
        self.screen.clone()
    }

    /// 控制队列的克隆（音频监督任务用它上报 `AudioStatus`）。
    pub(crate) fn ctrl_sender(&self) -> mpsc::Sender<SessionFrame> {
        self.ctrl.clone()
    }

    /// 音频队列的克隆（音频采集任务用它投递 `AudioPacket`）。
    pub(crate) fn audio_sender(&self) -> mpsc::Sender<SessionFrame> {
        self.audio.clone()
    }

    /// 当前画面队列里的在途帧数（QoS 的 `local_backlog` 读数）。
    #[must_use]
    pub(crate) fn screen_backlog(&self) -> usize {
        SCREEN_QUEUE.saturating_sub(self.screen.capacity())
    }

    /// 文件队列是否还有空位（主循环据此决定要不要再读一块）。
    #[must_use]
    pub(crate) fn file_has_room(&self) -> bool {
        self.file.capacity() > 0
    }

    /// 是否有文件类消息在暂存区等重试。
    #[must_use]
    pub(crate) fn has_staged_file(&self) -> bool {
        !self.file_staging.is_empty()
    }

    /// 收尾帧走最高优先级的无界通道（不阻塞、不理会取消）。
    pub(crate) fn close(&self, frame: SessionFrame) {
        // 写任务已退出时丢弃即可：会话已在收尾，没有别的接收者。
        let _ = self.close.send(frame);
    }

    /// 按 [`outbound_class`] 的分类投递一条出站帧。
    ///
    /// # Errors
    /// 取消令牌触发（ctrl/screen 等待空位时）或写任务已结束（通道关闭）时返回错误。
    pub(crate) async fn dispatch_frame(
        &mut self,
        cancel: &CancellationToken,
        frame: SessionFrame,
    ) -> RemoteResult<()> {
        match outbound_class(&frame.message) {
            OutboundClass::Close => {
                self.close(frame);
                Ok(())
            }
            OutboundClass::Control => self.enqueue_ctrl(cancel, frame).await,
            OutboundClass::Audio => self.try_enqueue_audio(frame),
            OutboundClass::Screen => self.enqueue_screen(cancel, frame).await,
            OutboundClass::File => self.try_enqueue_file(frame.message),
        }
    }

    /// 投进控制队列（可取消地等空位，**绝不丢**）。
    ///
    /// 帧的 `lane` 由调用方决定：`QosFeedback`/`RequestKeyframe` 在线上仍是 `Screen` lane，
    /// 但内容小、时延敏感，所以走控制队列。
    ///
    /// # Errors
    /// 取消令牌触发或写任务已结束时返回错误。
    pub(crate) async fn enqueue_ctrl(
        &self,
        cancel: &CancellationToken,
        frame: SessionFrame,
    ) -> RemoteResult<()> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(RemoteError::Cancelled),
            res = self.ctrl.send(frame) => res.map_err(|_| link_closed()),
        }
    }

    /// 投进画面队列（可取消地等空位，**绝不丢**；时域参考链不能断）。
    ///
    /// 只用于**编码任务**（它阻塞在一个独立任务里，阻塞它不会卡住输入/心跳）。会话 `select!`
    /// 主循环**绝不能**调用它——那里等一次队列，输入注入与采集节拍就一起停一次。
    ///
    /// # Errors
    /// 取消令牌触发或写任务已结束时返回错误。
    pub(crate) async fn enqueue_screen(
        &self,
        cancel: &CancellationToken,
        frame: SessionFrame,
    ) -> RemoteResult<()> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(RemoteError::Cancelled),
            res = self.screen.send(frame) => res.map_err(|_| link_closed()),
        }
    }

    /// **非阻塞**地把一条画面帧投进去（补丁路径专用）。
    ///
    /// 返回 `Ok(None)` = 已入队；`Ok(Some(frame))` = 队列已满，帧原样还回来——调用方必须
    /// 自己决定退让策略（补丁路径是放进暂存区等下一拍，见 [`PatchStaging`]）。这里**不等待、
    /// 不丢帧**。把帧还回来而不是只回一个布尔值，是为了让暂存区能原样放回（FIFO，且不必
    /// 为几 KB–32 KiB 的补丁重建一份）。
    ///
    /// # Errors
    /// 写任务已结束（通道关闭）时返回 [`link_closed`]。
    pub(crate) fn try_enqueue_screen_or_return(
        &self,
        frame: SessionFrame,
    ) -> RemoteResult<Option<SessionFrame>> {
        match self.screen.try_send(frame) {
            Ok(()) => Ok(None),
            Err(mpsc::error::TrySendError::Full(frame)) => Ok(Some(frame)),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(link_closed()),
        }
    }

    /// **非阻塞**地把一条音频帧投进音频队列；满则**丢新包**（播放侧 Opus PLC 抹平）。
    ///
    /// 音频不参与「绝不丢」的承诺：它的时延比完整性更重要，而丢一帧的听感代价远小于
    /// 阻塞会话循环或把画面挤出去。序号仍递增，播放侧据此知道有断层。
    ///
    /// # Errors
    /// 写任务已结束（通道关闭）时返回错误。
    pub(crate) fn try_enqueue_audio(&self, frame: SessionFrame) -> RemoteResult<()> {
        match self.audio.try_send(frame) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(link_closed()),
        }
    }

    /// **非阻塞**地把一条文件类消息投进文件队列（满了就暂存，绝不 `.await`）。
    ///
    /// # Errors
    /// 写任务已结束（通道关闭）时返回错误。
    pub(crate) fn try_enqueue_file(&mut self, msg: SessionMessage) -> RemoteResult<()> {
        self.file_staging.push_back(msg);
        self.drain_file()
    }

    /// 把暂存区里的文件消息按序补投（队满即停，保持 FIFO）。
    ///
    /// # Errors
    /// 写任务已结束（通道关闭）时返回错误，暂存区一并清空。
    pub(crate) fn drain_file(&mut self) -> RemoteResult<()> {
        while let Some(msg) = self.file_staging.pop_front() {
            match self.file.try_send(SessionFrame::file(msg)) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(frame)) => {
                    self.file_staging.push_front(frame.message);
                    break;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.file_staging.clear();
                    return Err(link_closed());
                }
            }
        }
        Ok(())
    }
}

/// 在途采集的看门狗时限。
///
/// 采集跑在每会话常驻的 `rt-capture` 线程里（见 [`CaptureWorker`] / [`run_capture`]），结果经
/// 通道回传。阻塞采集若 **panic**（被 `catch_unwind` 吞掉，结果永不回传）或**永久挂住**
/// （Wayland 的 xcap portal 无响应），结果就永远不会回传，采集在途标记会一直亮着、差分器也
/// 随之丢失，表现为「会话还活着、输入与心跳都正常，但画面永久冻结且毫无报错」——比修复前（在
/// 循环里同步采集，卡住会让心跳停摆，relay_server 的 30s 空闲超时把会话踢掉）更难诊断。
///
/// 故给在途采集设一个远大于正常采集耗时的看门狗：正常 1080p 整帧编码是几十毫秒量级，即使
/// Wayland 路径「可能数秒」也远小于这个值。
pub const CAPTURE_WATCHDOG: Duration = Duration::from_secs(10);

/// 连续多少次采集超时后判定采集侧已彻底失效，结束会话。
///
/// 必须有上限：真正「永久挂住」的采集会让每次重试都换一条新采集线程（旧的受控分离），
/// 无上限重试最终会把线程/资源耗光。有上限时，一次偶发卡顿（portal 正忙）只丢一帧并重建
/// 基线，连续卡死才终止会话、把原因交给 UI 显示。
const MAX_CAPTURE_TIMEOUTS: u32 = 3;

/// 静止画面下**保活补编**的最大间隔。
///
/// 「无变化就跳过」的闸门有几处真实盲区，任何一处都会让一次已发生的变化**一帧都没发出去**：
/// - 采集层的像素级检测是**点采样**网格（见 `win-video` 的 `capture::change`），小面积变化
///   可能整个落在采样点之间；
/// - 变化确实检测到了，但出站队列当时是满的，编码前的背压出口把这一帧跳过了；
/// - 采集结果被看门狗判定丢失时，`changed` 的水位已经推进到「已看过」，同一画面不会再被
///   当成新变化。
///
/// 所以静止时也要定期补编一帧：**普通 P 帧、不请求 IDR**，把「变化发生 → 控制器看到画面」
/// 的延迟上界压到 250 ms。代价可忽略：QSV/NVENC 实测静止 P 帧约 3 KB，4 fps ≈ 12 KB/s
/// ≈ 100 kbps（1080p；这一帧同时会喂给控制端的解码器，不会额外触发关键帧）。
///
/// # 为什么是 66 ms（2026-11-18 两组实测）
///
/// 解码侧的 DXVA staging 回读有一个「GPU 空闲后第一次同步」的固定成本（真机 445 ms；本机
/// `decode-stall-probe` 复现 410–500 ms，100% 落在 `Map` 上、与帧大小无关）。它对**帧到达
/// 间隔**极敏感，两台机器各自测出的停顿率：
///
/// | 到达间隔 | 真机 HD 630（`lt3/att2.log`，按 `idle_ms` 分桶） | 本机 Arrow Lake（探针） |
/// |---|---|---|
/// | < 100 ms | 205 帧 **0 次** | 33 / 66 / 100 ms 三档共 **1100 帧 0 次** |
/// | 100–250 ms | 44 帧 6 次（14%） | 200 ms 档 0–19%（两次测量不一致） |
/// | 250–400 ms | 79 帧 34 次（43%） | 250 ms 档 **34%** |
/// | ≥ 500 ms | 19 帧 0 次（样本少，不可外推） | 500 ms 档 65%、1 fps 50% |
///
/// 旧的 250 ms 正好落在最坏区间：静止桌面每秒只有 4 帧，**每一帧都落在停顿带里**，一次
/// 445 ms 的停顿就足以把 4 深解码队列塞满并触发参考链重建（真机 91 秒 27 张 IDR、
/// 164 帧被丢）。66 ms（15 fps）在两台机器上都低于任何已观测阈值（余量 ≥3 倍），把静止
/// 停顿率从 30–43% 压到 0。
///
/// 代价：静止时 15 fps × ~3 KB ≈ **45 KB/s（≈360 kbps）**，编码占用约 25%（QSV 1080p
/// 17 ms/帧）。对一个码率上限 10 Mbps 的会话可以接受，比「每秒一次 445 ms 冻结 + IDR 风暴」
/// 便宜得多。解码侧的回读预算（`win-video` 的 `decode`）是**有意的兜底**：阈值与电源状态
/// 相关（同一台机器 200 ms 档两次测量分别是 19% 与 0%），真卡住时最多丢一两帧重复内容，
/// 不会重建参考链。
///
/// **可调旋钮**：`ControlledConfig::unchanged_resend`（生产路径由 `manager` 传入本常量）。
/// 实测 100 ms 档在两台机器上也都没有停顿，要省带宽可以试 100 ms（≈30 KB/s），但真机
/// 100–250 ms 桶已有 14% 停顿，**不要回到 250 ms**。
///
/// **它只是「活跃 / 刚静止」时的基础间隔**：连续无变化、无输入、无强制编码超过
/// [`IDLE_BACKOFF_AFTER`] 后，有效保活间隔由 [`effective_resend_interval`] 逐档拉长，
/// 上限 [`IDLE_UNCHANGED_RESEND_MAX`]（1 s）。`unchanged_resend == 0`（测试用来锁
/// 「每拍都补编」）时不参与退避。
pub const UNCHANGED_RESEND_INTERVAL: Duration = Duration::from_millis(66);

/// 静止保活**退避**的起始阈值：距上一次「活动」超过它，有效保活间隔开始逐档拉长。
///
/// 「活动」= 真实画面变化（编码任务看到 `!unchanged`）、必须编码的帧（`encode_now`：首帧 /
/// 关键帧请求 / 几何重建 / 补丁基准帧）或任一输入事件到达（主循环在 `Input` 分支推进
/// `input_activity` 代次，见 [`encode_loop`]）。**保活补编本身不算活动**——否则每次补编都会
/// 把计时重置回零，退避永远触发不了。
///
/// 1.5 s 的取值：远长于一次交互停顿（`PATCH_ENTER_TICKS` 量级 ≈0.5 s），不会在两次输入
/// 间隙误判静止；又远短于控制器无帧看门狗（3 s），退避开始后仍留有先发短间隔保活的余量。
pub const IDLE_BACKOFF_AFTER: Duration = Duration::from_millis(1500);

/// 静止保活退避的间隔上限（1 s 一拍）。
///
/// - **仍是普通 P 帧**：与 [`UNCHANGED_RESEND_INTERVAL`] 走同一条补编路径，只绕过「无变化
///   就跳过」闸门，不参与 `idr` 计算，**绝不带出 IDR**；
/// - **必须 `<` 控制器无帧看门狗**：`controller.rs` 的 `NO_FRAME_TIMEOUT` 是 3 s，1 s 只占
///   预算的 1/3（留 3 倍相位/调度抖动余量）。若退避上限接近或超过 3 s，控制器会对静止
///   画面判「无帧」→ 发 `RequestKeyframe` → 每 3 s 一张整帧 IDR，反而更糟；
/// - **收益量级**：有效间隔从 66 ms（≈15 fps）拉到 1 s（1 fps），静止态**编码/发送帧数降
///   ≈15×**，码率同量级下降（期望 ≈10×：真机记录的静止整帧保活 ~1–2 Mbps 应回落约一个
///   数量级；精确值待真机复测）。采集仍按 `EncodeRates::capture_interval` 节拍跑，退避只省
///   编码与发送，不改变化检测的采集节拍。
pub const IDLE_UNCHANGED_RESEND_MAX: Duration = Duration::from_millis(1000);

/// 静止保活退避的**阶梯步长**（250 ms）：超过阈值后每停留这么久，有效间隔翻一倍。
///
/// 阶梯：66 → 132 → 264 → 528 → 1000 ms（自 1.5 s 起，约 1.75 / 2.0 / 2.25 / 2.5 s 各升一档，
/// 最后一档封顶在 [`IDLE_UNCHANGED_RESEND_MAX`]）。分档渐变而不是 1.5 s 处直接跳到 1 s，
/// 是为了让解码侧看到的帧间隔平滑变长，不出现一次 66 ms → 1 s 的突变。
const IDLE_BACKOFF_STEP: Duration = Duration::from_millis(250);

/// 周期性强制关键帧的兜底间隔。
///
/// 正常情况下 IDR 只在参考链真的失效时才发（首帧、`RequestKeyframe`、切显示器/画质、几何
/// 变化）。但如果控制端**整段**收不到帧（丢包风暴、可靠层重传耗尽、控制器看门狗刚好在
/// 400 ms 限频窗口里没发出请求），恢复就只剩「控制器 3s 无帧看门狗 + 限频请求」这一条路，
/// 用户会看到一次以秒计的冻结。
///
/// 10 秒是**兜底**而不是节拍：静止画面下 P 帧保活（[`UNCHANGED_RESEND_INTERVAL`]）已经让
/// 控制端持续有画面，正常会话里这个定时器几乎不会命中；命中时也只多一个 150–400 KB 的 IDR
/// 尖峰（pacing 会把它摊开）。
const PERIODIC_KEYFRAME_INTERVAL: Duration = Duration::from_secs(10);

/// 周期兜底 IDR 是否到期（纯函数，便于锁定各抑制条件）。
///
/// 只有**全帧视频模式 + 没有其它待发关键帧 + 不在补丁退出冷却 + 距上个关键帧超过间隔 +
/// 编码器未启用帧内渐进刷新**时才发。最后一条是关键：启用 GDR（NVENC / NVIDIA MFT）的
/// 编码器每帧刷新一小条宏块、约 1 秒覆盖整屏，参考链持续自愈——再叠 10 秒一张整幅 IDR
/// 只会制造 4K 2 MB 级尖峰（10 Mbps 链路约 1.6 s 写阻塞）。真正的参考链断裂由控制器
/// `RequestKeyframe` 触发强制 IDR 恢复，不依赖这条兜底。
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "纯谓词把五个独立条件摊开传入，便于单测逐条锁定抑制条件"
)]
fn periodic_keyframe_due(
    in_video_mode: bool,
    force_keyframe: bool,
    patch_recent: bool,
    intra_refresh_active: bool,
    last_keyframe_us: u64,
    now_us: u64,
    interval_us: u64,
) -> bool {
    in_video_mode
        && !force_keyframe
        && !patch_recent
        && !intra_refresh_active
        && last_keyframe_us != 0
        && now_us.saturating_sub(last_keyframe_us) >= interval_us
}

/// 大帧 pacing 的最小帧载荷（192 KiB）。
///
/// 只有 IDR / 整屏重绘这类真正的大帧（200–700 KB）才值得付分段写的代价：4K 高熵 40 Mbps
/// 档的普通 P 帧就有 60–190 KB，若从 96 KiB 起每一帧都 sleep 最多 20 ms，写任务吞吐会
/// 掉到 60 fps 以下——快速切窗口的整屏重绘突发里屏队列（深度 2）被塞满，编码前跳帧
/// 20–40 帧（2026-12-16 4K60 视频快速切换实测，最大 P 帧 189 KB）。抬高门槛后 P 帧连续
/// 写，限速仍交给传输层；IDR 的分块削峰保留。
const PACING_MIN_FRAME_BYTES: usize = 192 * 1024;

/// 大帧分段写的块大小（32 KiB）。
///
/// 只作为「一次 `write_all` 写多少」的粒度，让取消与传输层背压有机会在块之间介入；块间
/// sleep 的总量另受 [`PACING_MAX_TOTAL_WAIT`] 约束（真实限速交给传输层）。
const PACING_CHUNK_BYTES: usize = 32 * 1024;

/// 单个块间等待的绝对上限（100 ms）。
///
/// 历史闸门，现在**永远不会先于预算生效**：实际 sleep 由 [`PacingBudget`] 封在
/// [`PACING_MAX_TOTAL_WAIT`]（20 ms）以内，而 20 ms < 100 ms。保留它是为了 `pacing_plan` 的
/// 纯函数语义（单测 `pacing_plan_bounds_chunk_and_gap` 用极端低码率锁定「一帧不会被拖成秒级」）。
const PACING_MAX_GAP: Duration = Duration::from_millis(100);

/// 全部块间等待相对「该帧在目标码率下的自然串行时间」的上限倍数。
///
/// 历史闸门，与 [`PACING_MAX_TOTAL_WAIT`] 叠加。`pacing_plan` 先用它封总量、再用 20 ms 预算
/// 封实际 sleep 次数；真机读数下它从不生效（见 `pacing_caps_never_bind_at_the_real_session_rates`）。
const PACING_MAX_WAIT_FACTOR: u32 = 2;

/// 一帧分块写的**块间等待总预算**（20 ms）。
///
/// **为什么要这条**：分块的本意只是「别把一整帧 400 KB 一次性灌进传输层」，**真正的限速器
/// 是传输层自己**——UDP 打洞路径的用户态可靠层接收窗口是 `MAX_RECV_WINDOW`(1024 段) ×
/// 1200 B ≈ **1.2 MB**（写满即阻塞等 ACK），直连/中继走 TCP，内核也有流控。所以在应用层再按
/// **静态目标码率**摊一遍是**重复限速**，只会加延迟。
///
/// 真机代价（`lt3/att1.log`，91 s）：`pacing_plan` 的 `gap = chunk_natural`
/// （32 KiB / 10 Mbps ≈ **26 ms**），一帧 392 KB 的 IDR 是 13 块 × 26 ms ≈ **310 ms**，而实测
/// `write_us` 峰值正是 **310 ms**（p50 165 ms，平均 213 KB）——传输本身只要几十毫秒，剩下
/// 全是 sleep。IDR 期间 `ctrl`（输入回显/心跳/QoS 反馈）一次都轮不到，控制器 `input_q` 峰值
/// 因此到 **287 ms**。
///
/// 取 **20 ms**：一块的自然时间（26 ms @ 10 Mbps）就已经超过它，所以真机上一帧 IDR 最多只
/// sleep 一次 ≈20 ms（甚至 0 次），其余各块连续写、由传输层背压自然限速。24 ms 的一半 ≈ 一个
/// RTT 的量级（实测 RTT 8–40 ms），再加就回到「为整帧付 300 ms」的老问题。
const PACING_MAX_TOTAL_WAIT: Duration = Duration::from_millis(0);

/// 一帧分块写的块间等待预算（纯逻辑，便于单测锁定「总等待 ≤ [`PACING_MAX_TOTAL_WAIT`]」）。
#[derive(Debug, Clone, Copy)]
struct PacingBudget {
    remaining: Duration,
}

impl PacingBudget {
    fn new() -> Self {
        Self {
            remaining: PACING_MAX_TOTAL_WAIT,
        }
    }

    /// 申请这一块的等待时长：返回 `min(gap, 剩余预算)` 并从预算里扣掉。
    ///
    /// 预算用完后返回零——调用方据此**不再 sleep**、连续写完剩余各块。
    fn take(&mut self, gap: Duration) -> Duration {
        let pause = gap.min(self.remaining);
        self.remaining = self.remaining.saturating_sub(pause);
        pause
    }
}

/// 进入补丁模式的**变化面积**门槛（千分比，3%）：低于它才算「安静」。
///
/// 与 [`PATCH_EXIT_PERMILLE`] 分开是**迟滞**：进入要求连续多次低活跃，退出只要一次高活跃。
/// 共用同一个值会在门槛附近来回抖，每次抖动都要多一次全帧基准帧往返，正好抵消补丁的收益。
const PATCH_ENTER_PERMILLE: u16 = 30;

/// 退出补丁模式的**变化面积**门槛（千分比，8%）：超过它立刻回到全帧。
const PATCH_EXIT_PERMILLE: u16 = 80;

/// 连续多少个**低活跃**采集才请求进入补丁模式（迟滞）。
///
/// **8 拍**。进入判据只吃**视频采集**的结果，而静止桌面上的视频帧几乎全是
/// [`UNCHANGED_RESEND_INTERVAL`]（现为 66 ms ≈ 15 fps）的保活补编，所以一拍 ≈ 66 ms：
/// 8 拍 ≈ **0.53 s** 的连续安静。
///
/// 历史取值必须连着当时的保活节奏看，否则会误读：
/// - 3 拍（更早）在 30 fps 下只有 ≈100 ms，任何一次短暂停顿都被当成静止桌面——真机 64 秒
///   进入 **21 次**、31 张 IDR 占 **43%** 字节，正是「退出 → 整帧 → 再进入 → 再整帧」的
///   正反馈；
/// - 15 拍（上一次改动）在**旧的 250 ms 保活**下，被控端每秒遥测只有 **3–14 fps**（`fps=4`
///   占多数），于是要 **2–4 秒**连续安静才进得去；而补丁模式 e2e 是 5 ms、整帧是 166 ms，
///   这段等待完全是白付的——真机补丁占比因此从 28% 掉到 2%。
/// - 现在保活是 66 ms、静止桌面 ≈15 fps，8 拍 ≈0.53 s：既不会把一次 100 ms 级的停顿当静止，
///   也不会让静止桌面白等几秒。
///
/// **为什么现在敢把门槛从 15 降回 8**：旧值是对「打断 = 退出 + 冷却」的补偿——关键帧请求
/// 一来就退出补丁模式并进入 10–20 s 冷却（真机 5 次进入里有 3 次是 `keyframe_request`，
/// 存活 38/203/292 ms，补丁占比因此从 28% 崩到 2%）。现在打断只重设基准、留在补丁模式
/// （见 [`PatchMode::base_pending`]），误进一次的代价从「一张 IDR + 最长 20 s 冷却」降到
/// 「一张 IDR，然后继续用补丁」，门槛就不必再靠「多等几秒」兜底了。
///
/// **不要用「把基准 IDR 改小」来解决误进**：基准帧必须是整幅重编的 IDR（补丁只覆盖
/// 变化矩形，静态区域长期沿用这一帧，糊了就永不自我修复）。
const PATCH_ENTER_TICKS: u32 = 8;

/// 补丁模式下空补丁（保活）的最大间隔。
///
/// 控制器侧有「长时间无帧」看门狗；补丁模式下没有视频帧，空 `RegionUpdate` 就是它的心跳。
const PATCH_KEEPALIVE: Duration = Duration::from_millis(250);

/// 补丁模式的**固定**采集间隔（30 fps）。
///
/// 补丁本身很小（几 KB），带宽由 [`PatchMode::admit_patch_bytes`] 的窗口兜底，所以帧率不必
/// 跟着视频档位走。反过来，**不能**取 `max(生效帧率间隔, 33ms)`：进入补丁模式时内容上限通常
/// 已经收紧到 UI 档（15 fps → 66 ms），取 max 仍是 66 ms，补丁节拍与「用户操作 → 检测到大
/// 变化 → 退出补丁模式」的延迟都会被拖慢一倍，而这正是本模式要消除的顿挫。
const PATCH_MAX_INTERVAL: Duration = Duration::from_millis(33);

/// 脏矩形 NV12 的 zstd 压缩级别。
///
/// level 1 的编码速度远快于采集节拍，单块几 KB，收益却很明显（桌面文本/色块高度可压）。
const PATCH_ZSTD_LEVEL: i32 = 1;

/// 单条 `RegionUpdate` 的压缩后**总字节**上限（32 KiB）。
///
/// 单条越大，控制端的解压/合成尖峰越明显；取 32 KiB 之后，一个「面积不大但内容复杂」的
/// 脏矩形可以被**拆成若干横条**分多条消息发出，而不是像以前那样一旦超过整批上限就退回全帧。
/// 拆批的理由见 [`PATCH_MAX_TICK_BYTES`]。
const PATCH_MESSAGE_MAX_BYTES: usize = 32 * 1024;

/// 单拍（一次采集）最多发多少条 `RegionUpdate`。
///
/// 超过它说明这一拍的变化量已经大到补丁不比整帧划算，直接回全帧。
const PATCH_MAX_MESSAGES_PER_TICK: usize = 8;

/// 单拍（一次采集）补丁的压缩后**总字节**上限（256 KiB = 8 × 32 KiB）。
///
/// 它同时是「窗口预算」的天花板：补丁窗口兜底最多允许 `PATCH_MAX_BUDGET_KBPS`（2000 kbps）
/// × 1s ≈ 250 KB，更大的单拍批本来就会被 `PatchMode::admit_patch_bytes` 拒绝。
///
/// **为什么从旧的单批 64 KiB 抬到这里**：真机日志里「一个面积不大但内容复杂的脏矩形压缩后
/// 超过 64 KiB」会让补丁模式退出 → 发一整帧 → 0.2 s 后又进入（进入前还要再发一整帧基准帧）
/// → 再次超预算，形成 200–700 ms 的整帧循环，正是角标抖动与卡顿的来源。现在单条消息仍有
/// 32 KiB 上限（控制端不吃尖峰），单拍总量只约束「一次 UI 变化」的规模。
///
/// 拆出来的多条消息是同一条画面 FIFO 上的**独立帧**，控制器按到达顺序**逐条**合成，所以
/// 首块在约「32 KiB / 链路速率」后就能显示，不必等整批发完——这正是它能替代「退回全帧」
/// 的原因（整帧要等编码完成且整帧送达才可见）。
const PATCH_MAX_TICK_BYTES: usize = PATCH_MESSAGE_MAX_BYTES * PATCH_MAX_MESSAGES_PER_TICK;

/// 补丁暂存区允许滞留的**最长时间**（500 ms）。
///
/// 真机日志（Windows → Windows、QSV 1080p@30、会话码率 10 Mbps、路径 Punch）里，一帧
/// 232–246 KB 的 IDR 从入队到写完要 190+ ms（32 KiB/块、块间 26 ms 的 pacing）。画面队列只有
/// [`SCREEN_QUEUE`] 两深，所以「刚进补丁模式」的头几百毫秒里排在前面的基准 IDR 必然占满队列
/// ——这是**瞬态**，不是写侧跟不上。旧实现在第一条补丁投不进去时就退出补丁模式并强制 IDR，
/// 于是每次进入补丁模式都立刻产出又一个 ~240 KB 的 IDR（现场：0.8 秒 4 个）。
///
/// 500 ms ≈ 2.6 个这样的 IDR 写出时间，足以吸收「基准 IDR + 退出的 P 帧」这类正常排队；超过
/// 它就说明补丁真的在被持续丢弃，继续攒只会让控制端画面越来越旧，回全帧重来更划算。
const PATCH_STAGING_MAX_AGE: Duration = Duration::from_millis(500);

/// 补丁暂存区允许滞留的**最大字节数**（256 KiB = 一个满配补丁拍）。
///
/// 与 [`PATCH_STAGING_MAX_AGE`] 是两道互补的闸门：时间管「陈旧」，字节管「内存与迟到量」。
/// 取单拍上限（[`PATCH_MAX_TICK_BYTES`]）而不是更多拍：攒下两拍以上的补丁再发出去，控制端
/// 看到的就是几百毫秒前的画面，已经不如直接回一帧全帧。单拍本身不会超限，所以「空暂存区
/// 接一拍」永远成功——超限只可能来自「之前几拍一直没投出去」。
const PATCH_STAGING_MAX_BYTES: usize = PATCH_MAX_TICK_BYTES;

/// 暂存区里的一条画面消息（补丁或空保活）。
struct StagedScreen {
    /// 已装好的线上帧（`RegionUpdate`）。
    frame: SessionFrame,
    /// 这条消息的补丁载荷字节数（`rects` 的 `data` 总和；空保活为 0）。
    bytes: usize,
    /// 是否是所在补丁批的**首条**。
    ///
    /// 它只服务一件事：区分「整批还没发」与「半批已发出、其余仍滞留」。前者退出补丁模式后
    /// 直接丢弃是安全的（下一帧全帧整体覆盖控制端缓冲）；后者控制端合成缓冲**缺块**，
    /// 退出必须强制一帧完整 IDR 才能修复。
    batch_start: bool,
    /// 进入暂存区的时刻（滞留时长按**头部**这条算）。
    staged_at: std::time::Instant,
}

/// 补丁出站的有界暂存区（语义与 file 档的 `file_staging` 相同，见 [`OutboundQueues`]）。
///
/// 主循环绝不能在补丁投递上 `.await`（那会把输入注入/心跳/采集节拍一起卡住），而画面队列
/// 又只有 [`SCREEN_QUEUE`] 深。满队列时把**整拍**补丁先放这里、下一拍再 `try` 补投，
/// 是「不阻塞」与「补丁绝不丢」之间唯一成立的组合：
/// - 补丁丢了，控制端合成缓冲会永久缺一块（直到下一个 IDR），所以不能像视频帧那样在背压出口
///   直接放弃；
/// - 反过来，攒得太久说明写侧真的跟不上，这时退出补丁模式 + 全帧（必要时 IDR）比继续攒好。
///
/// 整批入区是**原子**的（先算总字节再决定），所以暂存区里不会出现「某批只进了一半」的中间态；
/// 半批只可能来自**投递**过程（`drain` 投到一半队满），由 [`PatchStaging::partial`] 识别。
#[derive(Default)]
struct PatchStaging {
    frames: VecDeque<StagedScreen>,
    bytes: usize,
}

impl PatchStaging {
    fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    fn bytes(&self) -> usize {
        self.bytes
    }

    /// 把**一整拍**补丁放进暂存区；返回 `false` 表示装不下（调用方应退出补丁模式）。
    ///
    /// 先按整批总量判定再入区，故不会出现「半批进暂存区」：要么整批都在，要么一条都没进。
    fn push_batch(&mut self, messages: Vec<SessionMessage>, now: std::time::Instant) -> bool {
        let batch_bytes = messages.iter().fold(0_usize, |acc, msg| {
            acc.saturating_add(usize::try_from(region_update_bytes(msg)).unwrap_or(usize::MAX))
        });
        if self.bytes.saturating_add(batch_bytes) > PATCH_STAGING_MAX_BYTES {
            return false;
        }
        for (index, msg) in messages.into_iter().enumerate() {
            let bytes = usize::try_from(region_update_bytes(&msg)).unwrap_or(usize::MAX);
            self.frames.push_back(StagedScreen {
                frame: SessionFrame::screen(msg),
                bytes,
                batch_start: index == 0,
                staged_at: now,
            });
        }
        self.bytes = self.bytes.saturating_add(batch_bytes);
        true
    }

    /// **非阻塞**地按 FIFO 补投；队满即停、剩余留到下一拍。返回本轮投出的条数。
    ///
    /// `try_send(frame, bytes)` 返回 `Ok(None)` = 已入队；`Ok(Some(frame))` = 队列已满，
    /// 帧原样还回来（保持 FIFO，绝不重建、绝不丢）。这里保持严格 FIFO：后面的消息绝不会
    /// 越过前面没投出去的，所以控制端收到的补丁顺序永远是采集顺序。
    ///
    /// # Errors
    /// 写任务已结束（链路断开）时返回错误，暂存区一并清空。
    fn drain<F>(&mut self, mut try_send: F) -> RemoteResult<usize>
    where
        F: FnMut(SessionFrame, u64) -> RemoteResult<Option<SessionFrame>>,
    {
        let mut sent = 0;
        while let Some(staged) = self.frames.pop_front() {
            let StagedScreen {
                frame,
                bytes,
                batch_start,
                staged_at,
            } = staged;
            match try_send(frame, u64::try_from(bytes).unwrap_or(u64::MAX)) {
                Ok(None) => {
                    self.bytes = self.bytes.saturating_sub(bytes);
                    sent += 1;
                }
                Ok(Some(frame)) => {
                    self.frames.push_front(StagedScreen {
                        frame,
                        bytes,
                        batch_start,
                        staged_at,
                    });
                    break;
                }
                Err(err) => {
                    self.clear();
                    return Err(err);
                }
            }
        }
        Ok(sent)
    }

    /// 暂存区头部是否是**半批**（同批更早的横条已经投出、其余仍滞留）。
    ///
    /// 头部的 `batch_start == false` 等价于「这一批的首条已经离开暂存区」，也就是控制端的
    /// 合成缓冲已经吃到了这批的一部分。整批都在暂存区时返回 `false`。
    fn partial(&self) -> bool {
        self.frames
            .front()
            .is_some_and(|staged| !staged.batch_start)
    }

    /// 头部这条滞留是否已超龄（见 [`PATCH_STAGING_MAX_AGE`]）。
    fn over_age(&self, now: std::time::Instant) -> bool {
        self.frames.front().is_some_and(|staged| {
            now.saturating_duration_since(staged.staged_at) >= PATCH_STAGING_MAX_AGE
        })
    }

    fn clear(&mut self) {
        self.frames.clear();
        self.bytes = 0;
    }
}

/// 退出补丁模式后的**基础重入冷却**（5 秒）。
///
/// 退出原因（超预算、活跃度回升、装不下）往往下一拍就消失；没有冷却时连续
/// [`PATCH_ENTER_TICKS`] 个安静拍就会重新进入，而进入前必须把一整帧基准帧写进
/// 队列——「退出 → 全帧 → 再进入 → 再全帧」因此会变成正反馈。
///
/// **为什么偏偏是 5 秒**（用真机字节数算的，`lt3/att1.log`）：静止桌面的整帧路径是
/// 4 fps × 每帧 2.6–22 KB（均值 ≈11 KB）≈ **44 KB/s**，5 秒 ≈ **220 KB**——正好与一次
/// 进入的基准 IDR（同批日志平均 223 KB）同量级。5 秒因此是「多等」与「多付一张 IDR」的
/// **盈亏平衡点**：再短就为抖动反复付 IDR，再长就让静止桌面在 166 ms 的整帧路径上白待。
///
/// 冷却只对**自抖动**生效（见 [`PatchExitReason::penalizes_reentry`]）：被控制器关键帧
/// 请求打断已经不再退出（见 [`PatchMode::begin_rebase`]），显示器/画质切换也不该连坐。
///
/// **为什么不只是一个固定值**：真机上「用户每隔几秒碰一下鼠标/键盘」的桌面会让补丁模式
/// 反复进入又立刻退出，每次固定 5 秒冷却仍会每 5 秒付一张基准 IDR。所以冷却按上一次补丁
/// 模式的**存活时长**指数退避（见 [`PatchMode::exit`]）：短命会话 5 → 10 → 20 秒，长命
/// 会话（≥ 2 × [`PATCH_SHORT_SESSION`]）归零回到 5 秒。
const PATCH_REENTRY_HOLDOFF: Duration = Duration::from_secs(5);

/// 重入冷却指数退避的**上限**（20 秒）。
///
/// 封顶的理由：退避只是「别让抖动正反馈」，不是想把补丁模式关掉。桌面真的安静下来之后，
/// 用户最迟 20 秒内应回到补丁模式（补丁态的 e2e 实测 5 ms），再长就会让静止桌面长期停在
/// 整帧编码的带宽开销上。
const PATCH_REENTRY_HOLDOFF_MAX: Duration = Duration::from_secs(20);

/// 「短命补丁会话」的判定阈值（2 秒）。
///
/// 存活短于它说明这次进入几乎立刻被打断（用户还在间歇操作，桌面并未真正静止），下一次
/// 冷却翻倍；存活达到它的 2 倍（4 秒）才说明桌面确实静下来了，退避归零。
const PATCH_SHORT_SESSION: Duration = Duration::from_secs(2);

/// 补丁出码的**窗口长度**（带宽保护）。
const PATCH_BANDWIDTH_WINDOW: Duration = Duration::from_secs(1);

/// 补丁出码允许超过当前生效码率的倍数。
///
/// 补丁模式下 QoS 闭环是暂停的（控制器未解码视频，反馈是陈旧值），所以必须自己兜住带宽：
/// 窗口内补丁出码超过 `有效码率 × 本倍数` 就回全帧。2× 给短促的 UI 突发留余量，又不会让
/// 「一个对话框 + 光标闪烁」把链路打满。
const PATCH_BANDWIDTH_FACTOR: u32 = 2;

/// 补丁窗口的码率地板（kbps）：档位目标很低时也允许一点突发。
const PATCH_MIN_BUDGET_KBPS: u32 = 500;

/// 补丁窗口的码率**上限**（kbps）。
///
/// 补丁模式可能在 QoS 的内容上限收紧之前就进入（连续 [`PATCH_ENTER_TICKS`] 拍低活跃
/// ≈500 ms，而面积上限要 2 个 1s 的反馈 tick）。若直接拿 `rate.current()` 的 6/10 Mbps
/// 当预算，补丁窗口的兜底就形同虚设。2 Mbps 对「UI 小面积变化」足够宽裕，超过它就说明该
/// 走全帧了。
const PATCH_MAX_BUDGET_KBPS: u32 = 2000;

/// 等基准帧真正写出的上限。
///
/// 出站队列被背压卡住时基准帧可能迟迟发不出去；不能无限等（否则画面在补丁模式入口处停住）。
/// 超时就放弃本次进入，留在全帧视频路径，下次连续安静再试。
const PATCH_BASE_TIMEOUT: Duration = Duration::from_secs(1);

/// 画面编码模式（见模块文档的「脏矩形补丁模式」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScreenMode {
    /// 全帧视频（编码器出帧）。
    Video,
    /// 脏矩形补丁（不出视频帧，只发 `RegionUpdate`）。
    Patches,
}

/// 退出补丁模式的原因（**只用于日志**，不参与任何判据）。
///
/// 真机日志（info 级）里原先只有「进入脏矩形补丁模式」一条，退出只有个别分支打 `debug!`，
/// 现场只能靠 IDR 间隔反推「为什么又退出了」。这些字符串是排查入口：哪一个闸门在频繁
/// 触发（`activity`？`staging_age`？`keyframe_request`？）直接决定该调哪个常量。
///
/// 取值稳定、简短，便于 grep/统计；`Display` 与 [`Self::as_str`] 同值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatchExitReason {
    /// 画面活跃度回升（超过 [`PATCH_EXIT_PERMILLE`]）。
    Activity,
    /// 脏矩形数量超过 [`MAX_REGION_RECTS`]。
    Rects,
    /// 补丁出码超过窗口预算，或单拍装不进预算。
    Budget,
    /// 补丁暂存区已满（写侧持续跟不上）。
    StagingFull,
    /// 补丁在暂存区滞留超过 [`PATCH_STAGING_MAX_AGE`]。
    StagingAge,
    /// 补丁采集本拍未产出补丁（平台判定不适合补丁）。
    ///
    /// 典型场景是**用户把窗口还原/切回来**：画面一次性大面积变化，平台判定不适合出补丁。
    /// 这是「内容回来了」而不是自抖动——不计冷却、不翻退避（见 [`Self::penalizes_reentry`]），
    /// 否则一次窗口还原会把静止桌面的重入冷却打到 20 s，期间退回 15 fps 整帧保活（1–2 Mbps）。
    NoPatches,
    /// 补丁尺寸与当前编码尺寸不符（几何已变）。
    SizeMismatch,
    /// 补丁模式内重设基准帧（发一张 IDR 重建控制器那块合成缓冲）迟迟写不出去。
    RebaseTimeout,
    /// 切显示器/改画质/显示器热插拔等几何或参考链重建。
    Reconfigure,
    /// 编码任务运行时回退到 VP9（见 [`EncodeFallback`]）：VP9 解码输出是 RGBA，补丁模式依赖
    /// NV12 合成缓冲，必须退出。**非自抖动**（与 [`Self::Reconfigure`] 一样不计冷却）。
    CodecChanged,
}

impl PatchExitReason {
    /// 日志里使用的稳定字符串。
    const fn as_str(self) -> &'static str {
        match self {
            Self::Activity => "activity",
            Self::Rects => "rects",
            Self::Budget => "budget",
            Self::StagingFull => "staging_full",
            Self::StagingAge => "staging_age",
            Self::NoPatches => "no_patches",
            Self::SizeMismatch => "size_mismatch",
            Self::RebaseTimeout => "rebase_timeout",
            Self::Reconfigure => "reconfigure",
            Self::CodecChanged => "codec_changed",
        }
    }

    /// 这次退出该不该让**重入冷却**指数退避（见 [`PATCH_REENTRY_HOLDOFF`]）。
    ///
    /// 退避的语义是「刚进去就被打断，说明桌面没那么静，下次多等一会」。真机日志
    /// （`lt3/att1.log`）里 5 次退出的存活是 38 / 203 / 292 / 326 / 1042 ms，其中 3 次是
    /// `keyframe_request`——那是**控制器**要 IDR，被控端补丁模式并没有抖动，把冷却翻到
    /// 20 s 等于用控制器侧的故障惩罚静止桌面（补丁占比 28% → 2% 的直接原因）。
    ///
    /// 所以只有「内容自己抖」的退出才退避：
    /// - [`Self::Activity`] / [`Self::Rects`] / [`Self::Budget`]：用户间歇操作，进出会循环；
    /// - [`Self::StagingFull`] / [`Self::StagingAge`]：写侧跟不上，刚进去就退出，进去也没用。
    ///
    /// [`Self::NoPatches`] **不算**：它是「本拍不适合补丁」（窗口还原/大面积重绘），退出后
    /// 重新进入本来就要连续 [`PATCH_ENTER_TICKS`] 个安静拍，已自带迟滞；再罚 5–20 s 冷却只会
    /// 让静止桌面长期停在 15 fps 整帧保活上（2026-12-16 切窗口压测里观测到）。
    ///
    /// 几何/参考链重建（[`Self::Reconfigure`] / [`Self::SizeMismatch`] / [`Self::RebaseTimeout`]）
    /// 或 codec 运行时回退（[`Self::CodecChanged`]）不是自抖动：前者是用户主动换显示器/画质，
    /// 后者是编码器创建失败后的一次性降级，恢复后应当立刻能再进（`exit` 对它们连冷却都不设）。
    const fn penalizes_reentry(self) -> bool {
        matches!(
            self,
            Self::Activity | Self::Rects | Self::Budget | Self::StagingFull | Self::StagingAge
        )
    }
}

impl std::fmt::Display for PatchExitReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 补丁模式的状态机（纯逻辑，便于单测锁定进入/退出判据）。
///
/// 时刻用 [`std::time::Instant`]（不是 tokio 的）：它只在本端做「过了多久」的比较，
/// 不参与任何定时器，测试因此可以直接构造时刻、不必推进虚拟时钟。
struct PatchMode {
    /// 当前模式。
    mode: ScreenMode,
    /// 连续「低活跃采集」的次数。
    enter_streak: u32,
    /// 正在等一张**全帧基准**写出，以及它是怎么来的（进入 / 模式内重设）。
    ///
    /// 两种来源合用一个槽位，是因为它们的不变量完全相同（都必须等 `base_frame_sent`，
    /// 都受 [`PATCH_BASE_TIMEOUT`] 约束，超时都必须回到一致的状态），差别只在成功/超时之后
    /// 落到哪个模式、以及是否动 `entered_at`。旧实现只有一个布尔，于是「控制器要 IDR」只能
    /// 走 [`Self::exit`]——那会把补丁模式整个拆掉并进冷却（真机回归的直接原因）。
    base_pending: Option<BaseKind>,
    /// 等待基准帧的截止时刻。
    base_deadline: Option<std::time::Instant>,
    /// 上一次真正发出 `RegionUpdate` 的时刻（空补丁保活用）。
    last_patch_sent: Option<std::time::Instant>,
    /// 补丁出码统计窗口的起点（进入补丁模式时重置）。
    patch_window_start: std::time::Instant,
    /// 本窗口内已发出的补丁字节数。
    patch_window_bytes: u64,
    /// 重入冷却的截止时刻（见 [`PATCH_REENTRY_HOLDOFF`]）：`None` = 不在冷却期。
    holdoff_until: Option<std::time::Instant>,
    /// 本次补丁模式的进入时刻（算存活时长，驱动冷却退避）。`None` = 没进过/已退出。
    entered_at: Option<std::time::Instant>,
    /// 最近一次**真正退出**补丁模式的时刻（`None` = 本会话还没退出过）。
    ///
    /// 只服务一件事：退出后的 [`PERIODIC_KEYFRAME_INTERVAL`] 兜底不该立刻命中。补丁模式里
    /// 编码器根本不出帧，`last_keyframe_us` 会一路陈旧——一次 30 s 的补丁会话之后，退出后
    /// 的第一拍就会看到一个「10 秒没关键帧」的假信号，白插一张 200–400 KB 的 IDR（而参考链
    /// 完好，第一帧 P 帧就够）。
    exited_at: Option<std::time::Instant>,
    /// 下一次退出后要用的重入冷却（基础 [`PATCH_REENTRY_HOLDOFF`]，短命会话翻倍，上限
    /// [`PATCH_REENTRY_HOLDOFF_MAX`]）。
    holdoff_backoff: Duration,
}

/// 正在等的那张全帧基准是怎么来的（见 [`PatchMode::base_pending`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BaseKind {
    /// 连续安静后从视频模式**进入**补丁模式（成功后 `mode = Patches` 并记存活起点）。
    Enter,
    /// 已经在补丁模式里，因控制器 `RequestKeyframe` 需要一张新的 IDR 当基准。
    /// 成功后**留在**补丁模式、不动 `entered_at`、不进冷却。
    Rebase,
}

/// [`PatchMode::poll_base`] 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BaseOutcome {
    /// 基准帧写进画面队列，已进入补丁模式。
    Entered,
    /// 基准帧写进画面队列，补丁模式**继续**（控制器要的那张 IDR 已上路）。
    Rebased,
    /// 进入超时：留在视频模式，连续计数清零。
    EntryAbandoned,
    /// 重设超时：基准帧迟迟写不出去，调用方应 [`exit_patch_mode`] 回全帧。
    RebaseAbandoned,
}

impl PatchMode {
    fn new() -> Self {
        Self {
            mode: ScreenMode::Video,
            enter_streak: 0,
            base_pending: None,
            base_deadline: None,
            last_patch_sent: None,
            patch_window_start: std::time::Instant::now(),
            patch_window_bytes: 0,
            holdoff_until: None,
            entered_at: None,
            exited_at: None,
            holdoff_backoff: PATCH_REENTRY_HOLDOFF,
        }
    }

    /// 记录一批补丁的**出码字节**，并在窗口到点时判断是否超预算。
    ///
    /// 返回 `false` 表示这一批不该发：要么上一窗口的补丁码率超过 `budget_kbps`，要么单批
    /// 本身就超过一个窗口的预算（后者防止一个巨大的补丁批把链路瞬时打满）。补丁模式下
    /// QoS 闭环是暂停的，这里是唯一的带宽兜底。
    fn admit_patch_bytes(&mut self, bytes: u64, now: std::time::Instant, budget_kbps: u32) -> bool {
        let elapsed = now.duration_since(self.patch_window_start);
        if elapsed >= PATCH_BANDWIDTH_WINDOW {
            let kbps = kbps_from_bytes(self.patch_window_bytes, elapsed);
            if kbps > budget_kbps {
                return false;
            }
            self.patch_window_start = now;
            self.patch_window_bytes = 0;
        }
        let budget_bytes = u64::from(budget_kbps).saturating_mul(1000) / 8;
        if bytes > budget_bytes {
            return false;
        }
        self.patch_window_bytes = self.patch_window_bytes.saturating_add(bytes);
        true
    }

    /// 当前是否处于补丁模式（**状态**，含「正在重设基准」的短暂间隙）。
    fn is_patches(&self) -> bool {
        self.mode == ScreenMode::Patches
    }

    /// 本拍采集是否该走**补丁**路径。
    ///
    /// 与 [`Self::is_patches`] 不同：正在等一张新的全帧基准（[`BaseKind::Rebase`]）时，
    /// 补丁模式本身还在（QoS 仍暂停、`HostStats.patch_mode` 仍为真），但采集必须切回**全帧**
    /// ——基准帧只能由编码器产出。若继续采补丁，会产出一批「比基准更旧」的矩形：它们的
    /// `capture_ts` 早于基准帧的采集时刻，排在基准之后到达就会把新画面盖回旧内容。
    fn captures_patches(&self) -> bool {
        self.is_patches() && self.base_pending.is_none()
    }

    /// 最近一次退出补丁模式是否发生在 `window` 之内（供周期 IDR 兜底判「刚离开补丁模式」）。
    fn recently_exited(&self, window: Duration, now: std::time::Instant) -> bool {
        self.exited_at
            .is_some_and(|at| now.saturating_duration_since(at) < window)
    }

    /// 用一次**视频**采集的变化面积推进进入判据。
    ///
    /// 返回 `true` 表示本帧必须作为**基准全帧**：调用方据此置 `force_keyframe` / `force_encode`
    /// 并清 `base_frame_sent`（见模块文档的「顺序」约束）。
    ///
    /// 基准帧是 **IDR** 而不是 P 帧：补丁模式只覆盖变化矩形，剩下的静态区域会被长期沿用，
    /// 所以基底一旦是糊的（例如刚切过浏览器标签、整页重绘那帧被单帧预算压过），整页就会
    /// **一直**糊着不再自愈——补丁模式期间编码器根本不跑，intra refresh 也停了。进补丁模式
    /// 时付一个关键帧（RDP 换桌面时也是这么做的）换「基底一定是整幅重编的」，是这里的取舍。
    fn observe_video(&mut self, changed_permille: u16, now: std::time::Instant) -> bool {
        // 重入冷却：刚退出补丁模式的一段时间内连续安静也**不**重新进入。冷却期内把连续计数
        // 清零，冷却结束后重新从 0 开始累计（见 [`PATCH_REENTRY_HOLDOFF`]）。
        if let Some(until) = self.holdoff_until {
            if now < until {
                self.enter_streak = 0;
                return false;
            }
            self.holdoff_until = None;
        }
        // 已经在等基准帧（进入或重设）：不重复触发（否则每帧都会重置截止时刻）。
        if self.base_pending.is_some() {
            return false;
        }
        if changed_permille <= PATCH_ENTER_PERMILLE {
            self.enter_streak = self.enter_streak.saturating_add(1);
        } else {
            self.enter_streak = 0;
        }
        if self.enter_streak < PATCH_ENTER_TICKS {
            return false;
        }
        self.base_pending = Some(BaseKind::Enter);
        self.base_deadline = Some(now + PATCH_BASE_TIMEOUT);
        true
    }

    /// 补丁模式内**重设基准**：等一张新的 IDR 写出，然后留在补丁模式。
    ///
    /// 控制器发 `RequestKeyframe` 的语义是「我那块持久 NV12 缓冲已经不可信」——它要的正是一张
    /// 整幅重编的 IDR，而这张 IDR 恰恰就是补丁模式要求的**合法基准**。旧实现把它当退出信号
    /// （`exit_patch_mode(KeyframeRequest)` + 10–20 s 冷却），于是「控制器要 IDR」变成「补丁
    /// 模式消失」，真机 5 次进入里 3 次这么被打断，补丁占比从 28% 掉到 2%。
    ///
    /// 重设期间：采集切回全帧（[`Self::captures_patches`] 变假）、补丁暂存区由调用方清空、
    /// 到达的补丁采集结果丢弃——它们都**早于**基准帧的采集时刻，内容已包含在基准里。
    /// 已经在等基准（`Enter` 或又一次 `Rebase`）时返回 `false`：那张基准本来就是 IDR。
    fn begin_rebase(&mut self, now: std::time::Instant) -> bool {
        if !self.is_patches() || self.base_pending.is_some() {
            return false;
        }
        self.base_pending = Some(BaseKind::Rebase);
        self.base_deadline = Some(now + PATCH_BASE_TIMEOUT);
        true
    }

    /// 在采集节拍上推进「等基准帧」的状态。
    fn poll_base(&mut self, base_sent: bool, now: std::time::Instant) -> Option<BaseOutcome> {
        let kind = self.base_pending?;
        if base_sent {
            self.base_pending = None;
            self.base_deadline = None;
            // 基准帧刚写出：保活与带宽窗口都从这里起算。
            self.last_patch_sent = Some(now);
            self.patch_window_start = now;
            self.patch_window_bytes = 0;
            return Some(match kind {
                BaseKind::Enter => {
                    self.mode = ScreenMode::Patches;
                    // 存活时长只在**真正进入**时起算；重设基准不该把一次长命会话重置成
                    // 「刚进去」（那会让下一次退出的冷却退避判错）。
                    self.entered_at = Some(now);
                    BaseOutcome::Entered
                }
                BaseKind::Rebase => BaseOutcome::Rebased,
            });
        }
        if self.base_deadline.is_some_and(|deadline| now >= deadline) {
            self.base_pending = None;
            self.base_deadline = None;
            return Some(match kind {
                BaseKind::Enter => {
                    self.enter_streak = 0;
                    BaseOutcome::EntryAbandoned
                }
                BaseKind::Rebase => BaseOutcome::RebaseAbandoned,
            });
        }
        None
    }

    /// 退出补丁模式并清掉进入判据的历史（几何/参考已失效，需要重新积累）。
    ///
    /// `now` 由调用方传入（而不是内部取 `Instant::now()`）：单测要能直接构造时刻验证冷却，
    /// 不必真的等待 [`PATCH_REENTRY_HOLDOFF`]。
    ///
    /// 冷却按上一次补丁模式的**存活时长**指数退避（见 [`PATCH_SHORT_SESSION`]）：短命会话
    /// 翻倍（5 → 10 → 20 秒，[`PATCH_REENTRY_HOLDOFF_MAX`] 封顶），长命会话归零回基础值。
    /// 真机上「用户每隔几秒碰一下鼠标/键盘」的桌面正是「每 3 秒一张基准 IDR」的来源，固定
    /// 冷却挡不住这种抖动。**退避只对自抖动生效**（[`PatchExitReason::penalizes_reentry`]）：
    /// 被控制器关键帧请求打断、用户切显示器/画质都不该让静止桌面被罚站 20 秒。
    ///
    /// 退出原因在这里统一记一条 `info!`（与「进入脏矩形补丁模式」对称）：调用点只负责给出
    /// [`PatchExitReason`]，不必各打各的日志——现场日志（info 级）里原先什么都看不到，只能
    /// 靠 IDR 间隔反推。只有**真的在补丁模式里**才记（几何重建等也会调用本函数，那时没有
    /// 「退出」可言）。
    fn exit(&mut self, reason: PatchExitReason, now: std::time::Instant) {
        let dwell = self
            .entered_at
            .take()
            .map(|at| now.saturating_duration_since(at));
        let was_patches = self.mode == ScreenMode::Patches;
        if reason.penalizes_reentry() {
            if let Some(dwell) = dwell {
                if dwell < PATCH_SHORT_SESSION {
                    // 进去不到两秒就被内容自己打断：桌面并没真的静下来，下一次冷却翻倍。
                    self.holdoff_backoff = self
                        .holdoff_backoff
                        .saturating_mul(2)
                        .min(PATCH_REENTRY_HOLDOFF_MAX);
                } else if dwell >= PATCH_SHORT_SESSION * 2 {
                    // 撑过两倍阈值：这次进入确实有收益，退避归零。
                    self.holdoff_backoff = PATCH_REENTRY_HOLDOFF;
                }
            }
        } else if dwell.is_some_and(|dwell| dwell >= PATCH_SHORT_SESSION * 2) {
            // 非自抖动的退出也可能是「这次进入确实有收益」：照样允许退避回落，只是绝不上调。
            self.holdoff_backoff = PATCH_REENTRY_HOLDOFF;
        }
        self.mode = ScreenMode::Video;
        self.enter_streak = 0;
        self.base_pending = None;
        self.base_deadline = None;
        // 冷却只对自抖动生效：几何/参考链重建退出后没必要再罚站 5 秒——重新进入本来就要
        // 连续 [`PATCH_ENTER_TICKS`] 个安静拍，那已经是迟滞了。
        //
        // [`PatchExitReason::NoPatches`] 单独处理：给**固定基础冷却**（不翻退避、不吃
        // `holdoff_backoff`）。它常见于「窗口还原/大面积重绘」，不该像自抖动那样被罚到
        // 20 s；但若完全不留冷却，60 fps 采集下 8 个安静拍只要 ~133 ms，会变成「进入 →
        // 下一拍平台判不适合 → 退出 → 再进入」的百毫秒级抖动循环，每次进入还白付一张基准
        // IDR（2026-12-16 真机日志：3 秒内连续进入/退出 10 次、每秒 3 张 IDR）。固定 5 s
        // 既有足够迟滞，也远短于旧的 20 s 锁死。
        let holdoff = if reason == PatchExitReason::NoPatches {
            PATCH_REENTRY_HOLDOFF
        } else if reason.penalizes_reentry() {
            self.holdoff_backoff
        } else {
            Duration::ZERO
        };
        self.holdoff_until = (holdoff > Duration::ZERO).then(|| now + holdoff);
        if was_patches {
            // 周期 IDR 兜底的滞后水位：见 [`Self::recently_exited`]。
            self.exited_at = Some(now);
            let dwell_ms = dwell.map_or(0, |dwell| {
                u64::try_from(dwell.as_millis()).unwrap_or(u64::MAX)
            });
            info!(
                reason = reason.as_str(),
                dwell_ms,
                holdoff_ms = u64::try_from(holdoff.as_millis()).unwrap_or(u64::MAX),
                penalized = reason.penalizes_reentry(),
                "退出脏矩形补丁模式"
            );
        }
    }
}

/// 当前模式下的采集节拍。
///
/// 视频路径跟随生效帧率；补丁路径**固定** [`PATCH_MAX_INTERVAL`]——补丁很小，带宽由
/// `admit_patch_bytes` 兜底，不该被视频侧的内容上限（UI 档 15 fps）拖慢进入/退出判据的检测。
fn capture_tick_period(mode: ScreenMode, encode: &EncodeRates) -> Duration {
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
fn input_capture_target(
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
fn input_capture_pull(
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
fn schedule_capture(capture_tick: &mut CapturePacer, next_capture_at: &mut Instant, at: Instant) {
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
struct CapturePacer {
    slot: Arc<Mutex<PacerSlot>>,
}

/// [`CapturePacer`] 的共享槽：最新目标时刻 + 关闭标记。
struct PacerSlot {
    target: Option<Instant>,
    closed: bool,
}

impl CapturePacer {
    /// 起后台节拍线程：每拍 `set` 新目标，到点向 `tx` 投一个唤醒信号。
    fn spawn(tx: mpsc::Sender<()>) -> Self {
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
    fn set(&self, at: Instant) {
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
fn pacer_loop(lock: &Mutex<PacerSlot>, tx: &mpsc::Sender<()>) {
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
fn display_signature(displays: &[DisplayInfo]) -> Vec<(u32, u32, u32)> {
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
fn encode_target_dims(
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
const CONTENT_CAP_BASE_PIXELS: u64 = 1920 * 1080;

/// 编码面积相对 1080p 的倍数（千分比：1080p = 1000，4K = 4000）。
///
/// 内容上限（UI 1.2 Mbps / Mixed 2.5 Mbps）是在 1080p 上标定的。同一个**比例**的变化
/// 面积在 4K 上是四倍像素，按绝对码率收紧会让每像素比特掉到四分之一，文字就被量化糊
/// （见 [`crate::qos::RateController::set_content_area_permille`]）。这里用
/// **实际编码尺寸**（与视频路径同一套计算）算倍数，交给闭环等比放大。
#[must_use]
fn content_area_permille(frame_width: u32, frame_height: u32, scale: f32, max_width: u32) -> u32 {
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
fn effective_max_encode_width(codec: CodecId, native_resolution: bool) -> u32 {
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
fn session_encode_options(options: EncodeOptions, permille: u32) -> EncodeOptions {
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
fn native_bitrate_permille(pixels: Option<(u32, u32)>, native_active: bool) -> u32 {
    if !native_active {
        return 1000;
    }
    pixels.map_or(NATIVE_BITRATE_FACTOR * 1000, |(width, height)| {
        bitrate_permille_for_pixels(u64::from(width) * u64::from(height))
    })
}

/// 平台采集/编码像素尺寸；平台不单独上报时退回 [`DisplayInfo`]（Windows 的物理像素）。
fn display_encode_pixels(
    screen: &dyn ScreenSource,
    display: Option<&DisplayInfo>,
) -> Option<(u32, u32)> {
    display.map(|display| {
        screen
            .encode_pixels(display.id)
            .unwrap_or((display.width, display.height))
    })
}

/// 把逐帧变化面积喂给内容上限，并在帧率变化时立刻重排采集节拍。
///
/// 升档必须赶在**本帧**编码之前生效：调用方在更新 `last_changed_permille` 之后、构造
/// [`EncodeJob`] 之前调用本函数。
fn refresh_activity(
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

/// 把生效码率同步给发送侧的两层限速：大帧分块 pacing（[`pacing_plan`]）与出码链路预算
/// （[`EncodeBudget`]）。两处都是「一个原子数字」，在主循环更新 QoS 生效值后统一写。
///
/// [`NETWORK_LIMITS_ENABLED`] 关闭时两层限速一律置 0（禁用）。
fn apply_rate_budget(queues: &OutboundQueues, rate: &RateController) {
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
fn transport_estimate_from_wire(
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
fn apply_qos_feedback(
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

/// 退出补丁模式：回到全帧视频，并让采集节拍**立刻**到期（先把用户操作的那一帧抓上来）。
///
/// **不在这里强制关键帧**：补丁不碰参考链，退出后的第一帧 P 帧就能被正确解码。
/// 调用方只在参考链/几何真的失效时（`RequestKeyframe`、切显示器、改缩放）额外置
/// `force_keyframe`。无条件插 IDR 会让每次切窗口/开文件夹都付出一个 150–400 KB 的尖峰。
///
/// 退出同时丢弃暂存区（见 [`PatchStaging`]）并开启重入冷却（[`PATCH_REENTRY_HOLDOFF`]，
/// 按存活时长指数退避），避免「退出 → 整帧 → 立刻再进入 → 再整帧」的抖动正反馈。暂存区
/// 必须在退出时清掉：里面是**旧**画面的补丁，若让它们排到退出后的全帧之后，控制端会把旧
/// 内容盖到新画面上。
///
/// 已发出的**半批**横条由调用方判断（[`PatchStaging::partial`]）并另行强制关键帧——那时
/// 控制端合成缓冲缺块，只有完整 IDR 能修复。
fn exit_patch_mode(
    mode: &mut PatchMode,
    staging: &mut PatchStaging,
    force_encode: &mut bool,
    last_changed_permille: &mut u16,
    capture_tick: &mut CapturePacer,
    next_capture_at: &mut Instant,
    reason: PatchExitReason,
) {
    mode.exit(reason, std::time::Instant::now());
    staging.clear();
    *force_encode = true;
    // 面积未知/刚发生大变化：保守给满面积，别让下一次 1Hz 反馈拿补丁模式里的旧值
    // 把内容上限压回 UI 档（15 fps / 1.2 Mbps）。
    *last_changed_permille = 1000;
    // 立刻抓一帧，并把 `next_capture_at` 一起锚到现在；否则它仍停在未来，下一次输入
    // 提前采集会因为 `target < next_capture_at` 反过来把这个「立刻」推迟。
    schedule_capture(capture_tick, next_capture_at, Instant::now());
}

/// 补丁模式内**重设基准**：发一张 IDR 全帧、留在补丁模式（不退出、不进冷却）。
///
/// 触发点是控制器 `RequestKeyframe`：它那块持久 NV12 合成缓冲已不可信，要的是一张整幅重编
/// 的 IDR——而这张 IDR 恰好满足补丁模式对「基准必须是 IDR」的要求（补丁只覆盖变化矩形，
/// 静态区域会长期沿用基准，基底糊了就永不自我修复）。所以正确动作是「换基底、继续补丁」，
/// 而不是「退出补丁 + 冷却 + 回整帧」，后者把控制器侧的一次故障放大成 10–20 s 的整帧窗口
/// （真机：5 次进入里 3 次被 `keyframe_request` 打断，存活 38/203/292 ms，补丁占比 2%）。
///
/// 三件必须一起做的事：
/// - **清暂存区**：里面是重设之前那批补丁，排到新基准之后会把旧内容盖到新画面上；
/// - **采一帧新的全帧**（`force_keyframe` + `force_encode` + 立刻到期）：基准必须是这一秒的
///   画面，不能复用通道里在途的旧帧；
/// - **清 `base_frame_sent`**：它是「基准已进画面队列」的信号，必须在请求发出前复位，否则
///   一个陈旧的 `true` 会让 [`PatchMode::poll_base`] 当场判定重设完成、补丁立刻恢复。
///
/// 顺序不变量与进入时完全相同：补丁与新基准走**同一条画面 FIFO**，`poll_base` 只在编码任务
/// 确认基准帧**进入出站队列**之后才让 `captures_patches()` 重新为真，所以之后的 `RegionUpdate`
/// 必然排在它后面。
///
/// 返回 `false` 表示没有发起重设（不在补丁模式，或已经在等一张基准帧——那张本来就是 IDR）。
fn rebase_patch_base(
    mode: &mut PatchMode,
    staging: &mut PatchStaging,
    force_keyframe: &mut bool,
    force_encode: &mut bool,
    base_frame_sent: &AtomicBool,
    capture_tick: &mut CapturePacer,
    next_capture_at: &mut Instant,
) -> bool {
    if !mode.begin_rebase(std::time::Instant::now()) {
        return false;
    }
    staging.clear();
    *force_keyframe = true;
    *force_encode = true;
    base_frame_sent.store(false, Ordering::Relaxed);
    schedule_capture(capture_tick, next_capture_at, Instant::now());
    true
}

/// 关键帧请求的**去重窗口**（200 ms）。
///
/// 只吸收「与刚写出的那张 IDR 抢跑」的重复请求：在途 IDR 由 `in_flight` 精确覆盖，这里
/// 兜的是「IDR 刚写完、控制器对同一事件的请求才到」的几十毫秒竞态。
///
/// 历史：旧值 350 ms → 1.2 s（为了压住控制器 660 ms 间隔的成簇重发，避免一次事件 3 张 IDR）
/// → **200 ms**。1.2 s 的依据是「一张 IDR 真正生效要 ~837 ms」，但它把**丢帧事件发生前**
/// 写出的 IDR 也算成了「在途」：2026-12-16 真机（4K60 反复切窗口）里，平板队列溢出后
/// 立刻发出的请求被以 `since_written_ms=Some(345/416/818)` 连续吸收，IDR 直到 1.4–1.6 s 后
/// 才到，用户看到的就是每次切窗口冻结 1.4–1.6 s。控制器侧现在已有指数退避的重试闸门
/// （`KeyframeGate`：400 → 800 → 1600 → 2400 ms），IDR 风暴由它兜住；被控端只该吸收
/// 真正「同一瞬间」的重复请求，不该压住丢帧后的第一次恢复请求。
///
/// 用户手动请求（控制器侧的 `Manual`）与这条路径共用 `SessionMessage::RequestKeyframe`，
/// 线上没有区分字段：做不到「手动立刻生效」而「恢复请求去重」，只能在控制器侧绕开本窗口
/// （例如手动请求先清掉它自己的 `awaiting_keyframe` 再发）。这条限制写在
/// `rt-perf/agent-c.md` 里，改协议不在本次范围。
const KEYFRAME_DEDUP_WINDOW: Duration = Duration::from_millis(200);

/// IDR 在途/刚写出的共享观测点（进程内，**不上线**）。
///
/// 编码任务在**承诺编码一个 IDR** 时入账，写任务在该帧**真正写完**时销账；会话循环据此
/// 吸收重复的关键帧请求（见 [`keyframe_request_is_redundant`]）。
///
/// 与 `base_frame_sent` 分开是刻意的：后者只服务补丁基准帧的**顺序**不变量（「基准帧已进入
/// 出站队列」），语义不能被这里的「IDR 是否已上线」污染；两者的事件点也不同（基准帧是 P 帧
/// 也会置位）。
#[derive(Debug, Default)]
pub(crate) struct IdrTracker {
    /// 已承诺、但还没写完到链路上的 IDR 数（正常只会是 0 或 1，用计数是为了容错/重叠）。
    pending: AtomicU32,
    /// 最近一次 IDR **写完**的时刻（[`crate::clock::now_us`] 的单调微秒；0 = 还没写过）。
    written_us: AtomicU64,
}

impl IdrTracker {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 编码任务：承诺一个 IDR。**在真正编码之前**登记，覆盖「已决定编码 IDR」到「出包」
    /// 那十几毫秒——否则这段时间到达的请求会再插一个 IDR。
    fn commit(&self) {
        self.pending.fetch_add(1, Ordering::Relaxed);
    }

    /// 销账一个 IDR（编码失败/被跳过，或写任务写完）。
    fn release(&self) {
        let _ = self
            .pending
            .try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                value.checked_sub(1)
            });
    }

    /// 写任务：一个 IDR 已经写完（销账并推进「刚写出」时间戳）。
    fn on_idr_written(&self, now_us: u64) {
        self.release();
        self.written_us.store(now_us, Ordering::Relaxed);
    }

    /// 当前在途（已承诺、未写完）的 IDR 数。
    fn in_flight(&self) -> u32 {
        self.pending.load(Ordering::Relaxed)
    }

    /// 最近一次 IDR 写完的时刻（微秒；0 = 还没写过）。
    fn last_written_us(&self) -> u64 {
        self.written_us.load(Ordering::Relaxed)
    }
}

/// 编码任务里的「已承诺 IDR」在途登记（RAII）。
///
/// 承诺点在真正编码之前，而编码循环里有好几条 `continue`（出站队列满、编码器创建/编码失败、
/// 空包）。任何一条没有走到 [`IdrInFlight::handoff`] 的路径都必须销账，否则 `pending` 会
/// 永久卡在 >0，把后续所有关键帧请求都吸收掉。用 `Drop` 兜住比在每个 `continue` 前手写一遍
/// 可靠得多。
struct IdrInFlight {
    tracker: Arc<IdrTracker>,
    armed: bool,
}

impl IdrInFlight {
    fn begin(tracker: Arc<IdrTracker>) -> Self {
        tracker.commit();
        Self {
            tracker,
            armed: true,
        }
    }

    /// 已交给写任务：由它在写完时销账。
    fn handoff(mut self) {
        self.armed = false;
    }
}

impl Drop for IdrInFlight {
    fn drop(&mut self) {
        if self.armed {
            self.tracker.release();
        }
    }
}

/// 一次**外部触发**（控制器 `RequestKeyframe`、补丁半批退出）的关键帧请求是否应被吸收。
///
/// 三种情形都说明已经有一个 IDR 在路上或刚刚上过线，再打一个只是同一幅画面重编一遍：
/// - `force_keyframe` 已为真：上一次请求还没被编码任务消费；
/// - `in_flight > 0`：编码任务已承诺一个 IDR，它还在编码/画面队列/写线途中（真机上一帧
///   IDR 写完要 190+ ms，这段时间最长）；
/// - 最近一次 IDR 写出不超过 [`KEYFRAME_DEDUP_WINDOW`]。
///
/// **只用于外部请求**：周期性 IDR、切显示器/切画质、几何变化、编码器重建是「参考链/几何真的
/// 失效」，必须无条件生效，不走这里。
#[must_use]
fn keyframe_request_is_redundant(
    force_keyframe: bool,
    in_flight: u32,
    last_written_us: u64,
    now_us: u64,
) -> bool {
    if force_keyframe || in_flight > 0 {
        return true;
    }
    let window_us = u64::try_from(KEYFRAME_DEDUP_WINDOW.as_micros()).unwrap_or(u64::MAX);
    last_written_us != 0 && now_us.saturating_sub(last_written_us) < window_us
}

/// 把补丁暂存区按 FIFO 补投进画面队列（**非阻塞**，队满即停）。
///
/// 两条副作用只在**真正入队之后**发生，与旧实现按条投递时一致：
/// - `last_patch_sent` 是补丁保活（空 `RegionUpdate`）的水位，只有发出去才算数；
/// - `meter` 是 QoS 投递率口径，只有真正交给画面队列的字节才计入。
///
/// # Errors
/// 写任务已结束（链路断开）时返回错误。
fn drain_patch_staging(
    staging: &mut PatchStaging,
    queues: &OutboundQueues,
    mode: &mut PatchMode,
    meter: &ScreenSendMeter,
) -> RemoteResult<usize> {
    staging.drain(|frame, bytes| {
        match queues.try_enqueue_screen_or_return(frame)? {
            None => {
                mode.last_patch_sent = Some(std::time::Instant::now());
                meter.add_bytes(bytes);
                Ok(None)
            }
            // 队满：把帧原样还回去，暂存区保序留到下一拍。
            Some(frame) => Ok(Some(frame)),
        }
    })
}

/// 一段已编码（压缩或原始）的横向条块，坐标是**目标帧缓冲**坐标系。
struct EncodedRegion {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    flags: u8,
    data: Vec<u8>,
}

/// 压缩一段紧包 NV12：压缩后**确实更小**才用 [`REGION_FLAG_ZSTD`]，否则存原始（极小块的
/// zstd 帧头开销比省下的字节还多）。
fn encode_nv12(compressor: &mut zstd::bulk::Compressor<'static>, nv12: &[u8]) -> (u8, Vec<u8>) {
    match compressor
        .compress(nv12)
        .ok()
        .filter(|data| data.len() < nv12.len())
    {
        Some(data) => (REGION_FLAG_ZSTD, data),
        None => (0u8, nv12.to_vec()),
    }
}

/// 从矩形的紧包 NV12 里取一段**横向条带**：`[y0, y1)` 行（两个端点都是偶数）的 Y 平面 +
/// 对应的 UV 行。
///
/// 布局是 `Y(width*height) ‖ UV(width*height/2)`、无行填充（见 [`ScreenPatch`]），所以：
/// - Y：`y0*width .. y1*width`
/// - UV 每行 `width` 字节、共 `height/2` 行，起始偏移 `width*height + (y0/2)*width`
///
/// 输出长度固定为 `width*(y1-y0)*3/2`。源缓冲长度不符时返回 `None`（宁可回全帧，也不读越界）。
fn nv12_band(rect: &ScreenPatch, y0: u32, y1: u32) -> Option<Vec<u8>> {
    let width = usize::try_from(rect.width).ok()?;
    let height = usize::try_from(rect.height).ok()?;
    let expected = width.checked_mul(height)?.checked_mul(3)? / 2;
    if rect.nv12.len() != expected {
        return None;
    }
    let top = usize::try_from(y0).ok()?;
    let bottom = usize::try_from(y1).ok()?;
    let y_start = top.checked_mul(width)?;
    let y_end = bottom.checked_mul(width)?;
    let uv_base = width.checked_mul(height)?;
    let uv_start = uv_base.checked_add(top.checked_div(2)?.checked_mul(width)?)?;
    let uv_end = uv_base.checked_add(bottom.checked_div(2)?.checked_mul(width)?)?;
    let mut band = Vec::with_capacity((y_end - y_start) + (uv_end - uv_start));
    band.extend_from_slice(rect.nv12.get(y_start..y_end)?);
    band.extend_from_slice(rect.nv12.get(uv_start..uv_end)?);
    Some(band)
}

/// 编码矩形 `[y0, y1)` 这一段行；超出单条消息上限时按高度二分递归，直到每段都装得下。
///
/// 切点取 `(span / 2) & !1`：**两个半区的高度都是偶数**（`y0` 本身是偶数，故子段的起点也
/// 是偶数），且都至少 2 行。所有递归产出的条带按顺序首尾相接、**无缝且无重叠**地覆盖原矩形。
fn encode_region_range(
    compressor: &mut zstd::bulk::Compressor<'static>,
    rect: &ScreenPatch,
    y0: u32,
    y1: u32,
    max_bytes: usize,
    out: &mut Vec<EncodedRegion>,
) -> Option<()> {
    let (flags, data) = if y0 == 0 && y1 == rect.height {
        encode_nv12(compressor, &rect.nv12)
    } else {
        let band = nv12_band(rect, y0, y1)?;
        encode_nv12(compressor, &band)
    };
    if data.len() <= max_bytes {
        out.push(EncodedRegion {
            x: rect.x,
            y: rect.y.checked_add(y0)?,
            width: rect.width,
            height: y1 - y0,
            flags,
            data,
        });
        return Some(());
    }
    // 放不下：按高度二分。2 行仍超上限时无法再拆——宽 ≤ 3840 时 2 行 NV12 ≤ 11520 B，
    // 不可能发生；真发生说明输入几何异常，交给调用方回全帧。
    let span = y1 - y0;
    if span < 4 {
        return None;
    }
    let mid = y0 + ((span / 2) & !1);
    encode_region_range(compressor, rect, y0, mid, max_bytes, out)?;
    encode_region_range(compressor, rect, mid, y1, max_bytes, out)
}

/// 把一批采集到的脏矩形装成**任意条** `RegionUpdate`（生产路径，单条上限
/// [`PATCH_MESSAGE_MAX_BYTES`]）。
///
/// 拆批/装箱逻辑见 [`build_region_updates_with_cap`]。
fn build_region_updates(
    compressor: &mut zstd::bulk::Compressor<'static>,
    display: u32,
    patches: &CapturedPatches,
    capture_ts_us: u64,
) -> Option<Vec<SessionMessage>> {
    build_region_updates_with_cap(
        compressor,
        display,
        patches,
        capture_ts_us,
        PATCH_MESSAGE_MAX_BYTES,
    )
}

/// 把一批采集到的脏矩形装成**任意条** `RegionUpdate`。
///
/// 每个矩形独立压缩；单个矩形编码后超过 `message_max_bytes` 时按行拆成若干横条
/// （见 [`encode_region_range`]），再按顺序装箱：每条消息的总字节不超过
/// `message_max_bytes`、矩形数不超过 [`MAX_REGION_RECTS`]。
///
/// `message_max_bytes` 做成参数只为了单测能用很小的上限触发拆分（不必构造几十 KB 的
/// 随机数据）；生产路径见 [`build_region_updates`]。
///
/// 返回 `None` 只代表**真的装不下**：矩形数超过 [`MAX_REGION_RECTS`]、单拍总量超过
/// [`PATCH_MAX_TICK_BYTES`]、或消息条数超过 [`PATCH_MAX_MESSAGES_PER_TICK`]。调用方据此回
/// 全帧。空矩形列表仍然产出一条空消息（保活语义不变）。
///
/// `capture_ts_us` 是本批采集完成的时刻，原样写进每条消息供控制器算端到端延迟。
fn build_region_updates_with_cap(
    compressor: &mut zstd::bulk::Compressor<'static>,
    display: u32,
    patches: &CapturedPatches,
    capture_ts_us: u64,
    message_max_bytes: usize,
) -> Option<Vec<SessionMessage>> {
    if patches.rects.len() > MAX_REGION_RECTS {
        return None;
    }
    if patches.rects.is_empty() {
        return Some(vec![SessionMessage::RegionUpdate {
            display,
            width: patches.width,
            height: patches.height,
            rects: Vec::new(),
            capture_ts_us,
        }]);
    }

    // 1) 逐矩形编码；超限的按行拆成横条，直到每段都 ≤ 单条消息上限。
    let mut encoded = Vec::new();
    for rect in &patches.rects {
        // `ScreenPatch` 的契约是偶数几何；不合契约就回全帧，不硬拆（拆出来会错位）。
        if rect.width == 0
            || rect.height == 0
            || !rect.width.is_multiple_of(2)
            || !rect.height.is_multiple_of(2)
        {
            return None;
        }
        encode_region_range(
            compressor,
            rect,
            0,
            rect.height,
            message_max_bytes,
            &mut encoded,
        )?;
    }

    // 2) 按顺序装箱：尽量把条块塞进同一条消息，装不下就开下一条。
    let mut messages: Vec<SessionMessage> = Vec::new();
    let mut rects: Vec<RegionRect> = Vec::new();
    let mut message_bytes = 0usize;
    let mut tick_bytes = 0usize;
    for region in encoded {
        let len = region.data.len();
        if len > message_max_bytes {
            return None;
        }
        if !rects.is_empty()
            && (message_bytes.saturating_add(len) > message_max_bytes
                || rects.len() >= MAX_REGION_RECTS)
        {
            messages.push(SessionMessage::RegionUpdate {
                display,
                width: patches.width,
                height: patches.height,
                rects: std::mem::take(&mut rects),
                capture_ts_us,
            });
            if messages.len() > PATCH_MAX_MESSAGES_PER_TICK {
                return None;
            }
            message_bytes = 0;
        }
        message_bytes = message_bytes.saturating_add(len);
        tick_bytes = tick_bytes.saturating_add(len);
        if tick_bytes > PATCH_MAX_TICK_BYTES {
            return None;
        }
        rects.push(RegionRect {
            x: region.x,
            y: region.y,
            width: region.width,
            height: region.height,
            flags: region.flags,
            data: region.data,
        });
    }
    if !rects.is_empty() {
        messages.push(SessionMessage::RegionUpdate {
            display,
            width: patches.width,
            height: patches.height,
            rects,
            capture_ts_us,
        });
    }
    if messages.len() > PATCH_MAX_MESSAGES_PER_TICK {
        return None;
    }
    Some(messages)
}

/// 一条 `RegionUpdate` 的压缩后总字节数（带宽窗口统计用）。
fn region_update_bytes(msg: &SessionMessage) -> u64 {
    match msg {
        SessionMessage::RegionUpdate { rects, .. } => rects.iter().fold(0_u64, |acc, rect| {
            acc.saturating_add(u64::try_from(rect.data.len()).unwrap_or(u64::MAX))
        }),
        _ => 0,
    }
}

/// 计量窗口换算：把「累计字节差值」按**实际间隔**算成 kbps。
///
/// 抽成纯函数便于单测：`elapsed` 为 0（两次反馈落在同一毫秒/计时精度不足）时由
/// [`kbps_from_bytes`] 的 `max(1 ms)` 兜底，**绝不除零**。
fn window_kbps(prev_bytes: u64, now_bytes: u64, elapsed: Duration) -> u32 {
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
struct ScreenSendMeter {
    /// 累计交给画面队列的载荷字节数（编码任务与会话主循环都累加）。
    bytes: AtomicU64,
    /// 累计交给画面队列的视频帧数（QoS 解码占用率的「实测吞吐」，见 [`Feedback::fps`]）。
    frames: AtomicU64,
}

impl ScreenSendMeter {
    fn new() -> Self {
        Self {
            bytes: AtomicU64::new(0),
            frames: AtomicU64::new(0),
        }
    }

    /// 记一笔真正交付给画面队列的载荷字节。
    fn add_bytes(&self, bytes: u64) {
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    /// 记一帧真正交付给画面队列的视频帧。
    fn add_frame(&self) {
        self.frames.fetch_add(1, Ordering::Relaxed);
    }

    /// 累计字节数（主循环据此算窗口差值）。
    fn total_bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// 累计视频帧数（主循环据此算窗口实测吞吐）。
    fn total_frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }
}

/// 被控端会话配置。
#[derive(Clone)]
pub struct ControlledConfig {
    /// 会话 ID。
    pub session_id: String,
    /// 本端（被控端）远程接入 ID。
    pub local_name: String,
    /// 会话模式。
    pub mode: RemoteMode,
    /// 挂起会话表（握手鉴权用）。
    pub pending: Arc<PendingSessions>,
    /// 屏幕编码参数**上限**（会话中可被控制器的 `SetQuality` 覆盖）。
    ///
    /// 自阶段 3 起它是档位**上限**，不是实际生效值——实际值由 QoS 闭环
    /// （[`crate::qos::RateController`]）在上限之下浮动，见 [`crate::screen::EncodeRates`]。
    pub encode: EncodeOptions,
    /// 是否允许**原生分辨率**（4K）编码（默认 `false`）。
    ///
    /// 仅在协商到**硬件 H.264** 时生效：编码宽度上限从 [`MAX_ENCODE_WIDTH`]（1920）
    /// 放宽到 [`NATIVE_MAX_ENCODE_WIDTH`]（3840），档位码率经
    /// [`crate::screen::native_bitrate_ceiling`] 按显示器面积放大（封顶 60 Mbps）；VP9 路径不受影响。
    /// 这一项只在**会话开始**时读取，运行中改它只影响下一次会话。
    pub native_resolution: bool,
    /// 在途采集的看门狗时限（见 [`CAPTURE_WATCHDOG`]）。
    ///
    /// 做成字段而非直接读常量，是为了让测试用极短的值验证「采集 panic/挂死之后仍能恢复」，
    /// 生产路径统一传 [`CAPTURE_WATCHDOG`]。
    pub capture_watchdog: Duration,
    /// 静止画面下保活补编的**基础**间隔（见 [`UNCHANGED_RESEND_INTERVAL`]）。
    ///
    /// 做成字段而非直接读常量，是为了让测试用 `Duration::ZERO` 锁住「保活补编不会被
    /// 去重闸门吃掉」；生产路径统一传 [`UNCHANGED_RESEND_INTERVAL`]。
    ///
    /// 本值只是「活跃 / 刚静止」时的间隔：连续静止超过 [`IDLE_BACKOFF_AFTER`] 后，有效间隔
    /// 由 [`effective_resend_interval`] 逐档退避到 [`IDLE_UNCHANGED_RESEND_MAX`]（上限不随
    /// 本字段放大，`ZERO` 则全程不补编——不参与退避）。
    pub unchanged_resend: Duration,
    /// 统计数据上报句柄（延迟读数）；无管理端时用 [`SessionStatsReporter::noop`]。
    pub stats: SessionStatsReporter,
    /// 可选的 H.264 编码器工厂（通常由 `crates/win-video` 注入）。
    ///
    /// `None` = 本端没有 H.264 编码器，协商时不会选 H.264。**与控制器 offer 的交集**才是最终
    /// 选择：只有本字段为 `Some` **且** `CodecOffer.h264 == true` 时才可能选 H.264。
    pub h264_encoder_factory: Option<Arc<dyn VideoEncoderFactory>>,
    /// 可选的 H.265/HEVC 编码器工厂（通常由 `crates/win-video` 注入）。
    ///
    /// `None` = 本端没有 H.265 编码器。是否**优先**选它由 [`Self::prefer_h265`] 决定；即便如此
    /// 也要求控制器声明 `CodecOffer.h265 == true`。
    pub h265_encoder_factory: Option<Arc<dyn VideoEncoderFactory>>,
    /// 是否**优先选择 H.265/HEVC**（默认 `true`）。`false` 时即使双方都支持也回退 H.264。
    ///
    /// 这一项只在**会话开始**时读取，运行中改它只影响下一次会话。
    pub prefer_h265: bool,
    /// 是否**优先 4:4:4**（默认 `false`，文字优先）。
    ///
    /// 开启后优先文字清晰度：双方都具备 HEVC 4:4:4 硬件能力（`CodecOffer.h265_444` 且本端
    /// H.265 工厂支持 4:4:4）时选 HEVC 4:4:4 硬件编码；否则回退 VP9 profile 1 软件 4:4:4
    /// （I444 色度不子采样，ClearType 文字的彩边最少）。优先级**高于**普通 H.265/H.264——
    /// 文字清晰度的诉求比码率更硬。控制器不提供 VP9/4:4:4 时按原规则回落 H.264/H.265，不会
    /// 把会话逼死。这一项只在**会话开始**时读取，运行中改它只影响下一次会话。
    pub prefer_444: bool,
    /// 会话结束后是否**自动锁定本机屏幕**。
    ///
    /// 由收尾守卫（[`AutoLockOnExit`]）在会话结束时**实时读取**，故用户在会话进行中打开设置
    /// 也立即生效。纯文件传输会话不创建守卫，因此不触发。
    pub lock_on_disconnect: Arc<AtomicBool>,
    /// 可选的音频采集源（Windows GUI / 无人值守实例注入；其它平台为 `None`）。
    ///
    /// `None` 时被控端仍会在握手后上报一条「不可用」的 `AudioStatus`，控制端据此置灰按钮。
    pub audio: Option<Arc<dyn AudioSource>>,
    /// 运行期「允许转发声音」开关。
    ///
    /// 由用户设置（整机）与本会话的「停止转发声音」按钮共同写入；音频任务每帧读取，
    /// 置 false 时立即停止采集并上报带原因的状态。**只在会话进行中生效**，不落盘。
    pub audio_allowed: Arc<AtomicBool>,
}

/// 会话收尾时按用户偏好锁定屏幕。
///
/// 用 `Drop` 而不是在函数末尾显式调用：主循环有多个退出路径（取消/对端关闭/IO 错误），
/// 守卫保证**所有**路径都会走到；它只在握手鉴权成功、且会话真的共享了画面之后才创建。
struct AutoLockOnExit {
    /// 平台注入目标（锁屏是 [`InputSink::lock_screen`]）。
    input: Arc<dyn InputSink>,
    /// 用户偏好（原子位实时读取）。
    enabled: Arc<AtomicBool>,
}

impl Drop for AutoLockOnExit {
    fn drop(&mut self) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        match self.input.lock_screen() {
            Ok(()) => info!("会话结束，已自动锁定屏幕"),
            Err(err) => warn!(error = %err, "会话结束自动锁屏失败"),
        }
    }
}

/// 被控端读半边类型（协商与主循环共用）。
type SessionReader = FramedRead<tokio::io::ReadHalf<BoxDuplex>, SessionCodec>;

/// 协商阶段等待 offer 的结果。
enum CodecOfferOutcome {
    /// 收到了控制器的能力声明。
    Offer {
        /// 控制器是否支持 H.264 解码。
        h264: bool,
        /// 控制器是否支持 VP9 解码。
        vp9: bool,
        /// 控制器是否支持 H.265/HEVC 解码。
        h265: bool,
        /// 控制器的 H.265 解码器是否支持 4:4:4 码流。
        h265_444: bool,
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
struct CodecChoice {
    /// 线上 codec。
    codec: CodecId,
    /// 是否用 HEVC 4:4:4 profile 编码（仅 `codec == H265` 时可能为 `true`）。
    h265_444: bool,
}

impl CodecChoice {
    /// 普通（4:2:0）选择。
    const fn plain(codec: CodecId) -> Self {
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
struct H265444EncoderFactory {
    inner: Arc<dyn VideoEncoderFactory>,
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

/// 纯函数：根据 offer 与本端编码能力选 codec（以及是否 HEVC 4:4:4）。
///
/// 规则（`offer` 是 `(h264, vp9, h265, h265_444)` 四元组，顺序重要）：
/// - `prefer_444` 且 `prefer_h265` 且 `offer.h265_444` 且本端有 HEVC 4:4:4 编码器
///   → H.265 4:4:4（硬件 HEVC 4:4:4，文字不子采样且不占 CPU）；**它压过软件 VP9**；
/// - 否则 `prefer_444 && offer.vp9` → VP9（4:4:4 软件兜底；控制器不提供 4:4:4 硬件能力时
///   保持原行为）；
/// - 否则 `prefer_h265 && offer.h265 && 本端有 H.265 编码器` → H.265（4:2:0）；
/// - 否则 `offer.h264 && 本端有 H.264 编码器` → H.264；
/// - 否则 VP9。超时/关闭（`None`）同样回退 VP9。
///
/// `prefer_h265 == false` 时不会选 H.265 4:4:4（尊重「不用 HEVC」的偏好）。除 `prefer_444`
/// 分支外，`offer.vp9` 不参与判断：VP9 解码是内置实现，它是双方唯一都必定具备的兜底 codec。
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "四个能力位 + 三个本端能力位 + 两个偏好位就是协商矩阵的全部输入，拆结构体只会掩盖优先级顺序"
)]
#[must_use]
fn choose_codec(
    offer: Option<(bool, bool, bool, bool)>,
    has_h264_encoder: bool,
    has_h265_encoder: bool,
    has_h265_444_encoder: bool,
    prefer_h265: bool,
    prefer_444: bool,
) -> CodecChoice {
    let Some((h264, vp9, h265, h265_444)) = offer else {
        return CodecChoice::plain(CodecId::Vp9);
    };
    if prefer_444 {
        if prefer_h265 && h265_444 && has_h265_444_encoder {
            return CodecChoice {
                codec: CodecId::H265,
                h265_444: true,
            };
        }
        if vp9 {
            return CodecChoice::plain(CodecId::Vp9);
        }
    }
    if prefer_h265 && h265 && has_h265_encoder {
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
async fn read_codec_offer(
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
                    } => {
                        return Ok(CodecOfferOutcome::Offer {
                            h264,
                            vp9,
                            h265,
                            h265_444,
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
fn build_host_stats(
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

/// 等一次迁移驱动 tick；没有迁移运行时时**永不就绪**（分支同时被 `if` 守卫关掉）。
async fn tick_migrate(tick: &mut Option<tokio::time::Interval>) {
    match tick {
        Some(tick) => {
            tick.tick().await;
        }
        None => std::future::pending().await,
    }
}

/// 等一条迁移事件；没有迁移运行时时永不就绪。
async fn recv_migrate_event(
    rx: &mut Option<mpsc::UnboundedReceiver<MigrateEvent>>,
) -> Option<MigrateEvent> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// 执行迁移状态机动作，并把其中的控制帧按动作顺序投进控制队列（与其它控制帧同一通道）。
///
/// 返回 `(致命错误, 迁移后上报的路径)`。读方向激活已在 `execute_actions` 里同步完成，
/// 这里只负责把 `Send` 动作投出去。
async fn apply_migration_actions(
    actions: Vec<MigrateAction>,
    runtime: &Arc<MigrateRuntime>,
    handle: Option<&MigrateHandle>,
    evt_tx: &mpsc::UnboundedSender<MigrateEvent>,
    queues: &mut OutboundQueues,
    cancel: &CancellationToken,
) -> (Option<RemoteError>, Option<TransportPath>) {
    let reported = actions.iter().find_map(|action| match action {
        MigrateAction::ReportPath(path) => Some(*path),
        _ => None,
    });
    // `install_pending` 只接受**已登记**的 attempt（防陈旧的建立任务污染新尝试）；登记由
    // `execute_actions` 在 spawn 之前统一完成，这里无需重复。
    let mut outbound = Vec::new();
    let ctx = ActionContext {
        session_id: &runtime.session_id,
        handle,
        evt_tx,
        runtime,
    };
    let fatal = execute_actions(actions, &ctx, |msg| outbound.push(msg));
    for msg in outbound {
        if let Err(err) = queues
            .enqueue_ctrl(cancel, SessionFrame::control(msg))
            .await
        {
            return (Some(err), reported);
        }
    }
    (fatal, reported)
}

/// 跑一次被控端会话，直到取消、对端关闭或出错。
///
/// # Errors
/// 握手被拒（版本不符、鉴权失败）、编解码/IO 失败时返回 [`RemoteError`]；正常结束返回
/// `Ok(`[`SessionEnd`]`)`，由调用方据此判定是否需要自动重连。
pub async fn run_controlled(
    duplex: BoxDuplex,
    config: ControlledConfig,
    screen: Arc<dyn ScreenSource>,
    input: Arc<dyn InputSink>,
    clipboard: Option<Arc<dyn Clipboard>>,
    transfer: TransferHub,
    cancel: CancellationToken,
) -> RemoteResult<SessionEnd> {
    // 兼容入口：不启用会话内路径迁移。生产路径（`manager`）在会话确实跑在中继上时直接调
    // [`run_controlled_inner`] 并传入迁移运行时。
    run_controlled_inner(
        duplex, config, screen, input, clipboard, transfer, cancel, None,
    )
    .await
}

/// 被控端会话循环本体（带可选的会话内路径迁移运行时）。
///
/// `migration` 为 `Some` 时：把 duplex 包进 [`MigratableDuplex`]，授权成功后把一次性 token
/// 填进运行时（迁移 `conn_id` 由它派生），并在 `select!` 里增加迁移状态机的驱动分支；
/// 为 `None` 时**不建通道、不建定时器、不包流**，行为与迁移引入前逐字节一致。
///
/// # Errors
/// 同 [`run_controlled`]；迁移在提交点之后超时/失败会以 [`RemoteError::Signaling`] 结束会话。
#[expect(
    clippy::too_many_lines,
    reason = "握手 + 采集 + 注入 + 心跳的单会话循环，拆开反而丢失控制流全貌"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "会话循环需要完整上下文；平台实现与传输必须分开注入"
)]
pub(crate) async fn run_controlled_inner(
    duplex: BoxDuplex,
    config: ControlledConfig,
    screen: Arc<dyn ScreenSource>,
    input: Arc<dyn InputSink>,
    clipboard: Option<Arc<dyn Clipboard>>,
    mut transfer: TransferHub,
    cancel: CancellationToken,
    migration: Option<Arc<MigrateRuntime>>,
) -> RemoteResult<SessionEnd> {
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
    let mut displays = screen.displays();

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
    let (mut queues, receivers) = OutboundQueues::new();
    // 迁移状态机（纯状态机，无 I/O）与「建立任务 / 写任务 → 会话循环」的事件通道。
    // `migration` 为 `None` 时两者都不存在：不建通道意味着事件分支永不就绪，也没有额外唤醒。
    let mut machine = migration
        .as_ref()
        .map(|rt| MigrateMachine::new(rt.role, rt.timing.clone()));
    let (mig_evt_tx, mut mig_evt_rx) = if migration.is_some() {
        let (tx, rx) = mpsc::unbounded_channel::<MigrateEvent>();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    // 迁移驱动节拍：被控端不主动发起，只用来判各等待态的超时。
    let mut migrate_tick = migration.as_ref().map(|_| {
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
    let outcome = match read_codec_offer(&mut reader, &queues, &cancel, CODEC_OFFER_TIMEOUT).await {
        Ok(outcome) => outcome,
        Err(RemoteError::Cancelled) => {
            return Ok(SessionEnd {
                reason: "用户中断".to_owned(),
                deliberate: true,
            });
        }
        Err(err) => return Err(err),
    };
    let offer = match outcome {
        CodecOfferOutcome::Offer {
            h264,
            vp9,
            h265,
            h265_444,
        } => Some((h264, vp9, h265, h265_444)),
        CodecOfferOutcome::Timeout => {
            warn!(
                timeout = ?CODEC_OFFER_TIMEOUT,
                "等待 CodecOffer 超时，回退 VP9"
            );
            None
        }
        CodecOfferOutcome::Closed => {
            return Ok(SessionEnd {
                reason: "对端在编解码协商前关闭连接".to_owned(),
                deliberate: false,
            });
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
        config.prefer_h265,
        config.prefer_444,
    );
    let mut codec = choice.codec;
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
            &cancel,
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
            .enqueue_ctrl(&cancel, SessionFrame::control(state.to_message()))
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
            .enqueue_ctrl(&cancel, SessionFrame::control(state.to_message()))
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
            .enqueue_ctrl(&cancel, SessionFrame::control(state.to_message()))
            .await?;
        config.stats.report(SessionStats::Audio(state));
        None
    };

    // 本会话的**有效编码宽度上限**：只有硬件 H.264/H.265 + 用户显式开启原生分辨率才放宽到
    // 3840（见 [`effective_max_encode_width`]）。采集侧也按它预缩放——采集实现必须与编码循环用
    // 同一个值，否则补丁/全帧两条路径的尺寸会差一档。
    let mut max_encode_width = effective_max_encode_width(codec, config.native_resolution);
    let mut native_active = max_encode_width > MAX_ENCODE_WIDTH;
    screen.set_max_encode_width(max_encode_width);
    // 画质档位（`SetQuality`）可在会话中切到「原生」/切回，编码宽度上限随之变化。
    // 编码任务与采集侧必须用同一个值，故共享一个原子槽由主循环写入、编码任务每帧读取。
    let max_encode_width_shared = Arc::new(AtomicU32::new(max_encode_width));
    info!("编码宽度上限（被控端） max_width={max_encode_width} native={native_active}");

    // 编码任务：独占编码器，从有界队列取原始帧、去重、编码，再把 `VideoPacket` 投给出站队列。
    // **绝不丢弃已编码的帧**（见模块文档的流水线说明）：输出队列满时跳过的是**编码之前**的这一帧。
    //
    // 画面出站计量器：编码任务（视频包）与会话主循环（补丁）都往里累加**真正交给画面队列**
    // 的字节。主循环在**每条 `QosFeedback`** 到来时用差值算出该窗口的 `sent_kbps`——窗口
    // 与控制器 `recv_kbps` 的窗口对齐（只差一个单向延迟），不受两个 1 s 计时器相位差影响。
    // 它只在进程内传递，**不进** `QosFeedback`（线上字段不变）。
    //
    // **不能**沿用编码任务的 `EncodeStatsWindow`：补丁模式下没有编码任务，那个值会冻结在
    // 进入补丁模式前的一秒，而 `recv_kbps` 是控制器当前窗口（含补丁），两者不可比——真机
    // 日志里 `sent_kbps=643 / recv=69` 与 `sent=57 / recv=1617` 都是这么来的。
    let screen_send_meter = Arc::new(ScreenSendMeter::new());
    // 补丁模式的「基准全帧已写出」信号：由编码任务在该帧**投进出站队列之后**置位，
    // 会话循环只在看到它之后才切补丁模式（顺序不变量，见模块文档）。基准帧是 P 帧，
    // 所以信号不能只看 `keyframe`（见 [`encode_loop`]）。
    let base_frame_sent = Arc::new(AtomicBool::new(false));
    // 「会话中途升级到 GPU 采集，编码器需要按新的采集设备重建」的信号。
    //
    // 不能只靠编码器自报的 `gpu_input`：NVENC 适配器恒报 `true`（它**能**吃纹理），但升级前
    // 创建的那个实例绑的是 `gpu_context().device()` 当时的值（None 或旧会话的设备）；
    // 首张 GPU 帧到达时 `NvencAdapter::is_same_device` 为 false，会永久走回读——
    // 本场会话再也拿不到零拷贝。MFT 因 `gpu_input == false` 本来就会重建，但这里要覆盖两条。
    //
    // 只在**GPU 帧**上消费（见 [`encode_loop`]）：升级前编码队列里可能还压着 BitBlt 的
    // CPU 帧，在那些帧上重建会用一个「还没有新采集设备」的时机。
    let encoder_reset = Arc::new(AtomicBool::new(false));
    // 最近一次**真正编码出关键帧**的时刻（本端单调时钟微秒，见 [`crate::clock::now_us`]）。
    // 由编码任务写、主循环读，用来做周期性 IDR 兜底（[`PERIODIC_KEYFRAME_INTERVAL`]）。
    // 初值 0 = 「还没有关键帧」：主循环据此跳过判断，等首帧 IDR 把值写上。
    let last_keyframe_us = Arc::new(AtomicU64::new(0));
    // 输入活动**代次**：主循环每收到一条 `Input` 帧就 +1（见 `Input` 分支），编码任务据此
    // 立刻退出静止保活退避、恢复短间隔（见 [`IDLE_BACKOFF_AFTER`] / [`effective_resend_interval`]）。
    // 用代次而非时刻：编码任务只需判「有没有新输入」，不依赖两端时钟对齐。
    let input_activity = Arc::new(AtomicU64::new(0));
    // 编码任务每秒写入的完整快照（std `Mutex`，每秒只读/写一次）。主循环据此组装
    // `HostStats`——编码侧的真实读数（耗时、fps、出码、队列深度、重建/强制 IDR 次数）只在
    // 编码任务里，而 `SessionStats::Encode` 那条通道不带这些字段。
    let encode_snapshot: Arc<std::sync::Mutex<Option<EncodeSnapshot>>> =
        Arc::new(std::sync::Mutex::new(None));
    // 深度 2：编码单帧约 9–10 ms，120 档的采集节拍只有 ~8 ms，深度 1 时「上一帧还在编、
    // 这一帧刚到」就会把新帧直接丢掉（`try_send` Full，且不落任何 skip 计数）。多一个槽位
    // 让编码任务排上下一帧，仍是有界的「编码前丢帧」语义（满了丢的是最新帧，不破坏参考链）。
    let (encode_tx, encode_rx) = mpsc::channel::<EncodeJob>(2);
    // 运行时回退：编码任务在**创建编码器失败**时按 `H265 → H264 → Vp9` 逐级切换，并把新
    // codec 写进 `codec_state`，主循环下一拍据此切换采集/补丁/宽度（见 [`EncodeFallback`]）。
    let codec_state = Arc::new(AtomicU8::new(codec_to_u8(codec)));
    // H.264 只有「协商选中 H.265、控制器声明 h264、且本端确实注入了工厂」时才作为中间一级。
    let h264_fallback = if codec == CodecId::H265 && offer.is_some_and(|(h264, _, _, _)| h264) {
        config.h264_encoder_factory.clone()
    } else {
        None
    };
    let fallback = EncodeFallback {
        h264: h264_fallback,
        vp9: vp9_encoder_factory(),
        vp9_attempted: false,
        codec_state: Arc::clone(&codec_state),
    };
    let encode_task = tokio::spawn(encode_loop(
        encode_rx,
        queues.screen_sender(),
        cancel.clone(),
        Some(ENCODE_REPLY_TIMEOUT),
        config.stats.clone(),
        codec,
        encoder_factory,
        config.unchanged_resend,
        Arc::clone(&input_activity),
        Arc::clone(&screen_send_meter),
        queues.encode_budget(),
        Arc::clone(&base_frame_sent),
        Arc::clone(&last_keyframe_us),
        Arc::clone(&encoder_reset),
        Arc::clone(&max_encode_width_shared),
        Arc::clone(&encode_snapshot),
        Arc::clone(&latency_window),
        Arc::clone(&idr_tracker),
        fallback,
    ));

    let capture = config.mode != RemoteMode::FileTransfer;
    let inject = config.mode == RemoteMode::Control;
    // 会话收尾自动锁屏：只在本会话**真的共享了画面**时创建。位置在握手鉴权与编解码协商
    // 之后，因此版本不匹配/鉴权失败的连接绝不会锁屏；纯文件传输会话也不锁。
    let _auto_lock = capture.then(|| AutoLockOnExit {
        input: Arc::clone(&input),
        enabled: Arc::clone(&config.lock_on_disconnect),
    });
    // GPU 采集只在**协商到硬件 H.264/H.265** 且平台采集源支持时启用。运行时回退到 VP9 时
    // 会由主循环关掉它（见 [`EncodeFallback`]）。硬件编码器在 GPU 输入不可用时由适配器自行
    // 回退 CPU（`RawFrame::gpu == None` 走原来的 rgba 路径）。
    let mut gpu_capture =
        matches!(codec, CodecId::H264 | CodecId::H265) && screen.supports_gpu_capture();
    // 补丁模式只在 **H.264/H.265 + 平台采集源支持** 时可用：VP9 的解码输出是 RGBA，控制器
    // 需要另一套持久帧缓冲（见 [`ScreenSource::supports_patches`]）。
    // **压缩在常驻采集线程做**（见 `CaptureWorker` / `run_capture` / `build_patch_batch`），
    // 不再占用会话循环——补丁模式下 zstd 曾同步阻塞循环 10–40 ms，直接拖慢采集节拍。
    let mut patch_capable = PATCH_MODE_ENABLED
        && matches!(codec, CodecId::H264 | CodecId::H265)
        && screen.supports_patches();
    // 编码参数自阶段 3 起分两层：`config.encode` 是档位**上限**，`encode` 是闭环**当前生效值**
    // （起步 = 上限）。`SetQuality` 换上限，`QosFeedback` 动生效值。
    //
    // 原生分辨率会话按**显示器面积**放大上限（4K = 4×，封顶 60 Mbps）：4K 桌面文字在
    // 10 Mbps 下明显不够。只改上限——QoS 仍可在其下下调，且不触碰帧率/缩放。
    // 用实际显示器像素而非开关状态：1080p 显示器拿不到任何放大。
    let initial_display = displays
        .iter()
        .find(|d| d.primary)
        .or_else(|| displays.first());
    let mut rate = RateController::new(session_encode_options(
        config.encode,
        native_bitrate_permille(
            display_encode_pixels(&*screen, initial_display),
            native_active,
        ),
    ));
    // 内容面积上限按**编码器类型**开关：VP9 是 CBR（静止画面也会把目标码率灌满，需要这层
    // 省带宽）；H.264/H.265 是峰值受限 VBR（没有残差时只发几 KB），上限只会压低 VBV 单帧
    // 预算，让画面一变就被量化糊——画质优先，关闭。网络流量限制整体关闭时一律不启用。
    rate.set_content_caps_enabled(NETWORK_LIMITS_ENABLED && codec == CodecId::Vp9);
    // 起步按保守码率探路（4K 档位上限 24–60 Mbps，慢上行上若一上来就按上限编码会先灌满
    // 链路再被 QoS 砍回来）；探测期健康反馈会 ×1.5 快升，4 秒内回到档位上限。
    // 网络流量限制整体关闭时直接按档位上限编码（原生档行为）。
    if NETWORK_LIMITS_ENABLED {
        rate.start_capacity_probe(crate::qos::STARTUP_PROBE_KBPS);
    }
    let mut encode = rate.current();
    // pacing 按**链路**码率（AIMD）摊开：内容上限压的是「这一帧值多少比特」，不是链路速率
    // （见 [`RateController::keyframe_bitrate_kbps`]）。
    apply_rate_budget(&queues, &rate);
    let mut display_id = initial_display.map_or(0, |d| d.id);

    // 3) 主循环。
    // 起点取 `now` 而非 `now + HEARTBEAT_INTERVAL`：**首个 tick 因此立即到期**，会话一建立就发
    // 一次心跳，被控端横幅开屏即有延迟读数（与控制器侧同款手法，见 `controller.rs`）。
    let mut heartbeat = interval_at(Instant::now(), HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // 出站文件块：只在有在途传输时启用。
    let mut file_tick = interval_at(Instant::now(), CHUNK_PAUSE);
    file_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // 显示器热插拔/分辨率变化复查。首拍延后一个周期：会话开始时刚刚枚举过一次。
    let mut display_tick = interval_at(
        Instant::now() + DISPLAY_RECHECK_INTERVAL,
        DISPLAY_RECHECK_INTERVAL,
    );
    display_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    // 采集节拍唤醒器（独立线程精确等待，见 [`CapturePacer`]）：画质档位会改
    // `max_fps`，档位一变节拍要立刻跟着变（`interval_at` 的周期改不了，只能重建）。
    let (tick_tx, mut tick_rx) = mpsc::channel::<()>(1);
    let mut capture_tick = CapturePacer::spawn(tick_tx);
    // 采集的**固定相位**截止时刻：tick 触发时从上一拍的计划时刻推进周期，而不是从
    // `Instant::now()` 重新计时。否则循环里每拍的处理时间（输入注入、采集结果处理等）会被
    // 叠加进周期，33 ms 的节拍会漂成 ~45 ms（真机实测只有 22 fps）。
    let mut next_capture_at = Instant::now() + encode.capture_interval();
    capture_tick.set(next_capture_at);
    // 采集节拍诊断（每秒遥测）：实际间隔、慢拍数、因上一拍未返回而跳过的次数、采集等待。
    let mut last_capture_tick: Option<Instant> = None;
    // 上一次**派发**采集的时刻（与 `last_capture_tick` 的区别：后者是节拍触发时刻）。
    // 只在采集结果回来时用：采集耗时超过一个节拍时立刻补派下一拍，不空等下一个网格点。
    let mut last_capture_dispatch: Option<Instant> = None;
    // 输入触发采集（见 [`input_capture_target`]）：采集在途时收到的输入只记一个标志，
    // 等结果回来再立刻补拍——同一时刻绝不并发第二次采集（会把阻塞线程池堆满）。
    let mut input_capture_pending = false;
    let mut tick_dt_sum_ms = 0_u64;
    let mut tick_dt_count = 0_u32;
    let mut tick_slow = 0_u32;
    let mut tick_spawn_skip = 0_u32;
    let mut capture_request_us: Option<u64> = None;
    let mut cap_wait_sum_ms = 0_u64;
    let mut cap_wait_count = 0_u32;
    let mut cap_wait_max_ms = 0_u64;
    let mut input_events = 0_u32;
    let mut display_max_ms = 0_u64;
    // 诊断（见 [`crate::latency`]）：最近一次**成功注入**输入的时刻（微秒）。每次注入覆盖，
    // 直到某一拍采集的变化面积 ≥ [`INPUT_CHANGE_PERMILLE`] 才清掉——它量的是「用户点了，
    // 画面多久才真的开始变」（远端应用重绘 + 我们的采集），不是「下一拍采集多久到」。
    let mut last_input_us: Option<u64> = None;
    // 诊断：尚未被采集消费的输入时刻（`InputToCapture` 用）。与 `last_input_us` **分开**：
    // 后者要留到「有明显变化」才清，前者只被第一拍采集消费。
    let mut pending_input_capture_us: Option<u64> = None;
    // 诊断开关**每帧读一次**（Relaxed 原子）：设置页运行中切换要立即生效，不能缓存成局部量。
    // 在途采集的结果经通道回传。`capture_deadline` 非空即代表有一次采集在途，保证同一时刻最多
    // 一次采集（串行语义；采集在 rt-capture 常驻线程上执行）。循环自己保留 `capture_tx`，
    // 故 `recv()` 永不返回 `None`。
    let (capture_tx, mut capture_rx) = mpsc::channel::<CaptureOutcome>(1);
    // 每会话一条常驻采集线程（见 [`CaptureWorker`] / [`run_capture`]）：采集调用不再每拍
    // `spawn_blocking`，`ScreenSource` 的阻塞路径固定在同一条 OS 线程上。纯文件传输会话不采集，
    // 不起线程。
    let mut capture_worker =
        capture.then(|| CaptureWorker::spawn(Arc::clone(&screen), capture_tx.clone()));
    // 在途采集的截止时刻（看门狗，见 [`CAPTURE_WATCHDOG`]）；`None` = 当前没有采集在途。
    let mut capture_deadline: Option<Instant> = None;
    // 采集代次：被看门狗判定为「已丢失」的那次采集，其阻塞任务仍可能**稍后**才把结果投进通道
    // （panic 被吞掉后由后续代码路径、或挂住之后终于返回）。带上代次才能把这种过期结果丢掉，
    // 否则会喂给编码器一帧陈旧画面（虽然无害，但白费一次编码）。
    let mut capture_generation: u64 = 0;
    // 连续超时次数：见 [`MAX_CAPTURE_TIMEOUTS`]。
    let mut capture_timeouts: u32 = 0;
    // 首帧（或切显示器/切档位/收到 RequestKeyframe 之后）必须先发关键帧：解码侧要有可重建的参考。
    let mut force_keyframe = true;
    // 「必须真正编码一帧」与「必须是 IDR」是两件事：补丁模式的基准帧、退出补丁模式后的第一帧
    // 都只需 P 帧（参考链没断），但不能被「无变化就跳过」的闸门吞掉。
    let mut force_encode = false;
    // 脏矩形补丁模式的状态机（见模块文档）。`patch_capable == false` 时它永远停在 `Video`。
    let mut screen_mode = PatchMode::new();
    // 补丁出站的有界暂存区：画面队列瞬时满时整拍补丁先留在这里、下一拍补投（见
    // [`PatchStaging`]）。它是「主循环绝不 `.await` 画面队列」与「补丁绝不丢」同时成立的
    // 唯一办法；只有超龄/超字节上限（写侧真的跟不上）才退出补丁模式。
    let mut patch_staging = PatchStaging::new();
    // 最近一帧采集报告的**变化面积**（千分比）：逐帧喂 `RateController::promote_activity`
    // （升档立刻生效），每秒再随 `QosFeedback` 喂 `observe_activity`（带迟滞的降档）。
    // 初值 1000 = 面积未知/满帧，保守地不收紧上限。
    let mut last_changed_permille: u16 = 1000;
    // C5：采集调用返回错误（`CapturePayload::Frame(None)`）的每秒增量，由主循环累计、
    // 心跳拍清零。
    let mut capture_failures: u32 = 0;
    // `CaptureInfo` 的三个计数是**累计值**，主循环保存上一份求差后才是每秒增量。
    let mut last_capture_info: Option<CaptureInfo> = None;
    // 上一次发给控制器的光标形状。只在**变化时**下发；`None`（平台读不到）时既不发也不清
    // 它——一次读取失败不该让控制端的 I 形光标闪回箭头。
    let mut last_cursor: Option<CursorShape> = None;
    // 控制器显式选择的帧率上限（30 / 60）。`None` = 尚未下发，沿用画质档位默认。
    // 记住它是为了「换画质档位不覆盖用户选择」：`SetQuality` 换完档位后要重新应用它。
    let mut selected_fps: Option<u8> = None;
    // 上一次 QoS 日志的签名（动作 + 码率 + 帧率 + 缩放）。稳定的 Hold 不逐秒刷屏；只有动作
    // 或生效值变化才记一条 info（GUI 日志层会丢 tracing 字段，故全部内联进消息文本）。
    // **码率必须进签名**：降级阶段通常连续多次 Decrease、只有码率在变，漏掉它就会整段降码率
    // 过程只剩第一条日志。缩放用 `to_bits()` 比较：判「是否变化」只需逐位相等。
    let mut last_qos_log: Option<(QosAction, u32, u8, u32)> = None;
    // RTT 样本：发 `Heartbeat` 时把时刻压入队列，收到 `HeartbeatAck` 时从队首弹出配对。
    // **复用既有心跳往返**，不新增数据面变体（见 `HEARTBEAT_INTERVAL`）。
    //
    // 用队列而不是单个 `Option`：1s 探测在高 RTT 链路上会出现多个心跳同时在途，单个槽位会把
    // 迟到的 ack 与更新的心跳配错对，算出一个假的低 RTT。队列按 FIFO 配对，最坏只是样本旧
    // 一个周期；上限 8 防止对端完全不应答时无限增长。
    let mut heartbeat_sent: VecDeque<Instant> = VecDeque::new();
    // 最近一次收到 `HeartbeatAck` 的时刻：仅用于超时告警（不上线、不进协议）。
    let mut last_ack_at: Option<Instant> = None;
    // QoS 投递率的出码窗口：**每条 `QosFeedback` 推进一次**（不是固定 1 s 定时器），窗口
    // 恰好是「上一条反馈 → 本条反馈」，与控制器 `recv_kbps` 的窗口一致。
    // 首条反馈也用「会话开始 → 首条反馈」这一段做窗口（不再当无样本）：起步探路时如果
    // 上行只有 5 Mbps，第一秒编码出 10 Mbps、收 4.4 Mbps，有了 sent 样本才能立刻按
    // 投递率刹住，而不是把 12→18 Mbps 的探针再抬一档。
    // 推进发生在两个 `QosFeedback` 分支之前，因此补丁模式下被忽略的反馈也会推进窗口——
    // 否则退出补丁模式后的第一窗口会把整个补丁期间的字节都算进一秒。
    let mut meter_bytes = 0_u64;
    // 同窗口的实测帧数：QoS 解码占用率按它算（见 [`Feedback::fps`]），不用设定档上限。
    let mut meter_frames = 0_u64;
    let mut meter_at = Instant::now();
    let mut reason = String::from("会话结束");
    let result: RemoteResult<SessionEnd> = loop {
        // 编码任务的运行时回退（见 [`EncodeFallback`]）：它在创建编码器失败后把新 codec 写进
        // `codec_state`。采集节拍一直在跑，故最迟一帧内就能在这里观察到；编码任务自己已经
        // 切到新工厂，并在切换前把 `CodecSelect` 投进了**画面车道**。
        let observed_codec = codec_from_u8(codec_state.load(Ordering::Relaxed));
        if observed_codec != codec {
            info!(
                from = ?codec,
                to = ?observed_codec,
                "编码任务运行时回退了 codec，切换采集路径"
            );
            codec = observed_codec;
            if codec == CodecId::Vp9 {
                // VP9 是纯软件 4:4:4，与硬件 H.264/H.265 的采集/补丁/宽度规则都不同：
                // - GPU 纹理只有硬件编码器能吃；
                // - 补丁模式依赖 NV12 合成缓冲，而 VP9 解码输出是 RGBA；
                // - 4K 原生分辨率只在硬件路径上开放。
                gpu_capture = false;
                if screen_mode.is_patches() || screen_mode.base_pending.is_some() {
                    exit_patch_mode(
                        &mut screen_mode,
                        &mut patch_staging,
                        &mut force_encode,
                        &mut last_changed_permille,
                        &mut capture_tick,
                        &mut next_capture_at,
                        PatchExitReason::CodecChanged,
                    );
                }
                patch_capable = false;
                screen.set_max_encode_width(MAX_ENCODE_WIDTH);
                max_encode_width = MAX_ENCODE_WIDTH;
                max_encode_width_shared.store(MAX_ENCODE_WIDTH, Ordering::Relaxed);
                native_active = false;
                // VP9 走 CBR（静止画面也会把目标码率灌满），内容面积上限按总开关决定是否打开。
                rate.set_content_caps_enabled(NETWORK_LIMITS_ENABLED);
                apply_rate_budget(&queues, &rate);
            }
        }
        // 采集节拍**到期就同步处理**：不依赖 tokio 定时器把已过期的 sleep 叫醒。
        // 实测：结果分支 `schedule_capture(..)` 之后 `tokio::time::Sleep` 的唤醒被
        // 系统定时器粒度拖到 ~15 ms，结算下来每帧白等 ~7 ms、4K60 档被压成 ~31 fps。
        // 这里改成每次循环醒来先查到没到期，到期就直接派发。
        if capture && Instant::now() >= next_capture_at {
            // 进入判据 / 模式内重设基准：基准帧**真正写出**之后才切到补丁采集（顺序
            // 不变量，见模块文档）。
            match screen_mode.poll_base(
                base_frame_sent.load(Ordering::Relaxed),
                std::time::Instant::now(),
            ) {
                Some(BaseOutcome::Entered) => info!("进入脏矩形补丁模式"),
                Some(BaseOutcome::Rebased) => {
                    info!("补丁模式基准帧已重设（IDR 已进画面队列），继续补丁模式");
                }
                Some(BaseOutcome::EntryAbandoned) => {
                    debug!("等待基准帧超时，放弃进入补丁模式");
                }
                Some(BaseOutcome::RebaseAbandoned) => {
                    // 重设的 IDR 一秒都没能写进画面队列：写侧真的堵住了（不是补丁自己
                    // 的问题）。回全帧，让编码器继续出 P 帧。**不必**在这里补判「半批」：
                    // 重设时暂存区已清空，而那张没发出去的 IDR 仍挂在 `force_keyframe` /
                    // 编码任务的 `pending_keyframe` 上——背压一缓解它会照常发出，届时把
                    // 控制器那块缓冲整体覆盖。
                    warn!(
                        seconds = PATCH_BASE_TIMEOUT.as_secs_f32(),
                        "补丁模式重设基准帧超时，回到全帧"
                    );
                    exit_patch_mode(
                        &mut screen_mode,
                        &mut patch_staging,
                        &mut force_encode,
                        &mut last_changed_permille,
                        &mut capture_tick,
                        &mut next_capture_at,
                        PatchExitReason::RebaseTimeout,
                    );
                }
                None => {}
            }
            // 补丁暂存区：每拍先按 FIFO 补投（非阻塞），再判滞留是否已超龄。
            //
            // 补投必须放在采集**派发之前**：排在前面的基准 IDR 一写完，补丁就在这一拍
            // 立刻上路，而不是等下一拍（最多白等一个采集周期）。超龄是唯一会触发退出的
            // 时间条件——它量的是「头部这条补丁等了多久」，而不是「队列满没满」：队列满
            // 本身是瞬态（一帧大 IDR 写完就腾空），退出并强制 IDR 只会把瞬态放大成自激。
            if screen_mode.is_patches() {
                let drained = match drain_patch_staging(
                    &mut patch_staging,
                    &queues,
                    &mut screen_mode,
                    &screen_send_meter,
                ) {
                    Ok(drained) => drained,
                    Err(err) => break Err(err),
                };
                if drained > 0 {
                    debug!(drained, "补丁暂存区补投");
                }
                if patch_staging.over_age(std::time::Instant::now()) {
                    warn!(
                        seconds = PATCH_STAGING_MAX_AGE.as_secs_f32(),
                        staged_bytes = patch_staging.bytes(),
                        "补丁滞留超过上限（写侧持续跟不上），退出补丁模式"
                    );
                    let partial = patch_staging.partial();
                    exit_patch_mode(
                        &mut screen_mode,
                        &mut patch_staging,
                        &mut force_encode,
                        &mut last_changed_permille,
                        &mut capture_tick,
                        &mut next_capture_at,
                        PatchExitReason::StagingAge,
                    );
                    // 半批横条已发出 → 控制端合成缓冲缺块，只能靠完整 IDR 修复；走与
                    // `RequestKeyframe` 相同的去重闸门（别为同一幅画面连打 IDR）。
                    if partial
                        && !keyframe_request_is_redundant(
                            force_keyframe,
                            idr_tracker.in_flight(),
                            idr_tracker.last_written_us(),
                            crate::clock::now_us(),
                        )
                    {
                        force_keyframe = true;
                    }
                }
            }
            let period = capture_tick_period(screen_mode.mode, &encode);
            let tick_now = Instant::now();
            if let Some(last) = last_capture_tick.replace(tick_now) {
                let dt_ms =
                    u64::try_from(tick_now.duration_since(last).as_millis()).unwrap_or(u64::MAX);
                tick_dt_sum_ms = tick_dt_sum_ms.saturating_add(dt_ms);
                tick_dt_count = tick_dt_count.saturating_add(1);
                if dt_ms > 40 {
                    tick_slow = tick_slow.saturating_add(1);
                }
            }
            // 固定相位：从上一拍的计划时刻推进。落后超过一整拍（循环被长任务占住）
            // 才重同步，避免追帧式突发。
            next_capture_at += period;
            if next_capture_at <= tick_now {
                next_capture_at = tick_now + period;
            }
            let scheduled = next_capture_at;
            schedule_capture(&mut capture_tick, &mut next_capture_at, scheduled);
            // 串行采集：上一次还没回来就跳过本轮，避免把阻塞线程池堆满。
            if capture_deadline.is_none() {
                // 会话中途「GPU 采集自动升级」（Windows 无人值守实例的登录解锁）：
                // 会话建立时可能还在安全桌面（Winlogon），只有 GDI `BitBlt`；用户登录
                // 回到 Default 后采集侧才具备 WGC/DXGI 能力，这里让同一场会话切过去，
                // 不必重连。
                //
                // **只做 false → true 的升级**：`gpu_capture_ready()` 的默认实现恒 false，
                // 若无条件赋值（而不是只在 false 时查一次）会把别处刚打开的 GPU 采集打掉。
                // 首张 GPU 帧会由编码任务按新采集设备重建编码器并以 IDR 编码
                // （见 `encode_loop` 的 `encoder_reset` 一次性重建）。
                if !gpu_capture
                    && matches!(codec, CodecId::H264 | CodecId::H265)
                    && screen.gpu_capture_ready()
                {
                    gpu_capture = true;
                    // GPU 采集可用后补丁模式的前提（GPU 纹理 + 变化网格）才成立。
                    if PATCH_MODE_ENABLED && !patch_capable {
                        patch_capable = screen.supports_patches();
                    }
                    // 升级前建的编码器可能绑着 `None`/旧会话的采集设备（NVENC 恒报
                    // `gpu_input == true`，无法据此判断）：让编码任务在首张 GPU 帧上
                    // 按新设备重建一次（`encoder_reset` 一次性信号）。
                    encoder_reset.store(true, Ordering::Relaxed);
                    info!("采集源已具备 GPU 能力，本会话切换为 GPU 纹理采集");
                }
                capture_request_us = Some(crate::clock::now_us());
                last_capture_dispatch = Some(tick_now);
                capture_generation = capture_generation.wrapping_add(1);
                capture_deadline = Some(Instant::now() + config.capture_watchdog);
                let display_now = display_id;
                let generation_now = capture_generation;
                let request = if screen_mode.captures_patches() {
                    CaptureRequest::Patches {
                        scale: encode.scale,
                        max_width: max_encode_width,
                    }
                } else {
                    CaptureRequest::Frame { gpu: gpu_capture }
                };
                // 采集是阻塞调用（xcap 的 portal 路径可能数秒），交给常驻 rt-capture 线程：
                // 不再每拍 `spawn_blocking`，也不再搬运采集对象。线程缺失/已退出时重建后重投。
                if let Some(worker) = capture_worker.as_mut() {
                    if !worker.submit(display_now, generation_now, request) {
                        worker.restart();
                        if !worker.submit(display_now, generation_now, request) {
                            warn!("采集线程不可用，本拍无结果（由看门狗兜底重试）");
                        }
                    }
                }
            } else {
                tick_spawn_skip = tick_spawn_skip.saturating_add(1);
            }
            continue;
        }

        tokio::select! {
            () = cancel.cancelled() => {
                "用户中断".clone_into(&mut reason);
                break Ok(SessionEnd { reason: reason.clone(), deliberate: true });
            }
            _ = heartbeat.tick() => {
                // 存活检测：队首是最老的未应答心跳。超过 `LIVENESS_TIMEOUT` 仍没配对，说明链路
                // 已经断了（中继停转发但 TCP 未断时对端不会给我们任何错误，会话会「永久冻结」
                // 而 UI 仍显示在线）。必须在容量上限的 `pop_front` 之前判（理由同控制器侧）。
                // 队列空（还没发过心跳）时不判。
                if heartbeat_sent.front().is_some_and(|sent| sent.elapsed() >= LIVENESS_TIMEOUT) {
                    let last_ack_ms = last_ack_at
                        .map(|at| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX));
                    warn!(?last_ack_ms, "对端心跳超时（链路可能已中断），结束会话");
                    "对端心跳超时（链路可能已中断）".clone_into(&mut reason);
                    break Ok(SessionEnd { reason: reason.clone(), deliberate: false });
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
                let periodic_us = u64::try_from(PERIODIC_KEYFRAME_INTERVAL.as_micros())
                    .unwrap_or(u64::MAX);
                let patch_recent =
                    screen_mode.recently_exited(PERIODIC_KEYFRAME_INTERVAL, std::time::Instant::now());
                let intra_refresh_active = encode_snapshot
                    .lock()
                    .ok()
                    .and_then(|slot| slot.as_ref().map(|snap| snap.intra_refresh_active))
                    .unwrap_or(false);
                if periodic_keyframe_due(
                    screen_mode.mode == ScreenMode::Video,
                    force_keyframe,
                    patch_recent,
                    intra_refresh_active,
                    last_kf_us,
                    crate::clock::now_us(),
                    periodic_us,
                ) {
                    force_keyframe = true;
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
                if let Err(err) = queues
                    .enqueue_ctrl(
                        &cancel,
                        SessionFrame::control(SessionMessage::Heartbeat {
                            t1_us: crate::clock::now_us(),
                        }),
                    )
                    .await
                {
                    break Err(err);
                }
                // 同一拍（1s）向控制器上报整机遥测。这里也把同一份数据喂给本机 UI
                // （被控端横幅/状态页要显示「采集 x ms · 编码 y ms」）。
                //
                // 读的都是共享槽/原子/本端变量，**不做任何阻塞调用**：`screen.capture_info()`
                // 由平台实现保证常数时间（只读几个 `AtomicU64` 与已缓存的适配器名）。
                let host = build_host_stats(
                    &screen,
                    &encode_snapshot,
                    &encode,
                    &rate,
                    &displays,
                    display_id,
                    screen_mode.is_patches(),
                    native_active,
                    capture_failures,
                    &mut last_capture_info,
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
                    tick_ms = if tick_dt_count > 0 {
                        tick_dt_sum_ms / u64::from(tick_dt_count)
                    } else {
                        0
                    },
                    tick_slow,
                    tick_spawn_skip,
                    cap_wait_ms = if cap_wait_count > 0 {
                        cap_wait_sum_ms / u64::from(cap_wait_count)
                    } else {
                        0
                    },
                    cap_wait_max_ms,
                    input_events,
                    display_max_ms,
                    "被控端每秒遥测"
                );
                // 诊断：每秒一行分阶段延迟汇总（**只在延迟诊断打开时**）。
                // 与上面的 `debug!` 分开：那条是既有遥测（debug 级），这条是给「切标签为什么
                // 慢」用的拆解（info 级、默认完全静默）。窗口由主循环/编码任务/写任务共写。
                if latency::enabled() {
                    if let Some(report) =
                        latency::take_report(&latency_window, Side::Controlled)
                    {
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
                tick_dt_sum_ms = 0;
                tick_dt_count = 0;
                tick_slow = 0;
                tick_spawn_skip = 0;
                cap_wait_sum_ms = 0;
                cap_wait_count = 0;
                cap_wait_max_ms = 0;
                input_events = 0;
                display_max_ms = 0;
                config.stats.report(SessionStats::Host(Box::new(host.clone())));
                if let Err(err) = queues
                    .enqueue_ctrl(&cancel, SessionFrame::control(SessionMessage::HostStats(host)))
                    .await
                {
                    break Err(err);
                }
                // C5 的每秒增量上报完即清零，下一窗口重新累计。
                capture_failures = 0;
            }
            outcome = capture_rx.recv(), if capture_deadline.is_some() => {
                match outcome {
                    // 过期结果：看门狗已判定该次采集丢失。丢掉它（在途的是另一次更晚的采集，
                    // **不能**清 `capture_deadline`）。
                    Some(CaptureOutcome { generation, .. }) if generation != capture_generation => {
                        debug!(generation, "丢弃过期的采集结果");
                    }
                    Some(CaptureOutcome {
                        payload,
                        started_us,
                        capture_us,
                        capture_ts_us,
                        cursor,
                        ..
                    }) => {
                        capture_deadline = None;
                        capture_timeouts = 0;
                        // 采集结果一回来就把下一拍**锚定在「上次派发 + 一个周期」**：
                        //   * 采集耗时 > 周期（120 档 8.3 ms、4K WGC 采集 p90 已到 13 ms）→
                        //     立刻补派，不再空等下一个网格点；
                        //   * 采集耗时 < 周期 → 精确排在派发+周期，不依赖旧网格相位。
                        // 旧实现把节拍钉在整毫秒网格上：网格点在采集在途时被 tick 分支跳过
                        // （`tick_spawn_skip`），结果回来还要再等下一个网格点——每帧白等半拍，
                        // 120 档被硬压成 ~55 fps。
                        let period = capture_tick_period(screen_mode.mode, &encode);
                        let next_dispatch = last_capture_dispatch
                            .map_or_else(Instant::now, |at| at + period);
                        let target = next_dispatch.max(Instant::now());
                        schedule_capture(&mut capture_tick, &mut next_capture_at, target);
                        // 采集在途期间有输入到达：不再等满周期，结果一回来立刻补拍（交互
                        // 优先）。这里用当前模式/生效帧率重算，因为采集期间可能刚换过档位
                        // 或进出过补丁模式。
                        if input_capture_pending {
                            input_capture_pending = false;
                            schedule_capture(
                                &mut capture_tick,
                                &mut next_capture_at,
                                Instant::now(),
                            );
                        }
                        // 远端光标形状：**只在变化时**发一条控制帧。`None` 表示平台不支持/读不到，
                        // 此时不发消息、也**不清** `last_cursor`（一次读取失败不该让控制端的光标
                        // 闪回箭头）。形状变化与鼠标是否移动无关，控制端据此更新图标。
                        if let Some(shape) = cursor {
                            if last_cursor != Some(shape) {
                                last_cursor = Some(shape);
                                if let Err(err) = queues
                                    .enqueue_ctrl(
                                        &cancel,
                                        SessionFrame::control(SessionMessage::CursorShape {
                                            shape,
                                        }),
                                    )
                                    .await
                                {
                                    break Err(err);
                                }
                            }
                        }
                        let mut capture_wait_us: Option<u64> = None;
                        if let Some(request_us) = capture_request_us.take() {
                            let wait_ms = capture_ts_us.saturating_sub(request_us) / 1000;
                            cap_wait_sum_ms = cap_wait_sum_ms.saturating_add(wait_ms);
                            cap_wait_count = cap_wait_count.saturating_add(1);
                            cap_wait_max_ms = cap_wait_max_ms.max(wait_ms);
                            let startup_us = started_us.saturating_sub(request_us);
                            capture_wait_us = Some(startup_us);
                            if latency::enabled() {
                                // 诊断拆分：派发 → 采集任务真正开始（阻塞线程池/调度等待）
                                // 与采集本身。两者之和就是上面的 `cap_wait`/`capture_us`。
                                latency::record(
                                    &latency_window,
                                    Stage::CaptureWait,
                                    startup_us,
                                );
                                latency::record(&latency_window, Stage::Capture, capture_us);
                            }
                        }
                        // 诊断：两条输入交互延迟（见 [`Stage::InputToCapture`] /
                        // [`Stage::InputToChange`]）。必须在 `match payload` 消费它之前算。
                        let mut input_to_capture_us = None;
                        let mut input_to_change_us = None;
                        if latency::enabled() {
                            let changed = match &payload {
                                CapturePayload::Frame(Some(frame)) => frame.changed_permille,
                                CapturePayload::Patches(Some(batch)) => batch.changed_permille,
                                _ => 0,
                            };
                            if let Some(input_us) = pending_input_capture_us {
                                if capture_ts_us >= input_us {
                                    let us = capture_ts_us.saturating_sub(input_us);
                                    latency::record(&latency_window, Stage::InputToCapture, us);
                                    input_to_capture_us = Some(us);
                                    pending_input_capture_us = None;
                                }
                            }
                            if let Some(input_us) = last_input_us {
                                // 只有**用户看得出来变了**的那一帧才算「画面开始变」；
                                // 悬停高亮之类的小重绘不消耗这个起点。
                                if changed >= INPUT_CHANGE_PERMILLE && capture_ts_us >= input_us {
                                    let us = capture_ts_us.saturating_sub(input_us);
                                    latency::record(&latency_window, Stage::InputToChange, us);
                                    input_to_change_us = Some(us);
                                    last_input_us = None;
                                }
                            }
                        }
                        match payload {
                            CapturePayload::Frame(frame) => {
                                if let Some(frame) = frame {
                                    debug!(capture_us, "采集一帧");
                                    last_changed_permille = frame.changed_permille;
                                    // 逐帧升档：用户一开始拖窗/切窗口就放量，不等下一次 1 Hz 反馈
                                    // （那正是「一开始操作先顿一下」的根因）。
                                    refresh_activity(
                                        &mut rate,
                                        &mut encode,
                                        &queues,
                                        &mut capture_tick,
                                        &mut next_capture_at,
                                        screen_mode.mode,
                                        last_changed_permille,
                                    );
                                    // 进入判据只喂**视频**采集：连续多次低活跃才值得付补丁模式的
                                    // 固定开销。命中时本帧必须充当**基准全帧**（见模块文档的顺序约束）。
                                    //
                                    // 必须排除已在补丁模式的情况：切换瞬间可能还有一次在途的
                                    // 视频采集结果，不排除的话它会把计数攒到阈值、在补丁模式里
                                    // 又发一次强制全帧。
                                    if patch_capable
                                        && !screen_mode.is_patches()
                                        && screen_mode.observe_video(
                                            frame.changed_permille,
                                            std::time::Instant::now(),
                                        )
                                    {
                                        // 基准帧必须是 **IDR**：补丁只覆盖变化矩形，静态区域
                                        // 沿用这一帧。若它继承了一张糊的参考（切标签/整页重绘
                                        // 那一帧被单帧预算压过），整页会长期糊住——补丁模式里
                                        // 编码器不跑，intra refresh 也停了，没有别的自愈路径。
                                        force_keyframe = true;
                                        force_encode = true;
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
                                        rates: encode,
                                        keyframe_bitrate_kbps: rate.keyframe_bitrate_kbps(),
                                        force_keyframe,
                                        force_encode,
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
                                            force_keyframe = false;
                                            force_encode = false;
                                        }
                                        Err(mpsc::error::TrySendError::Full(_)) => {
                                            debug!("编码队列已满，跳过本轮采集（编码前丢帧，不破坏参考链）");
                                        }
                                        Err(mpsc::error::TrySendError::Closed(_)) => break Err(link_closed()),
                                    }
                                } else {
                                    // C5：采集调用返回错误（`run_capture` 已记日志）。只计数——
                                    // 会话继续，下一拍照常采集。
                                    capture_failures = capture_failures.saturating_add(1);
                                }
                            }
                            CapturePayload::Patches(patches) => {
                                if !screen_mode.captures_patches() {
                                    // 两种情形都丢掉，且都是**安全**的：
                                    // - 已经不在补丁模式：切模式之后才回来的在途采集；
                                    // - 正在重设基准（`RequestKeyframe`）：这批矩形的采集时刻
                                    //   早于即将发出的 IDR，其内容已包含在那张整帧里，排在基准
                                    //   之后到达只会把新画面盖回旧内容。
                                    // 补丁「绝不静默丢弃」针对的是**补丁模式中**的补丁；这里是
                                    // 有意的、由一张完整全帧兜底的作废，故记 debug 即可。
                                    debug!(capture_us, "丢弃补丁模式之外的补丁采集结果");
                                } else if let Some(batch) = patches {
                                    let PatchBatch {
                                        width,
                                        height,
                                        changed_permille,
                                        rect_count,
                                        empty,
                                        messages,
                                        bytes,
                                    } = batch;
                                    // 目标帧缓冲尺寸必须与当前编码尺寸一致：显示器分辨率或缩放变了
                                    // （`SetQuality` / QoS 降分辨率）时控制器那块持久缓冲已作废。
                                    let (want_w, want_h) = displays
                                        .iter()
                                        .find(|d| d.id == display_id)
                                        .map_or((0, 0), |d| {
                                            let (width, height) = screen
                                                .encode_pixels(d.id)
                                                .unwrap_or((d.width, d.height));
                                            encode_target_dims(
                                                width,
                                                height,
                                                encode.scale,
                                                max_encode_width,
                                            )
                                        });
                                    if width != want_w || height != want_h {
                                        warn!(
                                            got_w = width,
                                            got_h = height,
                                            want_w,
                                            want_h,
                                            "补丁尺寸与编码尺寸不符，回到全帧"
                                        );
                                        // 尺寸不符 = 几何变化：参考链与控制器合成缓冲都作废，
                                        // 退出后必须重发 IDR。
                                        exit_patch_mode(
                                            &mut screen_mode,
                                            &mut patch_staging,
                                            &mut force_encode,
                                            &mut last_changed_permille,
                                            &mut capture_tick,
                                            &mut next_capture_at,
                                            PatchExitReason::SizeMismatch,
                                        );
                                        force_keyframe = true;
                                    } else if changed_permille > PATCH_EXIT_PERMILLE {
                                        debug!(changed_permille, "画面活跃度回升，退出补丁模式");
                                        // 只是画面变忙：参考链完好，退出后的第一帧 P 帧即可。
                                        exit_patch_mode(
                                            &mut screen_mode,
                                            &mut patch_staging,
                                            &mut force_encode,
                                            &mut last_changed_permille,
                                            &mut capture_tick,
                                            &mut next_capture_at,
                                            PatchExitReason::Activity,
                                        );
                                    } else if rect_count > MAX_REGION_RECTS {
                                        warn!(rects = rect_count, "脏矩形过多，退出补丁模式");
                                        exit_patch_mode(
                                            &mut screen_mode,
                                            &mut patch_staging,
                                            &mut force_encode,
                                            &mut last_changed_permille,
                                            &mut capture_tick,
                                            &mut next_capture_at,
                                            PatchExitReason::Rects,
                                        );
                                    } else {
                                        last_changed_permille = changed_permille;
                                        // 补丁模式下 QoS 闭环暂停，但逐帧升档仍然有效：只要补丁
                                        // 报告的面积跨过 Mixed/Active 边界，退出后的全帧帧率就
                                        // 已经放开（降档仍归 1 Hz 反馈的迟滞）。
                                        refresh_activity(
                                            &mut rate,
                                            &mut encode,
                                            &queues,
                                            &mut capture_tick,
                                            &mut next_capture_at,
                                            screen_mode.mode,
                                            last_changed_permille,
                                        );
                                        // 空矩形 = 本拍没有变化：只在保活间隔到点时发一条空
                                        // `RegionUpdate`（控制器侧的「长时间无帧」看门狗靠它）。
                                        let keepalive_due = screen_mode
                                            .last_patch_sent
                                            .is_none_or(|at| at.elapsed() >= PATCH_KEEPALIVE);
                                        if empty && !keepalive_due {
                                            debug!(capture_us, "补丁无变化且未到保活间隔，跳过");
                                        } else if let Some(messages) = messages {
                                            // 压缩已在采集任务里完成；这里只做带宽预算与入队。
                                            // 带宽兜底按**单拍总量**只判一次：补丁模式下 QoS
                                            // 闭环暂停，若一个窗口的补丁出码超过「有效码率 × 2」
                                            // 就回全帧——H.264 整帧在同样字节下至少是正常码流，
                                            // 继续发补丁只会更糟。
                                            let budget_kbps = rate
                                                .current()
                                                .bitrate_kbps
                                                .max(PATCH_MIN_BUDGET_KBPS)
                                                .saturating_mul(PATCH_BANDWIDTH_FACTOR)
                                                .min(PATCH_MAX_BUDGET_KBPS);
                                            if screen_mode.admit_patch_bytes(
                                                bytes,
                                                std::time::Instant::now(),
                                                budget_kbps,
                                            ) {
                                                let count = messages.len();
                                                // 整拍补丁**整批**进暂存区，而不是逐条 try 投递：
                                                // 队列满时不会留下「本批只发了一半」的中间态。
                                                //
                                                // 为什么不能像旧实现那样「投不进去就退出补丁模式」：
                                                // 画面队列只有 [`SCREEN_QUEUE`] 两深，刚进补丁模式
                                                // 时排在前面的基准 IDR 还在写（真机 ~240 KB / 190+
                                                // ms），第一条必然投不进去；退出又强制一个 IDR，于是
                                                // 「进入 → 5 ms 后 abort → 再打 IDR」自激。
                                                if patch_staging
                                                    .push_batch(messages, std::time::Instant::now())
                                                {
                                                    debug!(
                                                        capture_us,
                                                        messages = count,
                                                        rects = rect_count,
                                                        bytes,
                                                        staged_bytes = patch_staging.bytes(),
                                                        "补丁已进暂存区"
                                                    );
                                                    // 队列通常有空位：立刻补投一次，不必等下一拍
                                                    // （否则每条补丁白等最多一个采集周期）。
                                                    let drained = match drain_patch_staging(
                                                        &mut patch_staging,
                                                        &queues,
                                                        &mut screen_mode,
                                                        &screen_send_meter,
                                                    ) {
                                                        Ok(drained) => drained,
                                                        Err(err) => break Err(err),
                                                    };
                                                    if drained < count {
                                                        debug!(
                                                            drained,
                                                            pending = count - drained,
                                                            "画面队列暂无空位，补丁留在暂存区等下一拍"
                                                        );
                                                    }
                                                } else {
                                                    // 暂存区都装不下 = 写侧已经连续一整段没消化。
                                                    // 这**才是**真的跟不上：退回全帧（必要时 IDR）。
                                                    warn!(
                                                        bytes,
                                                        staged_bytes = patch_staging.bytes(),
                                                        rects = rect_count,
                                                        "补丁暂存区已满，写侧持续跟不上，退出补丁模式"
                                                    );
                                                    let partial = patch_staging.partial();
                                                    exit_patch_mode(
                                                        &mut screen_mode,
                                                        &mut patch_staging,
                                                        &mut force_encode,
                                                        &mut last_changed_permille,
                                                        &mut capture_tick,
                                                        &mut next_capture_at,
                                                        PatchExitReason::StagingFull,
                                                    );
                                                    // 半批已发出：控制端合成缓冲缺块，必须一帧完整
                                                    // IDR。它与控制器自己的 `RequestKeyframe` 走
                                                    // **同一道去重闸门**（见 [`KEYFRAME_DEDUP_WINDOW`]）。
                                                    if partial
                                                        && !keyframe_request_is_redundant(
                                                            force_keyframe,
                                                            idr_tracker.in_flight(),
                                                            idr_tracker.last_written_us(),
                                                            crate::clock::now_us(),
                                                        )
                                                    {
                                                        force_keyframe = true;
                                                    }
                                                }
                                            } else {
                                                warn!(
                                                    bytes,
                                                    budget_kbps,
                                                    "补丁出码超过窗口预算，退出补丁模式"
                                                );
                                                exit_patch_mode(
                                                    &mut screen_mode,
                                                    &mut patch_staging,
                                                    &mut force_encode,
                                                    &mut last_changed_permille,
                                                    &mut capture_tick,
                                                    &mut next_capture_at,
                                                    PatchExitReason::Budget,
                                                );
                                            }
                                        } else {
                                            warn!(
                                                capture_us,
                                                messages = 0,
                                                rects = rect_count,
                                                "补丁无法装入单拍预算，退出补丁模式"
                                            );
                                            exit_patch_mode(
                                                &mut screen_mode,
                                                &mut patch_staging,
                                                &mut force_encode,
                                                &mut last_changed_permille,
                                                &mut capture_tick,
                                                &mut next_capture_at,
                                                PatchExitReason::Budget,
                                            );
                                        }
                                    }
                                } else {
                                    // 补丁采集返回 None：本拍不适合补丁（活跃度/矩形数超限、
                                    // 检测不可用……），立刻回全帧。参考链没断，第一帧 P 帧即可。
                                    debug!("补丁采集未产出补丁，返回全帧视频");
                                    exit_patch_mode(
                                        &mut screen_mode,
                                        &mut patch_staging,
                                        &mut force_encode,
                                        &mut last_changed_permille,
                                        &mut capture_tick,
                                        &mut next_capture_at,
                                        PatchExitReason::NoPatches,
                                    );
                                }
                            }
                        }
                    }
                    // 防御性兜底（`capture_tx` 常驻，理论上不会 `None`）：解除在途状态。
                    None => capture_deadline = None,
                }
            }
            // 看门狗：采集 panic/挂死时结果永不回传，见 [`CAPTURE_WATCHDOG`]。到点即判定该次采集
            // 丢失：放弃它并继续下一拍（**不必**强制关键帧——丢的是**未编码**的采集，编码器的参考
            // 链完好无损）；连续多次才终止会话（见 [`MAX_CAPTURE_TIMEOUTS`]）。
            () = sleep(capture_deadline.unwrap_or_else(Instant::now).saturating_duration_since(Instant::now())), if capture_deadline.is_some() => {
                capture_deadline = None;
                capture_request_us = None;
                // 看门狗判定的这次采集视为丢失：线程可能挂死在阻塞调用里，换一条新线程继续
                // 下一拍（旧线程受控分离；它侥幸回传的结果会因代次过期被丢弃）。
                if let Some(worker) = capture_worker.as_mut() {
                    worker.restart();
                }
                // 在途期间有输入到达：超时放弃的这一次不算「刚采过」，立刻补一拍（见
                // [`input_capture_target`]）。否则这个标志会挂到下一次正常采集的结果上，
                // 让交互延迟多等一个周期。
                if input_capture_pending {
                    input_capture_pending = false;
                    if let Some(target) = input_capture_pull(
                        Instant::now(),
                        last_capture_tick,
                        capture_tick_period(screen_mode.mode, &encode),
                        next_capture_at,
                    ) {
                        schedule_capture(&mut capture_tick, &mut next_capture_at, target);
                    }
                }
                capture_timeouts = capture_timeouts.saturating_add(1);
                if capture_timeouts >= MAX_CAPTURE_TIMEOUTS {
                    warn!(count = capture_timeouts, "采集连续超时，判定采集侧已失效，结束会话");
                    break Err(RemoteError::Platform(format!(
                        "屏幕采集连续 {capture_timeouts} 次超时（每次超过 {CAPTURE_WATCHDOG:?}）"
                    )));
                }
                warn!(count = capture_timeouts, "在途采集超过看门狗时限，判定已丢失");
            }
            // 节拍线程到点唤醒；真正的派发由循环顶部的「到期即处理」统一执行
            // （见上方注释）。
            _ = tick_rx.recv() => {}
            // 显示器热插拔 / 分辨率变化复查。
            //
            // 会话开始时只枚举了一次，之后不复查会有两个后果：控制器的显示器列表永远陈旧；
            // 当前采集的显示器被拔掉后 `capture` 只 `warn!` 后继续，画面永久冻结而会话
            // 看起来还活着。5 秒的延迟对热插拔是可接受的。
            //
            // 枚举直接内联：Windows 的 `EnumDisplayMonitors` 是毫秒级，远小于一次采集（视
            // 平台可能几十毫秒到数秒），不值得为它再引一条 `spawn_blocking` 通道与在途标志
            // ——那反而让分支状态机多一个可出错点。
            _ = display_tick.tick() => {
                let display_started = Instant::now();
                let fresh = screen.displays();
                display_max_ms = display_max_ms.max(
                    u64::try_from(display_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                );
                if fresh.is_empty() {
                    // 空列表一律视为**一次枚举失败**（拔掉唯一显示器、锁屏/切桌面瞬间等）：
                    // 不应用。否则会把控制器列表清空、并把采集目标改成一块不存在的屏。
                    debug!("显示器枚举返回空列表，保留旧列表");
                } else if display_signature(&fresh) != display_signature(&displays) {
                    let old_current = displays.iter().find(|d| d.id == display_id).cloned();
                    let count = fresh.len();
                    displays = fresh;
                    // 控制队列（可取消地等空位、绝不丢）：GUI 据此刷新显示器下拉框。
                    if let Err(err) = queues
                        .enqueue_ctrl(
                            &cancel,
                            SessionFrame::control(SessionMessage::DisplayList(displays.clone())),
                        )
                        .await
                    {
                        break Err(err);
                    }
                    let new_current = displays.iter().find(|d| d.id == display_id);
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
                                display_id = new_id;
                            }
                            // 几何/来源都变了：补丁模式的持久缓冲与编码器尺寸都要重建。
                            screen_mode.exit(
                                PatchExitReason::Reconfigure,
                                std::time::Instant::now(),
                            );
                            patch_staging.clear();
                            force_keyframe = true;
                            schedule_capture(
                                &mut capture_tick,
                                &mut next_capture_at,
                                Instant::now(),
                            );
                        }
                        // 当前显示器还在但分辨率变了：同上（控制器那块合成帧已作废）。
                        (Some(old), Some(new))
                            if (old.width, old.height) != (new.width, new.height) =>
                        {
                            info!(
                                "显示器 {display_id} 分辨率变化 {}x{} -> {}x{}，重建编码器并强制关键帧",
                                old.width, old.height, new.width, new.height
                            );
                            screen_mode.exit(
                                PatchExitReason::Reconfigure,
                                std::time::Instant::now(),
                            );
                            patch_staging.clear();
                            force_keyframe = true;
                            schedule_capture(
                                &mut capture_tick,
                                &mut next_capture_at,
                                Instant::now(),
                            );
                        }
                        // 其它变化（拔插了别的显示器、primary 变了）：列表已刷新，当前采集目标
                        // 不受影响，参考链与几何都没变，**不**插 IDR。
                        (_, Some(_)) => {
                            info!("显示器列表变化（当前显示器 {display_id} 未变，共 {count} 台）");
                        }
                    }
                }
            }
            // 文件块生产**永不阻塞主循环**：先补投暂存区，再在 file 队列确实有空位时才读下一块。
            // `try_enqueue_file` 只做 `try_send`，满了就留在暂存区等下一拍；绝不 `.await` 空位。
            _ = file_tick.tick(), if transfer.has_outgoing() || queues.has_staged_file() => {
                if let Err(err) = queues.drain_file() {
                    break Err(err);
                }
                if queues.file_has_room() && transfer.has_outgoing() {
                    match transfer.next_outbound().await {
                        Ok(Some(msg)) => {
                            if let Err(err) = queues.dispatch_frame(&cancel, SessionFrame::file(msg)).await {
                                break Err(err);
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            warn!(error = %err, "文件读取失败，中断该次传输");
                            // 回发 `FileError`：发送方不再有 chunk 流动，对端的 `Incoming` 会一直挂着。
                            if let Err(send_err) =
                                send_file_errors(&mut queues, &cancel, transfer.abort_all(&err.to_string())).await
                            {
                                break Err(send_err);
                            }
                        }
                    }
                }
            }
            // 会话内路径迁移：周期 tick 只负责各等待态的超时。被控端没有「自动发起」，
            // 故空闲态一律不 tick（否则 `on_tick` 会替它「发起」一次，见 `MigrateMachine`）。
            () = tick_migrate(&mut migrate_tick),
                if machine.as_ref().is_some_and(|m| !m.is_idle() && !m.is_done()) =>
            {
                let now = Instant::now();
                let actions = machine.as_mut().map_or_else(Vec::new, |m| m.on_tick(now));
                if let (Some(rt), Some(tx)) = (migration.as_ref(), mig_evt_tx.as_ref()) {
                    let (fatal, _reported) = apply_migration_actions(
                        actions,
                        rt,
                        mig_handle.as_ref(),
                        tx,
                        &mut queues,
                        &cancel,
                    )
                    .await;
                    if let Some(err) = fatal {
                        break Err(err);
                    }
                }
            }
            // 迁移建立任务 / 写任务的事件（进程内，不上线）。
            Some(ev) = recv_migrate_event(&mut mig_evt_rx), if migration.is_some() => {
                let now = Instant::now();
                let actions = machine
                    .as_mut()
                    .map_or_else(Vec::new, |m| m.on_event(ev, now));
                if let (Some(rt), Some(tx)) = (migration.as_ref(), mig_evt_tx.as_ref()) {
                    let (fatal, _reported) = apply_migration_actions(
                        actions,
                        rt,
                        mig_handle.as_ref(),
                        tx,
                        &mut queues,
                        &cancel,
                    )
                    .await;
                    if let Some(err) = fatal {
                        break Err(err);
                    }
                }
            }
            incoming = reader.next() => {
                // 出码窗口推进器：每收到一条 `QosFeedback` 推进一次（无论这条反馈会不会被
                // 补丁模式忽略），窗口因此恰好是「上一条反馈 → 本条反馈」，与控制器
                // `recv_kbps` 的窗口一致。首条反馈的窗口是「会话开始 → 首条反馈」。
                // 同时给出本窗口**实测发出帧率**（`frames`），供 QoS 解码占用率使用。
                let mut advance_meter = |meter: &ScreenSendMeter| -> (Option<u32>, Option<u32>) {
                    let now = Instant::now();
                    let elapsed = now.duration_since(meter_at);
                    let total_bytes = meter.total_bytes();
                    let total_frames = meter.total_frames();
                    let sample = (
                        window_kbps(meter_bytes, total_bytes, elapsed),
                        window_fps(meter_frames, total_frames, elapsed),
                    );
                    meter_bytes = total_bytes;
                    meter_frames = total_frames;
                    meter_at = now;
                    (Some(sample.0), Some(sample.1))
                };
                match incoming {
                    Some(Ok(frame)) => {
                        // 迁移消息优先：六个 `Path*` 变体只由状态机消费，其余原样落到下面的既有
                        // 处理。动作在这里**同步执行**——`ActivateRead` 必须在下一轮 `reader.next()`
                        // 之前生效，否则下一次读还会从旧流取值（控制器已切到新流上写）。
                        if let Some(machine) = machine.as_mut() {
                            let now = Instant::now();
                            if let Some(actions) = machine.on_message(&frame.message, now) {
                                if let (Some(rt), Some(tx)) =
                                    (migration.as_ref(), mig_evt_tx.as_ref())
                                {
                                    let (fatal, _reported) = apply_migration_actions(
                                        actions,
                                        rt,
                                        mig_handle.as_ref(),
                                        tx,
                                        &mut queues,
                                        &cancel,
                                    )
                                    .await;
                                    if let Some(err) = fatal {
                                        break Err(err);
                                    }
                                }
                                continue;
                            }
                        }
                        match frame.message {
                        SessionMessage::Input(event) => {
                            input_events = input_events.saturating_add(1);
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
                                            &latency_window,
                                            Stage::Inject,
                                            u64::try_from(inject_started.elapsed().as_micros())
                                                .unwrap_or(u64::MAX),
                                        );
                                        last_input_us = Some(now);
                                        pending_input_capture_us = Some(now);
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
                                if capture_deadline.is_some() {
                                    // 采集在途：等结果回来时立刻补拍（见 capture_rx 分支）。
                                    input_capture_pending = true;
                                } else if let Some(target) = input_capture_pull(
                                    Instant::now(),
                                    last_capture_tick,
                                    capture_tick_period(screen_mode.mode, &encode),
                                    next_capture_at,
                                ) {
                                    schedule_capture(
                                        &mut capture_tick,
                                        &mut next_capture_at,
                                        target,
                                    );
                                    // `select!` 之后没有其它语句：本分支一结束就立刻回到循环顶部
                                    // 的「到期即派发」。因此 `target <= now` 时零额外等待（不经过
                                    // pacer 唤醒或下一轮 `select!` 轮询）；若 `target` 在未来，
                                    // 顶部检查不成立，仍由 pacer 按新相位到点唤醒。
                                }
                            }
                        }
                        SessionMessage::SetAudioEnabled { enabled } => {
                            if let Some(tx) = &audio_enabled_tx {
                                // 监督任务负责真正的启停与 `AudioStatus` 上报；这里只转发意图。
                                // 本端没有采集源时忽略——握手后那条 `available:false` 已经
                                // 告诉了控制端原因，重复回状态没有意义。
                                let _ = tx.send(enabled);
                            } else {
                                debug!("本端没有音频采集源，忽略 SetAudioEnabled");
                            }
                        }
                        SessionMessage::LockScreen => {                            // 仅完全控制模式：仅观看/仅文件传输不该改变远端机器状态。
                            if inject {
                                match input.lock_screen() {
                                    Ok(()) => info!("控制端请求锁定屏幕，已执行"),
                                    Err(err) => warn!(error = %err, "控制端请求锁定屏幕失败"),
                                }
                            } else {
                                debug!("非完全控制模式，忽略锁屏请求");
                            }
                        }
                        SessionMessage::SelectDisplay { display: target } => {
                            // 切换采集目标后参考画面作废：分辨率/内容都变了，必须重发关键帧。
                            if displays.iter().any(|d| d.id == target) {
                                display_id = target;
                                // 几何变了：补丁模式（以及正在等的进入）一律作废，控制器那块
                                // 持久帧缓冲的尺寸已经不对了。
                                screen_mode.exit(
                                    PatchExitReason::Reconfigure,
                                    std::time::Instant::now(),
                                );
                                patch_staging.clear();
                                force_keyframe = true;
                                let at = Instant::now() + encode.capture_interval();
                                schedule_capture(&mut capture_tick, &mut next_capture_at, at);
                            } else {
                                // `display` 会与 `tracing::display` 撞名，故用 target 命名。
                                warn!(target, "控制器请求了不存在的显示器");
                            }
                        }
                        SessionMessage::SetQuality { preset } => {
                            // 档位是**上限**：换上限并把闭环重置到新上限（用户显式意图，不带降级历史）。
                            // 「原生」档由控制端显式选择时无视被控端本机偏好，直接把编码宽度上限
                            // 放宽到原生（仅硬件 H.264/H.265；VP9 仍 1920）。切回其它档位则恢复到
                            // 本机 `native_resolution` 偏好对应的上限。
                            let native_requested =
                                config.native_resolution || preset == QualityPreset::Native;
                            let want_width = effective_max_encode_width(codec, native_requested);
                            if want_width != max_encode_width {
                                max_encode_width = want_width;
                                native_active = max_encode_width > MAX_ENCODE_WIDTH;
                                screen.set_max_encode_width(max_encode_width);
                                max_encode_width_shared
                                    .store(max_encode_width, Ordering::Relaxed);
                                info!(
                                    "编码宽度上限（被控端） max_width={} native={}",
                                    max_encode_width, native_active
                                );
                            }
                            // 原生分辨率会话按**当前显示器面积**放大（见 `session_encode_options`）。
                            rate.set_ceiling(session_encode_options(
                                preset.options(),
                                native_bitrate_permille(
                                    display_encode_pixels(
                                        &*screen,
                                        displays.iter().find(|d| d.id == display_id),
                                    ),
                                    native_active,
                                ),
                            ));
                            // 用户显式选的帧率优先级高于档位默认值：换画质不应把它覆盖回去。
                            if let Some(fps) = selected_fps {
                                rate.set_frame_rate_ceiling(fps);
                            }
                            encode = rate.current();
                            // pacing 跟随 AIMD 链路码率（大帧摊开的时间按它算）。
                            apply_rate_budget(&queues, &rate);
                            // 档位可能改缩放 → 几何可能变化：补丁模式的持久缓冲尺寸随之作废，
                            // 必须退出（并靠下面的 `force_keyframe` 重发基准）。
                            screen_mode.exit(
                                PatchExitReason::Reconfigure,
                                std::time::Instant::now(),
                            );
                            patch_staging.clear();
                            let at = Instant::now() + encode.capture_interval();
                            schedule_capture(&mut capture_tick, &mut next_capture_at, at);
                            force_keyframe = true;
                        }
                        SessionMessage::SetFrameRate { fps } => {
                            // 帧率是**上限**，且只动采集节拍与编码器的 fps（在线重配置，**不重建**）。
                            selected_fps = Some(fps);
                            rate.set_frame_rate_ceiling(fps);
                            encode = rate.current();
                            apply_rate_budget(&queues, &rate);
                            // 补丁模式可以留着（帧率只影响空补丁的保活节拍），但节拍要按新值重排。
                            let at = Instant::now() + capture_tick_period(screen_mode.mode, &encode);
                            schedule_capture(&mut capture_tick, &mut next_capture_at, at);
                            // **不置 `force_keyframe`**：纯帧率变化只动采集节拍与编码器的在线 fps，
                            // 参考链不变；插 IDR 会多一个带宽尖峰（阶段 2/3 一直在避免的）。
                            // `SetQuality` 需要关键帧是因为它可能改变编码分辨率（几何变化）。
                            info!("帧率上限已切换（被控端） fps={}", encode.fps);
                        }
                        SessionMessage::QosFeedback {
                            rtt_ms,
                            recv_kbps,
                            decode_ms,
                            backlog,
                            ..
                        } if screen_mode.is_patches() =>
                        {
                            // **补丁模式下闭环暂停**：控制器此刻不解码视频，`decode_ms` /
                            // `recv_kbps` 都是陈旧值（甚至是 0），喂给 AIMD 只会制造假拥塞/假饱和，
                            // 把码率帧率压低，等回到全帧时画面先糊一截。回到全帧后的下一条反馈
                            // 自然恢复闭环（AIMD 状态本身没被污染）。
                            //
                            // 出码窗口仍要推进（丢弃返回值）：否则退出补丁模式后的首个窗口会把
                            // 整个补丁期间的字节都算进去，得到一个虚高的 `sent_kbps`。
                            let _ = advance_meter(&screen_send_meter);
                            // （返回值是 `(kbps, 实测 fps)`，这里只需推进窗口、丢弃样本）
                            debug!(
                                rtt_ms,
                                recv_kbps,
                                decode_ms,
                                backlog,
                                "补丁模式下忽略 QoS 反馈（控制器未解码视频）"
                            );
                        }
                        SessionMessage::QosFeedback {
                            rtt_ms,
                            recv_kbps,
                            decode_ms,
                            backlog,
                            ..
                        } if !NETWORK_LIMITS_ENABLED =>
                        {
                            // 网络流量限制已关闭：只推进出码窗口（保持统计口径连续），不参与任何
                            // 码率/帧率/分辨率调整——始终按档位上限编码。
                            let _ = advance_meter(&screen_send_meter);
                            debug!(
                                rtt_ms,
                                recv_kbps,
                                decode_ms,
                                backlog,
                                "网络流量限制已关闭，忽略 QoS 反馈"
                            );
                        }
                        SessionMessage::QosFeedback {
                            rtt_ms,
                            recv_kbps,
                            decode_ms,
                            backlog,
                            bw_kbps,
                            trend_permille,
                            trend_state,
                            loss_permille,
                        } => {
                            // 控制器的每秒反馈 + 本端出站队列积压 → 一次 AIMD 决策。
                            // **码率/帧率走在线重配置（不重建、不插 IDR）**，只有降分辨率才置
                            // `force_keyframe`（几何变化，见 [`crate::qos`]）。
                            //
                            // 先喂**本端**的变化面积：它只收紧/放开生效值上限，不改 AIMD 状态、
                            // 不置关键帧（见 `RateController::observe_activity`）。升档已由每帧的
                            // `promote_activity` 抢先完成，这里主要负责**带迟滞的降档**。
                            rate.observe_activity(last_changed_permille);
                            let local_backlog =
                                u32::try_from(queues.screen_backlog()).unwrap_or(u32::MAX);
                            // 上一个窗口**实际交给画面队列**的码率（视频 + 补丁）。窗口由
                            // `advance_meter` 推进为「上一条反馈 → 本条反馈」，与控制器回报的
                            // `recv_kbps`（同一段窗口）只差一个单向延迟，可安全算投递率；
                            // 首条反馈没有窗口（`None`），不算投递率。
                            let (sent_kbps_now, measured_fps_now) = advance_meter(&screen_send_meter);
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
                            let estimate = transport_estimate_from_wire(
                                bw_kbps,
                                trend_permille,
                                trend_state,
                                loss_permille,
                            );
                            let decision = apply_qos_feedback(
                                &mut rate,
                                &feedback,
                                local_backlog,
                                sent_kbps_now,
                                &estimate,
                                std::time::Instant::now(),
                            );
                            if decision.rates.fps != encode.fps {
                                // 帧率变了：采集节拍要立刻跟着变（与 `SetQuality` 同款）。
                                let at = Instant::now() + decision.rates.capture_interval();
                                schedule_capture(&mut capture_tick, &mut next_capture_at, at);
                            }
                            encode = decision.rates;
                            apply_rate_budget(&queues, &rate);
                            if decision.force_keyframe {
                                force_keyframe = true;
                            }
                            let signature = (
                                decision.action,
                                encode.bitrate_kbps,
                                encode.fps,
                                encode.scale.to_bits(),
                            );
                            if last_qos_log != Some(signature) {
                                last_qos_log = Some(signature);
                                // 投递率也内联进消息文本：GUI 日志层会丢掉 tracing 字段，只保留文本。
                                let delivery_ratio = sent_kbps_now.filter(|sent| *sent > 0).map_or(0.0, |sent| {
                                    f64::from(recv_kbps) / f64::from(sent)
                                });
                                // 首条反馈尚无窗口时打印 `-`，别让读者把 0 当成真实出码。
                                let sent_label = sent_kbps_now.map_or_else(
                                    || "-".to_owned(),
                                    |sent| sent.to_string(),
                                );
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
                        SessionMessage::RequestKeyframe { display } => {
                            // 控制器解码失败/丢弃了参考帧时的恢复请求。它要的就是一张整幅重编的
                            // IDR：在补丁模式下这张 IDR 同时是**新的合法基准**，所以动作是
                            // 「换基底、继续补丁」，**不是**退出补丁模式（见 [`rebase_patch_base`]
                            // 与 [`PatchMode::begin_rebase`]：旧实现退出 + 10–20 s 冷却，把控制器
                            // 侧的一次故障放大成整帧窗口，真机补丁占比因此从 28% 掉到 2%）。
                            //
                            // **同一个 IDR 不连打**（`display` 也必须匹配：请求别的显示器与当前
                            // 参考链无关）：控制器侧一次丢帧事件会连发 2–4 次请求（实测间隔
                            // 421–800 ms，见 [`KEYFRAME_DEDUP_WINDOW`]），而一张 IDR 从编码到
                            // 写完要 190–281 ms、控制器解码还要 61 ms 均值 / 516 ms 峰值。已有
                            // IDR 在途、或有待发的 IDR、或刚写出不到窗口，一律吸收——但**必须
                            // 记一条日志**：现场看不到的话，「控制器一直在请求、画面却不动」
                            // 与「请求被吞了」两种情况无法区分。
                            if display != display_id {
                                // `display` 会与 `tracing::display` 撞名（见 `SelectDisplay` 分支
                                // 的同款处理），字段值改用一个别名。
                                let requested = display;
                                debug!(
                                    requested,
                                    current = display_id,
                                    "忽略非当前显示器的关键帧请求"
                                );
                            } else if keyframe_request_is_redundant(
                                force_keyframe,
                                idr_tracker.in_flight(),
                                idr_tracker.last_written_us(),
                                crate::clock::now_us(),
                            ) {
                                let since_written_ms = {
                                    let last = idr_tracker.last_written_us();
                                    let now = crate::clock::now_us();
                                    if last == 0 { None } else { Some(now.saturating_sub(last) / 1000) }
                                };
                                info!(
                                    in_flight = idr_tracker.in_flight(),
                                    force_keyframe,
                                    since_written_ms = ?since_written_ms,
                                    window_ms = u64::try_from(KEYFRAME_DEDUP_WINDOW.as_millis())
                                        .unwrap_or(u64::MAX),
                                    "去重：已有 IDR 在途/待发或刚写出，吸收重复的关键帧请求"
                                );
                            } else if screen_mode.is_patches() {
                                // 补丁模式：发一张 IDR 当**新基准**，然后留在补丁模式。
                                if rebase_patch_base(
                                    &mut screen_mode,
                                    &mut patch_staging,
                                    &mut force_keyframe,
                                    &mut force_encode,
                                    &base_frame_sent,
                                    &mut capture_tick,
                                    &mut next_capture_at,
                                ) {
                                    info!(
                                        "补丁模式下收到关键帧请求：发一张 IDR 重建基准并留在补丁模式"
                                    );
                                } else {
                                    // 已经在等基准帧（进入或上一次重设）：那张本来就是 IDR。
                                    debug!("已在等待基准帧，关键帧请求由在途 IDR 满足");
                                }
                            } else {
                                force_keyframe = true;
                            }
                        }
                        SessionMessage::Clipboard { text } => {
                            if let Some(cb) = clipboard.clone() {
                                // `Clipboard::set` 在 X11 下别的进程持有 selection 时可长时间阻塞：
                                // 移出 async worker，否则会饿死同一 worker 上的控制通道读循环与心跳。
                                // 同时必须对取消敏感，见 `blocking_or_cancel`。
                                match blocking_or_cancel(&cancel, move || cb.set(&text)).await {
                                    Ok(Ok(())) => {}
                                    Ok(Err(err)) => warn!(error = %err, "写入剪贴板失败"),
                                    // 取消：交循环出口统一归一成「用户中断」（与发送路径一致）。
                                    Err(RemoteError::Cancelled) => break Err(RemoteError::Cancelled),
                                    Err(err) => warn!(error = %err, "写入剪贴板任务失败"),
                                }
                            } else {
                                debug!("本端未安装剪贴板实现，忽略写入");
                            }
                        }
                        SessionMessage::ClipboardRequest => {
                            // 同上：`Clipboard::get` 也可能无限阻塞，放阻塞线程并让它可被取消。
                            let text = match clipboard.clone() {
                                Some(cb) => match blocking_or_cancel(&cancel, move || cb.get()).await {
                                    Ok(Ok(text)) => text,
                                    Ok(Err(err)) => {
                                        warn!(error = %err, "读取剪贴板失败");
                                        String::new()
                                    }
                                    Err(RemoteError::Cancelled) => break Err(RemoteError::Cancelled),
                                    Err(err) => {
                                        warn!(error = %err, "读取剪贴板任务失败");
                                        String::new()
                                    }
                                },
                                None => String::new(),
                            };
                            if let Err(err) = queues
                                .enqueue_ctrl(&cancel, SessionFrame::control(SessionMessage::Clipboard { text }))
                                .await
                            {
                                break Err(err);
                            }
                        }
                        SessionMessage::Heartbeat { .. } => {
                            // t2 = 收到时刻、t3 = 发出时刻（本端单调时钟）。控制器用 t1/t2/t3/t4
                            // 估计两端时钟偏差，进而算端到端延迟。
                            let t2_us = crate::clock::now_us();
                            let ack = SessionMessage::HeartbeatAck {
                                t2_us,
                                t3_us: crate::clock::now_us(),
                            };
                            if let Err(err) = queues
                                .enqueue_ctrl(&cancel, SessionFrame::control(ack))
                                .await
                            {
                                break Err(err);
                            }
                        }
                        SessionMessage::HeartbeatAck { .. } => {
                            let now = Instant::now();
                            last_ack_at = Some(now);
                            if let Some(sent) = heartbeat_sent.pop_front() {
                                if let Some(rtt) = trusted_rtt(sent, now) {
                                    config.stats.report(SessionStats::Rtt(rtt));
                                }
                            }
                        }
                        SessionMessage::Bye { reason: r } => {
                            reason = r;
                            break Ok(SessionEnd { reason: reason.clone(), deliberate: true });
                        }
                        file @ (SessionMessage::FileList { .. }
                        | SessionMessage::FileListRequest { .. }
                        | SessionMessage::FileDownloadRequest { .. }
                        | SessionMessage::FileUploadRequest { .. }
                        | SessionMessage::FileAccept { .. }
                        | SessionMessage::FileChunk { .. }
                        | SessionMessage::FileDone { .. }
                        | SessionMessage::FileError { .. }) => {
                            match transfer.on_message(file).await {
                                Ok(replies) => {
                                    // 按分类投递：`FileError` 与数据块同队列（顺序在已有 chunk 之后），
                                    // 其余文件协议小消息走控制队列。
                                    let mut write_err = None;
                                    for reply in replies {
                                        if let Err(err) =
                                            queues.dispatch_frame(&cancel, SessionFrame::file(reply)).await
                                        {
                                            write_err = Some(err);
                                            break;
                                        }
                                    }
                                    if let Some(err) = write_err {
                                        break Err(err);
                                    }
                                }
                                Err(err) => {
                                    warn!(error = %err, "文件落盘失败，中断该次传输");
                                    if let Err(send_err) =
                                        send_file_errors(&mut queues, &cancel, transfer.abort_all(&err.to_string())).await
                                    {
                                        break Err(send_err);
                                    }
                                }
                            }
                        }
                        other => debug!(?other, "被控端收到未处理的消息"),
                        }
                    }
                    Some(Err(err)) => break Err(RemoteError::Codec(err.to_string())),
                    None => {
                        "对端已关闭连接".clone_into(&mut reason);
                        break Ok(SessionEnd { reason: reason.clone(), deliberate: false });
                    }
                }
            }
        }
    };

    // 取消也可能发生在某个 `send_cancellable` 里（对端停读、写缓冲填满时）：统一按「用户中断」
    // 正常收尾，与上面的 `cancel` 分支语义一致。
    let result = match result {
        Err(RemoteError::Cancelled) => {
            "用户中断".clone_into(&mut reason);
            Ok(SessionEnd {
                reason: reason.clone(),
                deliberate: true,
            })
        }
        other => other,
    };

    // 采集线程随会话结束：停止接收新任务并在空闲时回收（正阻塞在采集调用里的线程受控
    // 分离，返回后自行退出——阻塞调用本身无法打断）。
    if let Some(worker) = capture_worker.take() {
        worker.shutdown();
    }
    // 会话正在收尾：在途传输一并作废。这里**不必**回发 `abort_all` 的 `FileError`——`Bye` 马上
    // 就到，对端收尾时同样会清掉自己的在途传输，不会挂在半途。
    let _ = transfer.abort_all(&reason);
    // 收尾帧走独立的无界 close 通道：即便取消已触发、普通队列全满，写任务仍会限时尽力写出
    // `Bye`（见 `writer_loop`），使对端把它记成「主动结束」而不是「连接断开」。
    queues.close(SessionFrame::control(SessionMessage::Bye {
        reason: reason.clone(),
    }));
    // 编码任务先停：它可能正阻塞在画面队列的 `send` 上（对端停读）。关掉它的输入队列并限时等待，
    // 超时则中止——它的 `send` 在写任务退出后会拿到 `Closed`，正常收场。
    drop(encode_tx);
    let mut encode_task = encode_task;
    let _ = timeout(BYE_TIMEOUT, &mut encode_task).await;
    encode_task.abort();
    // 丢弃三个普通队列的发送端：写任务在取消后只等 close，这些队列是否还有残留帧都不再重要。
    drop(queues);
    // 写任务自己的 `Bye` 发送也限时（`BYE_TIMEOUT`），这里再给一个上界；超时则中止它——写任务
    // 仍卡在停读的对端上时，只有丢弃写半边（= 关闭 socket）才能避免把连接泄漏到 TCP 超时。
    let mut writer_task = writer_task;
    let _ = timeout(BYE_TIMEOUT, &mut writer_task).await;
    writer_task.abort();
    result
}

/// 音频采集监督任务：把「控制端请求启停」翻译成阻塞采集线程的启停。
///
/// 采集是阻塞的（WASAPI 20 ms 一帧），只能跑在 `spawn_blocking` 里；监督任务自己只做
/// 状态机，不碰设备。返回的 `watch::Sender` 由主循环在收到
/// [`SessionMessage::SetAudioEnabled`] 时写入。
fn spawn_audio_supervisor(
    source: Arc<dyn AudioSource>,
    ctrl: mpsc::Sender<SessionFrame>,
    audio: mpsc::Sender<SessionFrame>,
    allowed: Arc<AtomicBool>,
    stats: SessionStatsReporter,
    cancel: CancellationToken,
) -> watch::Sender<bool> {
    let (enabled_tx, enabled_rx) = watch::channel(false);
    tokio::spawn(audio_supervisor(
        source, ctrl, audio, allowed, stats, enabled_rx, cancel,
    ));
    enabled_tx
}

/// 监督循环：一次只允许一个阻塞采集任务；禁用时置停止位并等它退出。
async fn audio_supervisor(
    source: Arc<dyn AudioSource>,
    ctrl: mpsc::Sender<SessionFrame>,
    audio: mpsc::Sender<SessionFrame>,
    allowed: Arc<AtomicBool>,
    stats: SessionStatsReporter,
    mut enabled: watch::Receiver<bool>,
    cancel: CancellationToken,
) {
    /// 已完成任务的回收间隔：采集任务自行退出（设备错误）时不阻塞下一次 enable。
    const REAP_INTERVAL: Duration = Duration::from_millis(200);

    let mut running: Option<(tokio::task::JoinHandle<()>, Arc<AtomicBool>)> = None;
    let mut reap = interval_at(Instant::now() + REAP_INTERVAL, REAP_INTERVAL);
    reap.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                if let Some((_, stop)) = running.take() {
                    stop.store(true, Ordering::Relaxed);
                }
                return;
            }
            changed = enabled.changed() => {
                if changed.is_err() {
                    if let Some((_, stop)) = running.take() {
                        stop.store(true, Ordering::Relaxed);
                    }
                    return;
                }
                if *enabled.borrow() {
                    if running.is_none() {
                        let stop = Arc::new(AtomicBool::new(false));
                        let task = {
                            let source = Arc::clone(&source);
                            let ctrl = ctrl.clone();
                            let audio = audio.clone();
                            let allowed = Arc::clone(&allowed);
                            let stats = stats.clone();
                            let stop = Arc::clone(&stop);
                            tokio::task::spawn_blocking(move || {
                                run_audio_capture(
                                    &*source, &ctrl, &audio, &allowed, &stats, &stop,
                                );
                            })
                        };
                        running = Some((task, stop));
                    }
                } else if let Some((task, stop)) = running.take() {
                    stop.store(true, Ordering::Relaxed);
                    // 采集任务每 20 ms 检查一次停止位；这里等它把设备关干净再允许下一次启动。
                    let _ = task.await;
                }
            }
            _ = reap.tick() => {
                if running.as_ref().is_some_and(|(task, _)| task.is_finished()) {
                    if let Some((task, _)) = running.take() {
                        let _ = task.await;
                    }
                }
            }
        }
    }
}

/// 阻塞采集循环（`spawn_blocking` 内运行）。
///
/// 所有状态变化都直接投进控制队列（`blocking_send` 在这个阻塞线程上可接受：控制队列深
/// 32，而状态消息每个会话只有几次）。
#[expect(
    clippy::too_many_lines,
    reason = "启动重试 + 采集循环 + 收尾状态是一段不可拆的状态机，拆开反而看不到停止路径"
)]
fn run_audio_capture(
    source: &dyn AudioSource,
    ctrl: &mpsc::Sender<SessionFrame>,
    audio: &mpsc::Sender<SessionFrame>,
    allowed: &AtomicBool,
    reporter: &SessionStatsReporter,
    stop: &AtomicBool,
) {
    let capability = source.capability();
    if !allowed.load(Ordering::Relaxed) {
        let mut status = capability;
        status.enabled = false;
        status.reason = Some("本机已停止转发声音".to_owned());
        send_audio_status(ctrl, reporter, &status);
        return;
    }
    // 启动失败按 2 秒退避重试，**不永久放弃**：无人值守实例经常在音频服务就绪之前
    // 启动（服务先于 LogonUI），一次探测失败就退出会让整场会话永远没有声音。
    // 只用分片睡眠，保持对 stop / 本地否决的响应。
    let mut reported_failure = false;
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if !allowed.load(Ordering::Relaxed) {
            let mut status = capability.clone();
            status.enabled = false;
            status.reason = Some("本机已停止转发声音".to_owned());
            send_audio_status(ctrl, reporter, &status);
            return;
        }
        match source.start() {
            Ok(()) => break,
            Err(err) => {
                if !reported_failure {
                    warn!(error = %err, "启动音频采集失败，2 秒后重试");
                    let mut status = capability.clone();
                    status.enabled = false;
                    status.available = false;
                    status.reason = Some(format!("启动音频采集失败（将重试）: {err}"));
                    send_audio_status(ctrl, reporter, &status);
                    reported_failure = true;
                }
                let mut waited = 0_u32;
                while waited < 2_000
                    && !stop.load(Ordering::Relaxed)
                    && allowed.load(Ordering::Relaxed)
                {
                    std::thread::sleep(Duration::from_millis(100));
                    waited += 100;
                }
            }
        }
    }

    let mut status = capability;
    status.available = true;
    status.enabled = true;
    status.reason = None;
    send_audio_status(ctrl, reporter, &status);
    info!(
        sample_rate = status.sample_rate,
        channels = status.channels,
        "音频采集已启动"
    );

    let mut seq = 0_u64;
    let mut failure: Option<String> = None;
    let mut vetoed = false;
    // 诊断：设备已启动但长时间没有任何数据（无人值守实例的 loopback 可能拿不到音频端点）。
    let mut last_packet_at = std::time::Instant::now();
    let mut warned_silent = false;
    while !stop.load(Ordering::Relaxed) {
        // 用户在本会话里点了「停止转发声音」：立刻停，并把原因带回控制端。
        if !allowed.load(Ordering::Relaxed) {
            vetoed = true;
            break;
        }
        match source.read_packet(stop) {
            Ok(Some(packet)) => {
                seq = seq.wrapping_add(1);
                last_packet_at = std::time::Instant::now();
                warned_silent = false;
                let frame = SessionFrame::audio(SessionMessage::AudioPacket {
                    seq,
                    capture_ts_us: packet.capture_ts_us,
                    data: packet.data,
                });
                match audio.try_send(frame) {
                    // 队列满：丢**最新**包（不让延迟累积），播放侧 PLC 抹平。
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
            // 实现内部的等待窗口到期，或 stop 已置位。
            Ok(None) => {
                if !warned_silent && last_packet_at.elapsed() >= Duration::from_secs(3) {
                    warn!(
                        "音频采集设备已启动但 3 秒内没有任何数据（无人值守实例可能拿不到音频端点）"
                    );
                    warned_silent = true;
                }
            }
            Err(err) => {
                failure = Some(err.to_string());
                break;
            }
        }
    }
    source.stop();

    status.enabled = false;
    if let Some(err) = failure {
        status.available = false;
        status.reason = Some(format!("音频采集中断: {err}"));
    } else if vetoed {
        status.reason = Some("本机已停止转发声音".to_owned());
    } else {
        status.reason = None;
    }
    send_audio_status(ctrl, reporter, &status);
    if let Some(reason) = &status.reason {
        info!(reason = %reason, "音频采集已停止");
    } else {
        info!("音频采集已停止");
    }
}

/// 把一条 [`AudioState`] 作为 `AudioStatus` 投进控制队列（绝不丢、可阻塞发送），
/// 同时喂本机 UI（被控端状态页的「正在转发声音」）。
fn send_audio_status(
    ctrl: &mpsc::Sender<SessionFrame>,
    reporter: &SessionStatsReporter,
    status: &AudioState,
) {
    let _ = ctrl.blocking_send(SessionFrame::control(status.to_message()));
    reporter.report(SessionStats::Audio(status.clone()));
}

/// 计算一帧的 pacing 方案：`(每块字节数, 块间等待)`；`None` = 走原来的整帧发送。
/// 抽成纯函数便于单测锁定三条上界：
/// - 单个间隙 ≤ [`PACING_MAX_GAP`]（码率读数离谱时不会把一帧拖成秒级）；
/// - 全部间隙之和 ≤ [`PACING_MAX_WAIT_FACTOR`] × 该帧自然串行时间；
/// - **实际 sleep 的总量另有 [`PACING_MAX_TOTAL_WAIT`]（20 ms）预算**（由
///   [`PacingBudget`] 在写侧扣减）——本函数返回的 `gap` 只是「每块名义上该等多久」，
///   真机读数下第一块就会把预算用完，剩余各块连续写，限速交给传输层。`gap` 保留小块语义是
///   为了不把整帧一次性灌进可靠层窗口，而不是为了按码率限速。
///
/// `kbps == 0` 表示关闭（控制器侧永远如此）；小于 [`PACING_MIN_FRAME_BYTES`] 的帧返回 `None`
/// ——它们本身就是交互延迟，加 sleep 只会更慢。
#[expect(
    clippy::cast_precision_loss,
    reason = "帧长与码率都远小于 2^53，转 f64 只用于算时长，不损精度"
)]
fn pacing_plan(len: usize, kbps: u32) -> Option<(usize, Duration)> {
    if kbps == 0 || len < PACING_MIN_FRAME_BYTES {
        return None;
    }
    let chunk = len.min(PACING_CHUNK_BYTES);
    // 每块、整帧在目标码率下的自然串行时间（秒 = 字节 × 8 / (kbps × 1000)）。
    let chunk_natural = Duration::from_secs_f64((chunk as f64 * 8.0) / (f64::from(kbps) * 1000.0));
    let frame_natural = Duration::from_secs_f64((len as f64 * 8.0) / (f64::from(kbps) * 1000.0));
    // 块间等待的次数 = ceil(len / chunk) - 1（最后一块写完后不必等）。
    let gap_count = len.div_ceil(chunk).saturating_sub(1);
    if gap_count == 0 {
        return Some((chunk, Duration::ZERO));
    }
    let gap_count = u32::try_from(gap_count).unwrap_or(u32::MAX);
    let total_cap = frame_natural
        .checked_mul(PACING_MAX_WAIT_FACTOR)
        .unwrap_or(Duration::MAX);
    let sleep = chunk_natural.min(PACING_MAX_GAP).min(total_cap / gap_count);
    Some((chunk, sleep))
}

/// 出站写任务：独占写半边，按**五档优先级**从队列取帧写线。
///
/// 优先级固定为 close → ctrl → audio → screen → file（`select!` 的 `biased`）。close 是收尾
/// `Bye` 专用通道，**不理会取消令牌**、限时尽力写出；其余四档在取消后不再发送。
///
/// 取消语义：普通帧的发送同时等取消令牌（[`send_cancellable`]），取消一旦触发就丢弃后续普通帧、
/// 只等收尾帧——这样「取消能立刻打断被背压卡住的发送」与「收尾 `Bye` 仍能尽力发出」两件事同时成立。
///
/// # 大帧 pacing
///
/// screen 档里**编码后 ≥ [`PACING_MIN_FRAME_BYTES`] 的帧**（典型是 IDR）不整帧 `send`，而是
/// 编码成一段线上字节后**按 [`PACING_CHUNK_BYTES`] 分块写**，块间等待总量受
/// [`PACING_MAX_TOTAL_WAIT`]（20 ms）约束（[`pacing_plan`] / [`PacingBudget`]）。分块只是
/// 「别一次性灌进传输层」，20 ms 预算保证一帧最多多花 20 ms——限速交给传输层，不在应用层
/// 按静态码率重复做。小帧、ctrl、file、close 全部走原路径，行为不变。
#[expect(
    clippy::too_many_lines,
    reason = "五档优先级的取帧/写出/迁移屏障/延迟诊断是一段不可分割的循环，拆开反而要来回传状态"
)]
#[expect(
    clippy::too_many_arguments,
    reason = "写任务需要出站接收端、取消令牌、诊断窗口、IDR 追踪、迁移句柄/事件通道与分片排空句柄全部上下文"
)]
pub(crate) async fn writer_loop(
    mut writer: FramedWrite<tokio::io::WriteHalf<BoxDuplex>, SessionCodec>,
    mut rx: OutboundReceivers,
    cancel: CancellationToken,
    // 诊断：与主循环/编码任务共享的延迟窗口；控制器侧传 `None`（它不写画面帧）。
    latency_window: Option<Arc<std::sync::Mutex<LatencyWindow>>>,
    // IDR 在途/刚写出观测点；控制器侧传 `None`（它不产生 IDR）。被控端在**写完**一帧
    // 关键帧时销账并置「刚写出」时间戳，会话循环据此吸收重复的关键帧请求。
    idr_tracker: Option<Arc<IdrTracker>>,
    // 迁移句柄：写任务据此识别**本方向的屏障帧**（被控端 `PathFrozen` / 控制器 `PathCommit`），
    // 并在它整帧 flush 之后切换写方向。`None` = 本会话不迁移，行为与从前一致。
    mig_handle: Option<MigrateHandle>,
    // 迁移事件通道：写方向切好后通知会话循环（`WriteActivated`）。
    mig_evt_tx: Option<mpsc::UnboundedSender<MigrateEvent>>,
    // 分片帧流排空句柄：屏障帧写到「入队」后先等旧流真正排空，再切写方向（见
    // [`finish_write_barrier`]）。`None` = 没有分片流层（单测裸流）。
    chunk_drain: Option<crate::chunk_stream::ChunkStreamHandle>,
) {
    // 取消后不再写普通帧，只等收尾帧。
    let mut cancelled = false;
    loop {
        tokio::select! {
            // biased：顺序即优先级。close 永远先于任何普通帧。
            biased;
            Some(frame) = rx.close.recv() => {
                // 收尾帧不理会取消令牌（取消正是最常见的结束原因），限时尽力写出。
                let _ = timeout(BYE_TIMEOUT, writer.send(frame)).await;
                break;
            }
            Some(frame) = rx.ctrl.recv(), if !cancelled => {
                // 屏障帧只可能出现在控制车道（`PathFrozen` / `PathCommit` 都归 `Control`）。
                let barrier = mig_handle.as_ref().and_then(|h| h.write_barrier(&frame.message));
                if !write_ordinary(&mut writer, &cancel, frame, &mut cancelled).await {
                    break;
                }
                if !finish_write_barrier(
                    barrier,
                    chunk_drain.as_ref(),
                    mig_handle.as_ref(),
                    mig_evt_tx.as_ref(),
                    &cancel,
                    &mut cancelled,
                )
                .await
                {
                    break;
                }
            }
            Some(mut frame) = rx.audio.recv(), if !cancelled => {
                // 单条 TCP/字节流出站时帧与帧之间不能插队（整帧字节连续），写任务被一个大画面帧
                // 占住时音频队列会积压旧包。积压到 [`AUDIO_STALE_BACKLOG`] 包（≥80 ms）时只写
                // 最新一包、把更旧的丢掉：补写迟到的旧音频只会同时拉长「声音相对画面」的延迟，
                // 播放侧对序号断层有 Opus PLC 抹平。阈值取 4 而不是 1：正常调度抖动偶尔让队列
                // 攒 2–3 包（40–60 ms）时不丢包，仍按序播出；只有写任务真被大帧占住造成的明显
                // 积压才裁剪。
                if rx.audio.len() >= AUDIO_STALE_BACKLOG - 1 {
                    let mut stale_audio = 0_u32;
                    while let Ok(newer) = rx.audio.try_recv() {
                        frame = newer;
                        stale_audio = stale_audio.saturating_add(1);
                    }
                    if stale_audio > 0 {
                        debug!(stale_audio, "音频队列积压：丢弃陈旧包，仅保留最新一包");
                    }
                }
                let barrier = mig_handle.as_ref().and_then(|h| h.write_barrier(&frame.message));
                if !write_ordinary(&mut writer, &cancel, frame, &mut cancelled).await {
                    break;
                }
                if !finish_write_barrier(
                    barrier,
                    chunk_drain.as_ref(),
                    mig_handle.as_ref(),
                    mig_evt_tx.as_ref(),
                    &cancel,
                    &mut cancelled,
                )
                .await
                {
                    break;
                }
            }
            Some(frame) = rx.screen.recv(), if !cancelled => {
                let pacing_kbps = rx.screen_pacing_kbps.load(Ordering::Relaxed);
                // 诊断：`write` 阶段（含大帧 pacing 的分块 sleep）+ 采集完成 → 写任务取走。
                // 关闭时 `meta` 为 `None`，不多做任何工作。
                let trace = latency_window.is_some() && latency::enabled();
                let dequeued_us = if trace { crate::clock::now_us() } else { 0 };
                let meta = if trace { screen_frame_meta(&frame) } else { None };
                // 关键帧标记必须**无条件**取：延迟诊断关闭时 `meta` 是 `None`，但 IDR 销账
                // 与诊断无关（见 [`IdrTracker`]）。
                let wrote_idr = matches!(
                    &frame.message,
                    SessionMessage::VideoPacket { flags, .. } if flags & VIDEO_FLAG_KEYFRAME != 0
                );
                // 屏障帧不会走画面车道，但同款处理保证「任何一次完整 flush 之后」都有切换点
                // （`write_paced` 的激活必须在最后一 chunk flush 之后，本函数返回即满足）。
                let barrier = mig_handle.as_ref().and_then(|h| h.write_barrier(&frame.message));
                if !write_screen(&mut writer, &cancel, frame, &mut cancelled, pacing_kbps).await {
                    break;
                }
                if !finish_write_barrier(
                    barrier,
                    chunk_drain.as_ref(),
                    mig_handle.as_ref(),
                    mig_evt_tx.as_ref(),
                    &cancel,
                    &mut cancelled,
                )
                .await
                {
                    break;
                }
                // 只有**完整写完**才算「刚写出」：pacing 中途被取消的那一帧没有完整上线，
                // 会话也正在收尾，不需要再吸收任何请求。
                if wrote_idr && !cancelled {
                    if let Some(tracker) = &idr_tracker {
                        tracker.on_idr_written(crate::clock::now_us());
                    }
                }
                if let (Some(window), Some((seq, capture_ts_us, bytes, keyframe))) =
                    (latency_window.as_ref(), meta)
                {
                    let done_us = crate::clock::now_us();
                    latency::record(window, Stage::Write, done_us.saturating_sub(dequeued_us));
                    if capture_ts_us != 0 {
                        let send_q_us = dequeued_us.saturating_sub(capture_ts_us);
                        latency::record(window, Stage::SendQueue, send_q_us);
                        // 只有全帧有 `seq`：补丁批不逐帧打日志（一拍可能多条消息），
                        // 但它的 `write`/`send_q` 仍计入每秒汇总。
                        if seq != 0 {
                            let capture_to_write_done_us =
                                done_us.saturating_sub(capture_ts_us);
                            if latency::frame_logs()
                                || capture_to_write_done_us > latency::slow_threshold_us()
                            {
                                info!(
                                    target: "latency",
                                    "controlled_wire seq={} bytes={} idr={} send_q_us={} write_us={} capture_to_write_done_us={}",
                                    seq,
                                    bytes,
                                    keyframe,
                                    send_q_us,
                                    done_us.saturating_sub(dequeued_us),
                                    capture_to_write_done_us
                                );
                            }
                        }
                    }
                }
            }
            Some(frame) = rx.file.recv(), if !cancelled => {
                let barrier = mig_handle.as_ref().and_then(|h| h.write_barrier(&frame.message));
                if !write_ordinary(&mut writer, &cancel, frame, &mut cancelled).await {
                    break;
                }
                if !finish_write_barrier(
                    barrier,
                    chunk_drain.as_ref(),
                    mig_handle.as_ref(),
                    mig_evt_tx.as_ref(),
                    &cancel,
                    &mut cancelled,
                )
                .await
                {
                    break;
                }
            }
            // 所有通道都已关闭（或普通通道在取消后被禁用）：任务收场。
            else => break,
        }
    }
}

/// 在**整帧 flush 成功之后**决定是否把写方向切到新流（迁移的写激活点）。
///
/// # 为什么只能在这里切
///
/// `write_paced` 一帧要多次 `poll_write`；从会话循环（或任何其它任务）切写会把一帧撕到两条
/// 流上，对端按长度前缀恢复帧边界时会直接错位。本函数只在 `send` / `write_paced` **返回成功**
/// 后调用，此时屏障帧的最后一个字节已经 flush。屏障帧（被控端 `PathFrozen`、控制器 `PathCommit`）
/// 是旧流上**本方向**的最后一条字节，因此两端的 AEAD 计数器在新旧流之间严格连续。
///
/// 取消/写失败（`cancelled == true`）时不切：那一帧可能只写了一部分，会话正在收尾。
/// 处理一次「整帧写出」后的迁移屏障：屏障帧先等分片帧流把旧流真正排空，再切写方向。
///
/// 返回 `false` 表示写侧已失败（屏障帧未保证落旧流），`writer_loop` 应结束。
///
/// 为什么需要排空：接入 [`crate::chunk_stream::ChunkStream`] 后 `writer.send` 的 flush 只保证
/// 「已入调度器」，不保证对端已收到。若此时立刻 `activate_write`，屏障帧的剩余 chunk 会
/// 被写到新流上：对端必须先将屏障帧重组交付才会 `activate_read`，却还缺旧流上的 chunk——
/// 死锁。故先 [`ChunkStreamHandle::wait_drained`]（调度器空 + 旧流 flush），再切写。
/// 该等待只在迁移屏障这一帧发生（其余帧不受影响），且仍响应取消令牌。
async fn finish_write_barrier(
    barrier: Option<u32>,
    chunk_drain: Option<&crate::chunk_stream::ChunkStreamHandle>,
    handle: Option<&MigrateHandle>,
    evt_tx: Option<&mpsc::UnboundedSender<MigrateEvent>>,
    cancel: &CancellationToken,
    cancelled: &mut bool,
) -> bool {
    let Some(attempt) = barrier else {
        return true;
    };
    if *cancelled {
        return true;
    }
    if let Some(drain) = chunk_drain {
        let drained = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                *cancelled = true;
                false
            }
            ok = drain.wait_drained() => ok,
        };
        if *cancelled {
            // 取消：不切写方向（与既有取消语义一致，交给收尾帧尽力发送）。
            return true;
        }
        if !drained {
            // 旧流写失败：屏障帧未能完整落旧流，切写会破坏对端读切换；结束写任务交给会话故障路径。
            return false;
        }
    }
    activate_write_after_barrier(Some(attempt), handle, evt_tx, *cancelled);
    true
}

fn activate_write_after_barrier(
    barrier: Option<u32>,
    handle: Option<&MigrateHandle>,
    evt_tx: Option<&mpsc::UnboundedSender<MigrateEvent>>,
    cancelled: bool,
) {
    let (Some(attempt), Some(handle), Some(evt_tx)) = (barrier, handle, evt_tx) else {
        return;
    };
    if cancelled {
        return;
    }
    if handle.activate_write(attempt) {
        let _ = evt_tx.send(MigrateEvent::WriteActivated { attempt });
    }
}

/// 写一条普通帧；返回 `false` 表示写侧出错、写任务应结束。
///
/// 取消触发时把 `cancelled` 置位并返回 `true`（继续循环只为等 close 通道里的 `Bye`）。
async fn write_ordinary(
    writer: &mut FramedWrite<tokio::io::WriteHalf<BoxDuplex>, SessionCodec>,
    cancel: &CancellationToken,
    frame: SessionFrame,
    cancelled: &mut bool,
) -> bool {
    match send_cancellable(writer, cancel, frame).await {
        Ok(()) => true,
        Err(RemoteError::Cancelled) => {
            *cancelled = true;
            true
        }
        Err(err) => {
            debug!(error = %err, "出站写失败，写任务结束");
            false
        }
    }
}

/// 诊断：从一条画面帧里取出 `(seq, capture_ts_us, 字节数, 是否关键帧)`。
///
/// 补丁批没有视频序号（记 `0`），但同样带采集时刻与总字节数——它也要计入每秒汇总。
/// 非画面帧返回 `None`。
fn screen_frame_meta(frame: &SessionFrame) -> Option<(u64, u64, u64, bool)> {
    match &frame.message {
        SessionMessage::VideoPacket {
            seq,
            capture_ts_us,
            data,
            flags,
            ..
        } => Some((
            *seq,
            *capture_ts_us,
            u64::try_from(data.len()).unwrap_or(u64::MAX),
            flags & VIDEO_FLAG_KEYFRAME != 0,
        )),
        SessionMessage::RegionUpdate {
            capture_ts_us,
            rects,
            ..
        } => Some((
            0,
            *capture_ts_us,
            rects.iter().fold(0_u64, |acc, rect| {
                acc.saturating_add(u64::try_from(rect.data.len()).unwrap_or(u64::MAX))
            }),
            false,
        )),
        _ => None,
    }
}

/// 写一条**画面**帧：大帧按 [`pacing_plan`] 分块 pacing，其余与 [`write_ordinary`] 相同。
///
/// 只有 `VideoPacket` 可能达到 [`PACING_MIN_FRAME_BYTES`]（`RegionUpdate` 单条上限 32 KiB、
/// `ScreenConfig` 是几十字节），所以判据用载荷长度即可，不必先编码一遍再判断。
///
/// 返回值语义与 [`write_ordinary`] 一致：`false` = 写侧出错、写任务结束。
async fn write_screen(
    writer: &mut FramedWrite<tokio::io::WriteHalf<BoxDuplex>, SessionCodec>,
    cancel: &CancellationToken,
    frame: SessionFrame,
    cancelled: &mut bool,
    pacing_kbps: u32,
) -> bool {
    let payload_len = match &frame.message {
        SessionMessage::VideoPacket { data, .. } => data.len(),
        _ => 0,
    };
    if PACING_MAX_TOTAL_WAIT.is_zero() {
        // 应用层不再 sleep：限速由传输层（TCP 流控 / 可靠层段级 pacing）负责，分块写只会
        // 把一个完整会话帧拆成多次 `poll_write`，徒增唤醒与状态机开销。
        return write_ordinary(writer, cancel, frame, cancelled).await;
    }
    let Some((chunk, gap)) = pacing_plan(payload_len, pacing_kbps) else {
        return write_ordinary(writer, cancel, frame, cancelled).await;
    };
    // 按值编码（不 clone 帧）：大帧每帧数 MB 级拷贝在这里是纯浪费。
    let bytes = match writer.encoder_mut().encode_frame_owned(frame) {
        Ok(bytes) => bytes,
        Err(err) => {
            // 与 `FramedWrite::send` 的编码失败同义：这条帧永远写不出去，写任务收场。
            debug!(error = %err, "画面帧编码失败，写任务结束");
            return false;
        }
    };
    write_paced(writer, cancel, &bytes, chunk, gap, cancelled).await
}

/// 把一条**已经决定要走分块 pacing**的画面帧按 `chunk` 分块写，块间 `sleep` 受
/// [`PACING_MAX_TOTAL_WAIT`] 约束（可取消）。
///
/// # 为什么要有总等待上限
///
/// 分块的本意只是「别把一整帧 400 KB 一次性灌进传输层」；**真正的限速器是传输层自己**：
/// UDP 打洞路径的用户态可靠层接收窗口是 `MAX_RECV_WINDOW`(1024 段) × 1200 B ≈ **1.2 MB**，
/// 写满即阻塞等 ACK；直连/中继走 TCP，内核同样有流控。所以在应用层再按**静态目标码率**
/// 摊一遍，是**重复限速**。
///
/// 真机代价（`lt3/att1.log`，91 s）：`pacing_plan` 给出 `gap = chunk_natural`
/// （32 KiB / 10 Mbps ≈ 26 ms），一帧 392 KB 的 IDR 是 13 块 × 26 ms ≈ **310 ms**，而同一帧
/// `write_us` 峰值实测正是 **310 ms**（p50 165 ms，平均 213 KB）——也就是说**传输本身只要几十
/// 毫秒，剩下全是 sleep**。IDR 期间 `ctrl` 一次都轮不到（控制器 `input_q` 峰值 287 ms）。
///
/// 上限取 **20 ms**：一次 IDR 最多多花 20 ms（≈ 一个 RTT 的一半），同时仍保留「先写一块再等」
/// 的削峰形状——只是不再为整帧付 300 ms。注意**不能**把另一条完整帧插进分块之间：会话帧是
/// `[4 字节大端长度前缀][bincode]`，接收端按长度前缀恢复帧边界，帧内插字节会让整条流错位
/// （`SessionCodec::encode_frame_owned` 返回的是一条完整帧，不是可分割的裸字节）。
///
/// # 前提：`FramedWrite` 的内部缓冲是空的
///
/// 本函数绕开 `FramedWrite::send` 直接写底层 `WriteHalf`。`send` 成功返回即代表内部
/// 编码缓冲已经 flush 干净（`SinkExt::send` = `start_send` + `poll_flush`），而本函数只由
/// [`writer_loop`] 在一帧接一帧写出时调用，所以进入时缓冲必为空——否则这里写下的字节会插到
/// 上一帧的**内部缓冲之前**，线上顺序被破坏。**不要**在别处调用它。
///
/// 每块写完都 flush 一次底层 writer：TLS 会把小块攒在记录缓冲里，不 flush 就失去了 pacing
/// 的意义（字节仍然迟一步才上线）。
///
/// 取消/IO 失败语义与 [`send_cancellable`] 相同：取消时可能留下**半截帧**，但此时会话正在
/// 收尾（此后最多再尽力发一条 `Bye`），对端会按长度前缀/自校验把这条残帧判为坏帧并断开。
async fn write_paced(
    writer: &mut FramedWrite<tokio::io::WriteHalf<BoxDuplex>, SessionCodec>,
    cancel: &CancellationToken,
    bytes: &[u8],
    chunk: usize,
    gap: Duration,
    cancelled: &mut bool,
) -> bool {
    let chunk = chunk.max(1);
    // 整帧的块间等待预算：预算用完后剩余各块连续写（由传输层自己限速）。
    let mut budget = PacingBudget::new();
    for (index, part) in bytes.chunks(chunk).enumerate() {
        // 第一块立刻写，块间才等：等待代表「上一块占用的链路时间」。
        if index > 0 {
            let pause = budget.take(gap);
            if !pause.is_zero() {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        *cancelled = true;
                        return true;
                    }
                    () = sleep(pause) => {}
                }
            }
        }
        let written = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(RemoteError::Cancelled),
            res = async {
                writer.get_mut().write_all(part).await?;
                writer.get_mut().flush().await
            } => res.map_err(RemoteError::Io),
        };
        match written {
            Ok(()) => {}
            Err(RemoteError::Cancelled) => {
                *cancelled = true;
                return true;
            }
            Err(err) => {
                debug!(error = %err, "分块写失败，写任务结束");
                return false;
            }
        }
    }
    true
}

/// 出站写任务已结束（链路断开）时的会话级错误。
pub(crate) fn link_closed() -> RemoteError {
    RemoteError::Io(std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "出站写任务已结束",
    ))
}

/// 每会话常驻采集线程（`rt-capture`）的句柄。
///
/// 线程独占 [`run_capture`] 的全部阻塞调用（全帧/补丁采集与压缩、光标采样），主循环经标准库
/// 无界通道投递 [`CaptureJob`]——串行语义由主循环保证（只在没有采集在途时投递，正常至多
/// 1 项在途；只有看门狗判定在途丢失后才会在旧线程尚未返回时投下一项，此时旧线程已被
/// [`Self::restart`] 放弃，其过期结果靠 `generation` 丢弃）。
struct CaptureWorker {
    /// 工作投递端；`None` = 线程创建失败（下一拍 `submit` 失败后由主循环 `restart` 重试）。
    tx: Option<std::sync::mpsc::Sender<CaptureJob>>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// 置位后线程跳过排队中的任务并退出（会话收尾用）。
    stop: Arc<AtomicBool>,
    screen: Arc<dyn ScreenSource>,
    reply: mpsc::Sender<CaptureOutcome>,
}

/// 投给 `rt-capture` 的一拍采集工作。
struct CaptureJob {
    display: u32,
    generation: u64,
    request: CaptureRequest,
}

impl CaptureWorker {
    /// 启动会话的采集线程（在线程创建失败时返回一个 `tx = None` 的句柄，下一拍重试）。
    fn spawn(screen: Arc<dyn ScreenSource>, reply: mpsc::Sender<CaptureOutcome>) -> Self {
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
    fn submit(&self, display: u32, generation: u64, request: CaptureRequest) -> bool {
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
    fn restart(&mut self) {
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
    fn shutdown(mut self) {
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
fn capture_worker_loop(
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
enum CaptureRequest {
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
enum CapturePayload {
    /// 全帧原始帧；失败为 `None`。
    Frame(Option<RawFrame>),
    /// 脏矩形补丁（**已在采集任务里压缩好**）；采集失败或「本拍不适合补丁」为 `None`。
    Patches(Option<PatchBatch>),
}

/// 采集任务里**已经完成 zstd 压缩**的一拍补丁。
///
/// 会话循环只据此做尺寸/活跃度判断、带宽预算和入队——压缩本身发生在常驻采集线程
/// `rt-capture`（[`run_capture`]）里，不再阻塞事件循环（旧实现会同步卡住循环 10–40 ms）。
struct PatchBatch {
    /// 目标帧缓冲宽度（编码尺寸）。
    width: u32,
    /// 目标帧缓冲高度（编码尺寸）。
    height: u32,
    /// 本拍变化面积（千分比）。
    changed_permille: u16,
    /// 原始脏矩形数（判断是否超过 [`MAX_REGION_RECTS`]）。
    rect_count: usize,
    /// 本拍没有变化（空补丁；只有保活间隔到点才发送）。
    empty: bool,
    /// 压缩后的 `RegionUpdate` 消息；`None` = 装不进单拍预算（调用方退出补丁模式）。
    messages: Option<Vec<SessionMessage>>,
    /// 压缩后总字节数（`messages` 为 `Some` 时有效）。
    bytes: u64,
}

/// 一次后台采集的结果。
struct CaptureOutcome {
    /// 采集代次（见循环里的 `capture_generation`）：用于丢弃被看门狗判定为丢失的过期结果。
    generation: u64,
    /// 采集产物（全帧或补丁）。
    payload: CapturePayload,
    /// 阻塞采集任务**真正开始**的时刻（本端单调时钟，微秒）。
    ///
    /// 与 `capture_ts_us` 相减得采集本身耗时；与派发时刻相减得阻塞线程池/运行时调度等待
    /// （诊断用，见 [`crate::latency`]）。
    started_us: u64,
    /// 本次采集耗时（微秒；采集失败时也记实际耗时）。**测量**用，不参与控制决策。
    ///
    /// 用微秒而不是毫秒：GPU 采集常在 1 ms 以内，毫秒取整会恒为 0（现场看到的就是这个）。
    capture_us: u64,
    /// 采集**完成**的时刻（本端单调时钟，微秒；[`crate::clock::now_us`]）。
    ///
    /// 它随画面帧一路上线（`VideoPacket` / `RegionUpdate` 的 `capture_ts_us`），控制器据此算
    /// 「采集 → 解码完成」的端到端延迟（D2）。失败时仍填（该帧本来就不会上线，只求代码统一）。
    capture_ts_us: u64,
    /// 本拍采样到的远端光标形状（进程内传递，不上线）。
    ///
    /// `None` = 平台不支持/读取失败；`Some(Hidden)` 表示远端隐藏了光标。即使采集失败也采样，
    /// 光标形状不依赖画面是否成功。
    cursor: Option<CursorShape>,
}

/// 交给编码任务的一帧。
///
/// `display`/`rates`/`force_keyframe`/`force_encode` 由会话循环带上：编码任务据此判断是否
/// 需要**重建**编码器（只有几何变化才重建）、是否强制关键帧（首帧、切显示器、切档位、
/// `RequestKeyframe`、降分辨率）以及是否只需**真正编码一次**（补丁模式的基准/退出帧，P 帧即可）。
/// **码率/帧率不触发重建**——它们在编码任务里在线重配置（见 [`encode_loop`]）。
struct EncodeJob {
    /// 来源显示器编号。
    display: u32,
    /// 当前**生效**编码参数（≤ 档位上限）；P 帧用它。
    rates: EncodeRates,
    /// 关键帧（IDR）该用的目标码率（kbps）：AIMD 值，**不受内容面积上限钳制**
    /// （见 [`RateController::keyframe_bitrate_kbps`]）。
    ///
    /// 关键帧要编码整幅画面，面积上限那套「小改动用小预算」的逻辑会把它压到 1.2 Mbps
    /// （1080p 只剩几 KB），整屏文本直接糊掉；而静态画面没有残差，糊掉的
    /// 参考帧**永远不会自行恢复**。必须把这条与 P 帧的预算分开。
    keyframe_bitrate_kbps: u32,
    /// 本帧必须是 IDR（首帧/切显示器/切档位/`RequestKeyframe`/降分辨率/编码器重建）。
    force_keyframe: bool,
    /// 本帧必须真正编码一次（即使与上一帧相同），但**不要求** IDR。
    /// 补丁模式的基准帧用这个：参考链没断时插 IDR 只是一个带宽尖峰。
    force_encode: bool,
    /// 本帧的采集耗时（微秒），只进统计、不参与控制决策。
    capture_us: u64,
    /// 诊断：采集派发（tick）→ 采集任务真正开始的等待（微秒）；未测量时 `None`。
    /// **只进延迟日志**（见 [`crate::latency`]），不参与控制决策。
    capture_wait_us: Option<u64>,
    /// 本帧采集完成的时刻（本端单调时钟，微秒），原样写进 `VideoPacket.capture_ts_us`。
    capture_ts_us: u64,
    /// 诊断：本帧是「输入注入之后的第一拍采集」时，注入到采集完成的耗时（微秒）；
    /// 否则 `None`。**只进延迟日志**（见 [`crate::latency`]），不参与控制决策。
    input_to_capture_us: Option<u64>,
    /// 诊断：本帧是第一帧变化面积 ≥ [`INPUT_CHANGE_PERMILLE`] 的采集时，
    /// 最近一次输入注入到本帧采集完成的耗时（微秒）；否则 `None`。
    input_to_change_us: Option<u64>,
    /// 原始帧。
    frame: RawFrame,
}

/// 诊断：「输入 → 画面开始变」判据的变化面积门限（千分比）。
///
/// 50‰ 是「用户看得出来画面动了」的量级：悬停高亮、光标附近重绘通常低于它，
/// 点击标签/展开文件夹这种整块重绘远高于它。只用于 [`Stage::InputToChange`] 的采样。
const INPUT_CHANGE_PERMILLE: u16 = 50;

/// 在常驻采集线程 `rt-capture` 里采集一帧（全帧视频或脏矩形补丁）。
///
/// `ScreenSource::capture`（xcap）是 CPU/IO 阻塞调用：1080p 几十毫秒，Wayland 的 xcap portal
/// 路径可能数秒。跑在 async worker 上会饿死同一 worker 上的控制通道读循环与心跳，故整体在
/// [`CaptureWorker`] 的常驻 OS 线程上执行（不再每拍 `spawn_blocking`）。
///
/// 本函数**可能 panic**（平台实现 bug）：调用方 [`capture_worker_loop`] 用 `catch_unwind`
/// 吞掉它、结果永不回传，由会话主循环的看门狗兜底（见 [`CAPTURE_WATCHDOG`]）。
fn run_capture(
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
fn build_patch_batch(display: u32, patches: &CapturedPatches, capture_ts_us: u64) -> PatchBatch {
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

/// 编码任务每秒写给会话循环的**完整快照**（C2/C3/C5 与遥测的唯一来源）。
///
/// `SessionStats::Encode` 只带一部分读数（且是进程内通道）；主循环组装 `HostStats` 还需要
/// 出站队列深度、编码器重建/强制 IDR 次数、编码器平台信息。这些只在编码任务里，故每秒经
/// 这个共享槽交出去一次。**不进线上结构**，只是进程内传递。
#[derive(Debug, Clone, Default)]
struct EncodeSnapshot {
    /// 最近一秒平均单帧编码耗时（毫秒）。
    encode_ms: u32,
    /// 最近一秒平均单帧采集耗时（微秒）。
    capture_us: u32,
    /// 最近一秒实测编码帧率。
    fps: u32,
    /// 当前生效目标码率（kbps）。
    bitrate_kbps: u32,
    /// 最近一秒实测出码速率（kbps）。
    sent_kbps: u32,
    /// 最近一秒因无变化跳过的帧数。
    skipped: u32,
    /// 最近一秒关键帧数。
    keyframes: u32,
    /// 最近一秒关键帧出码码率（kbps）。
    idr_kbps: u32,
    /// 最近一秒关键帧出码字节数。
    idr_bytes: u64,
    /// 最近一秒普通帧出码码率（kbps）。
    p_kbps: u32,
    /// 最近一秒平均变化面积（千分比）。
    changed_permille: u32,
    /// 最近一秒编码器重建次数。
    encoder_rebuilds: u32,
    /// 最近一秒因 `idr` 产出的关键帧数。
    forced_idrs: u32,
    /// 最近一秒因出站队列满而跳过的帧数。
    out_queue_skips: u32,
    /// 采样时刻的出站画面队列深度（帧）。
    out_queue_depth: u32,
    /// 当前编码尺寸（宽, 高）。
    encode_dims: Option<(u32, u32)>,
    /// 当前编码器的平台信息（后端/名称/适配器/零拷贝）。
    encoder_info: EncoderInfo,
    /// 当前编码器是否启用帧内渐进刷新（GDR）：为真时主循环跳过 10 s 周期兜底 IDR。
    intra_refresh_active: bool,
}

/// 编码侧读数累加器：按 [`STATS_INTERVAL`] 汇总一次，经进程内 [`SessionStatsReporter`] 送到 UI。
///
/// **不进热路径的锁**：只在编码任务里累加几个整数，到点发一条无界通道消息（接收端缺席即丢弃）
/// 并往共享槽写一份完整快照（`std::sync::Mutex`，每秒一次）。
struct EncodeStatsWindow {
    /// 本窗口起点。
    start: Instant,
    /// 本窗口编码成功的帧数。
    frames: u32,
    /// 本窗口出码字节数。
    bytes: u64,
    /// 本窗口编码耗时合计（毫秒）。
    encode_ms: u64,
    /// 本窗口采集耗时合计（微秒，与被编码的帧一起计）。
    capture_us: u64,
    /// 本窗口因「无变化」被跳过的帧数（不含背压/去重之外的其它丢弃）。
    skipped: u32,
    /// 本窗口内的**关键帧**数（`VideoPacket.keyframe` 为真）。
    keyframes: u32,
    /// 本窗口内关键帧的出码字节数（用于把「关键帧码率」与「普通帧码率」拆开）。
    idr_bytes: u64,
    /// 本窗口内普通帧的出码字节数。
    p_bytes: u64,
    /// 本窗口内各编码帧的 `changed_permille` 累加（用于算窗口平均变化面积）。
    changed_permille_sum: u64,
    /// 本窗口编码器重建次数（C3）。
    encoder_rebuilds: u32,
    /// 本窗口因 `idr` 真正产出的关键帧数（C3）。
    forced_idrs: u32,
    /// 本窗口因出站队列满而跳过编码的次数（C2 背压）。
    out_queue_skips: u32,
    /// 最近一次采样到的出站队列深度（C2；瞬时量，不是窗口累计）。
    out_queue_depth: u32,
    /// 最近一次采样到的编码尺寸（几何；主循环据此填 `HostStats.encode_width/height`）。
    encode_dims: Option<(u32, u32)>,
    /// 当前编码器是否启用帧内渐进刷新（GDR）。
    intra_refresh_active: bool,
    /// 当前编码器的平台信息（只在创建成功时更新）。
    encoder_info: EncoderInfo,
}

impl EncodeStatsWindow {
    fn new() -> Self {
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
    fn record(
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
    fn record_skip(&mut self) {
        self.skipped = self.skipped.saturating_add(1);
    }

    /// 到点则上报一次并重置窗口。`bitrate_kbps` 是**当前生效的目标码率**（闭环值，非实测出码率）。
    /// 实测出码速率只进 [`EncodeSnapshot`]（编码侧口径）；QoS 的投递率用 [`ScreenSendMeter`]。
    ///
    /// **重置之前**先把完整快照写进共享槽（`snapshot`）：会话主循环在同一拍（心跳 tick）读它组
    /// 装 `HostStats`。两者都在 ~1s 节拍上，读写顺序不影响正确性——最坏只是多显示/少显示一拍。
    fn maybe_report(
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
fn kbps_from_bytes(bytes: u64, elapsed: Duration) -> u32 {
    let millis = u64::try_from(elapsed.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    u32::try_from(bytes.saturating_mul(8) / millis).unwrap_or(u32::MAX)
}

/// 窗口内**实测帧率**（帧/秒）：`帧数差 × 1000 / 窗口毫秒`（与 [`kbps_from_bytes`] 同口径）。
///
/// 这是 QoS 解码占用率用的「实际吞吐」：与设定档上限无关（见 [`crate::qos::Feedback::fps`]）。
fn window_fps(prev_frames: u64, now_frames: u64, elapsed: Duration) -> u32 {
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
const fn codec_to_u8(codec: CodecId) -> u8 {
    match codec {
        CodecId::Vp9 => 0,
        CodecId::H264 => 1,
        CodecId::H265 => 2,
    }
}

/// [`codec_to_u8`] 的逆运算；未知值按兜底 codec（VP9）处理。
const fn codec_from_u8(value: u8) -> CodecId {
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
struct EncodeFallback {
    /// H.265 创建失败时接手的 H.264 工厂。
    ///
    /// 仅当协商选中 H.265 **且**控制器声明 `offer.h264` **且**本端确实注入了 H.264 工厂时才为
    /// `Some`；否则 H.265 失败直接落 VP9。
    h264: Option<Arc<dyn VideoEncoderFactory>>,
    /// 最终兜底的 VP9 工厂（生产恒为内置 [`vp9_encoder_factory`]；测试可注入假的以锁定
    /// 「VP9 创建也失败时不再循环」）。
    vp9: Arc<dyn VideoEncoderFactory>,
    /// VP9 是否已经尝试过（最终一级，只消费一次）。
    vp9_attempted: bool,
    /// 当前 codec（[`codec_to_u8`]）：编码任务写、主循环读。只在**回退**时更新。
    codec_state: Arc<AtomicU8>,
}

impl EncodeFallback {
    /// 给定当前 codec，返回下一级要切换到的 `(codec, 工厂)`；没有可回退的级别时返回 `None`。
    #[allow(
        clippy::should_implement_trait,
        reason = "签名带 current 参数，不是 Iterator::next 的语义"
    )]
    fn next(&mut self, current: CodecId) -> Option<(CodecId, Arc<dyn VideoEncoderFactory>)> {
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
    fn take_vp9(&mut self) -> Option<(CodecId, Arc<dyn VideoEncoderFactory>)> {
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
fn effective_resend_interval(base: Duration, max: Duration, idle: Duration) -> Duration {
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
const DEFERRED_COLLECT_TIMEOUT: Duration = Duration::from_millis(200);
/// `CollectPlan::All` 排空时的最大收集轮数（防御性上限，正常 1–3 轮）。
const DEFERRED_FLUSH_MAX_ROUNDS: usize = 16;
/// `CollectPlan::One` 之后非阻塞补收的最大轮数（把已就绪输出顺手取走，不额外等待）。
const DEFERRED_TOPOFF_MAX_ROUNDS: usize = 4;
/// 编码任务正常退出（任务队列关闭且会话未取消）时，收尾 flush 的总体时限。
const DEFERRED_EXIT_FLUSH_TIMEOUT: Duration = Duration::from_millis(500);

/// 编码任务等待 `rt-encode` 回执的看门狗时限（见 [`encode_loop`]）。
///
/// 正常一帧「提交 → 回执」的耗时远小于它：NVENC/MFT 同步编码典型 5–20 ms（真机 p99 < 30 ms，
/// 驱动偶发慢帧簇也 ≤ 236 ms）；deferred 一次工作最多等一轮 `DEFERRED_COLLECT_TIMEOUT`
/// （200 ms）；创建编码器/在线重配置同样在百毫秒级。而控制器 3 s 无帧就判定冻结并打
/// `RequestKeyframe`、冻结看门狗 10 s 才断会话要求重连：3 s 既给足驱动瞬时阻塞的余量，
/// 又能在会话被判定冻结前截住挂死的编码线程——重启线程后由下一帧带 `create` 重建编码器
/// 并强制 IDR，会话无需重连即可恢复出帧。
const ENCODE_REPLY_TIMEOUT: Duration = Duration::from_secs(3);

/// 解析排障开关的取值：`Some("0")` / `Some("false")`（不分大小写）关闭 deferred 流水，
/// 未设置或其它取值保持启用。
fn deferred_env_value_enabled(value: Option<&str>) -> bool {
    match value {
        Some(value) => value != "0" && !value.eq_ignore_ascii_case("false"),
        None => true,
    }
}

/// 排障开关：`RUST_TUNNEL_DEFERRED_ENCODE=0`（或 `false`）强制关闭 deferred 流水，
/// 让支持两段式的编码器也走同步 [`VideoEncoderApi::encode_frame`]。进程内只读一次。
fn deferred_encode_env_enabled() -> bool {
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
struct FrameMeta {
    display: u32,
    codec: CodecId,
    width: u32,
    height: u32,
    /// 本帧是否触发了几何/配置变化（输出包带 `VIDEO_FLAG_CONFIG`）。
    geometry_changed: bool,
    capture_ts_us: u64,
    capture_us: u64,
    capture_wait_us: Option<u64>,
    input_to_capture_us: Option<u64>,
    input_to_change_us: Option<u64>,
    changed_permille: u16,
    enc_q_us: u64,
    /// 本帧提交时是否要求 IDR（用于 `forced_idrs` 统计与空包时重新保留请求）。
    idr: bool,
    /// 本帧是否带「必须真正编码一次」的请求（补丁基准/退出帧）。
    forced_encode: bool,
    /// 提交（开始编码）的时刻：输出就绪时据此算编码耗时并写延迟窗口。
    submitted_at: Instant,
    /// 已承诺 IDR 的在途守卫：输出真正的非空关键帧交给画面队列时 `handoff`，否则随元数据
    /// 丢弃/空包自动销账。
    idr_in_flight: Option<IdrInFlight>,
}

impl FrameMeta {
    /// 没有输出（空包）时把本帧携带的请求原样留给后续帧（与同步路径空包语义一致）。
    fn rearm_requests(&self, pending_keyframe: &mut bool, pending_encode: &mut bool) {
        *pending_keyframe |= self.idr;
        *pending_encode |= self.forced_encode && !self.idr;
    }
}

/// 输出路径的借用视图：把「编码结果 → `VideoPacket`」这一段共享状态打包，同步与 deferred
/// 两条路径共用同一份实现，保证序号、统计、出码扣账、基准帧信号与延迟日志口径一致。
struct EmitState<'a> {
    out: &'a mpsc::Sender<SessionFrame>,
    cancel: &'a CancellationToken,
    window: &'a mut EncodeStatsWindow,
    seq: &'a mut u64,
    last_keyframe_us: &'a Arc<AtomicU64>,
    encode_budget: &'a Arc<EncodeBudget>,
    send_meter: &'a Arc<ScreenSendMeter>,
    base_frame_sent: &'a Arc<AtomicBool>,
    latency_window: &'a Arc<std::sync::Mutex<LatencyWindow>>,
    pending_keyframe: &'a mut bool,
    pending_encode: &'a mut bool,
}

impl EmitState<'_> {
    /// 处理一帧配好元数据的输出：空包保留请求不发送；非空包按元数据构造 `VideoPacket`。
    ///
    /// 返回 `false` = 会话收尾（取消或写任务已退出），调用方应结束编码任务。
    async fn handle(&mut self, mut meta: FrameMeta, packet: EncodedVideo) -> bool {
        let encode_elapsed = meta.submitted_at.elapsed();
        let encode_ms = u64::try_from(encode_elapsed.as_millis()).unwrap_or(u64::MAX);
        let encode_micros = u64::try_from(encode_elapsed.as_micros()).unwrap_or(u64::MAX);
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
enum CollectPlan {
    /// 只提交，不主动等待输出（流水首帧：留给下一帧的提交与它重叠）。
    None,
    /// 取回更早提交的最老一帧（若有），再非阻塞补收已就绪的输出。
    One,
    /// 排空全部已提交输出（收尾 / 尾帧 / 重建与重配置前）。
    All,
}

/// deferred 排空/收尾一步的结果。
enum FlushOutcome {
    /// 已排空（或本来就没有挂起帧）。
    Drained,
    /// 会话收尾（取消或写任务已退出）：调用方应结束编码任务。
    Stop,
    /// 编码线程报错/无响应/模式不符：编码器已被丢弃，挂起帧输出丢失（请求已保留）。
    Failed,
}

/// 把所有挂起帧元数据当作「没有输出」销账：只保留它们的关键帧/强制编码请求。
fn abandon_pending_metas(
    pending_metas: &mut VecDeque<FrameMeta>,
    pending_keyframe: &mut bool,
    pending_encode: &mut bool,
) {
    for meta in pending_metas.drain(..) {
        meta.rearm_requests(pending_keyframe, pending_encode);
    }
}

/// 等待 `rt-encode` 回执的结果（见 [`wait_encode_reply`]）。
enum EncodeWait {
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
async fn wait_encode_reply(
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
async fn flush_deferred(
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
        if !emit.handle(meta, packet).await {
            return FlushOutcome::Stop;
        }
    }
    // 排空超时仍有挂起帧时保留在队列里：后续收集还能配对；需要丢弃编码器的调用方
    // 自己调用 `abandon_pending_metas`。
    FlushOutcome::Drained
}

/// 把码率/帧率在线重配置到 `rates`（与编码器当前值不同才调用 `set_bitrate`/`set_fps`）。
fn apply_online_rates(enc: &mut dyn VideoEncoderApi, rates: &EncodeRates) -> RemoteResult<()> {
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
/// 编码任务经标准库通道投递 [`EncodeWork`]，每项工作自带一个 oneshot 回执。看门狗判定某次
/// 回执超时（线程挂死在驱动调用里，见 [`ENCODE_REPLY_TIMEOUT`]）时调用 [`Self::restart`]：
/// 旧线程受控分离（阻塞调用返回后回执无接收者/通道已关闭即自行退出），换一条新线程继续
/// 下一项工作；旧线程的迟到回执随旧 oneshot 一起作废，绝不可能送进新循环。
struct EncodeWorker {
    /// 工作投递端；`None` = 线程缺失（创建失败，或重启前的占位）。
    tx: Option<std::sync::mpsc::Sender<EncodeWork>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl EncodeWorker {
    /// 启动会话的编码线程（创建失败时返回 `tx = None` 的句柄，由调用方结束编码任务）。
    fn spawn() -> Self {
        let mut worker = Self {
            tx: None,
            handle: None,
        };
        if !worker.restart() {
            warn!("编码线程创建失败，编码任务退出");
        }
        worker
    }

    /// 是否有一条可投递工作的编码线程。
    fn is_alive(&self) -> bool {
        self.tx.is_some()
    }

    /// 投递一项编码工作。返回 `false` = 线程缺失或通道已断开（调用方应结束编码任务）。
    fn send(&self, work: EncodeWork) -> bool {
        self.tx.as_ref().is_some_and(|tx| tx.send(work).is_ok())
    }

    /// 放弃当前线程（受控分离）并换一条新线程；线程创建失败返回 `false`。
    ///
    /// 用于看门狗判定回执超时（线程可能挂死在驱动调用里）或通道已断开。先关旧通道
    /// （`tx = None`）：旧线程完成当前阻塞调用后因回执无接收者/通道关闭自行退出；即使它
    /// 侥幸回传，也送不到新循环（新循环的每项工作都有自己的 oneshot）。
    fn restart(&mut self) -> bool {
        self.tx = None;
        if let Some(handle) = self.handle.take() {
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        let (tx, rx) = std::sync::mpsc::channel::<EncodeWork>();
        match std::thread::Builder::new()
            .name("rt-encode".into())
            .spawn(move || encode_worker(&rx))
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
    fn shutdown(mut self) {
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
struct EncodeWork {
    /// `Some` = 先丢弃旧编码器并按此规格重建（首建、几何变化、GPU 采集升级、编码出错之后）。
    create: Option<EncodeCreate>,
    /// 本帧生效的编码参数（码率/帧率变化在此走在线重配置，不重建）。`frame == None` 时不使用。
    rates: EncodeRates,
    /// 原始帧（CPU 的 RGBA 或 GPU 纹理句柄）；随结果原样送回，供去重基准更新。
    /// `None` = 仅收集/排空已有输出，不提交新帧（deferred 的收尾 flush / 重建前排空）。
    frame: Option<RawFrame>,
    /// 本帧必须产出 IDR。
    idr: bool,
    /// deferred 模式下本次工作要收集多少输出；同步模式忽略。
    collect: CollectPlan,
    /// 回传结果的 oneshot（每帧一个；编码任务同一时刻只等待一个）。
    reply: tokio::sync::oneshot::Sender<EncodeReply>,
}

/// [`EncodeWork`] 里的编码器创建/重建规格。
struct EncodeCreate {
    factory: Arc<dyn VideoEncoderFactory>,
    width: u32,
    height: u32,
    bitrate_kbps: u32,
    fps: u8,
}

/// `rt-encode` 对一次 [`EncodeWork`] 的回执。
struct EncodeReply {
    /// 请求了创建时的结果：`Ok(EncoderInfo)` 或创建失败的错误；未请求创建时为 `None`。
    created: Option<RemoteResult<EncoderInfo>>,
    /// 本次取到的输出（按提交顺序）。同步模式至多 1 个（本帧结果）；deferred 模式可为 0..N 个。
    outputs: Vec<EncodedVideo>,
    /// 编码器（处理本次工作后）是否处于 deferred 流水模式；编码器不存在/创建失败时为 `false`。
    deferred: bool,
    /// 同步编码/重配置错误，或 deferred 提交/收集错误；无错误为 `None`。
    error: Option<RemoteError>,
    /// 当前编码器是否启用帧内渐进刷新（GDR；见 `VideoEncoderApi::intra_refresh_active`）。
    /// 无编码器时为 `false`。
    intra_refresh: bool,
    /// 原样送回原始帧（未随工作项提交帧时为 `None`）。
    frame: Option<RawFrame>,
}

/// 常驻编码线程 `rt-encode` 的主体：独占编码器实例，逐项执行 [`EncodeWork`]。
///
/// 编码器创建与编码都是阻塞调用（NVENC/MFT/libvpx），全在这里执行；线程内**不做**任何时间
/// 决策（去重、保活退避、背压、在线重配置判定都在 tokio 侧的 [`encode_loop`]），故 `start_paused`
/// 虚拟时钟下语义不变。
///
/// deferred 模式（编码器 `supports_deferred_output() == true`）在**创建时**确定、随实例生命
/// 周期固定：一次工作里先提交新帧、再取回上一帧的输出（或按 `collect` 排空）。运行期编码器
/// 内部粘性回退同步时，两段式协议仍按原样工作（只是没有帧间重叠），不丢帧、不错序。
///
/// 平台编码器可能 panic：用 `catch_unwind` 捕获并转成 [`RemoteError::Platform`]，同时丢弃
/// 编码器（内部状态不可信）——线程本身存活，下一帧按重建路径处理。
fn encode_worker(rx: &std::sync::mpsc::Receiver<EncodeWork>) {
    let mut encoder: Option<Box<dyn VideoEncoderApi>> = None;
    let mut deferred = false;
    let mut intra_refresh = false;
    while let Ok(work) = rx.recv() {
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
            let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                spec.factory
                    .create(spec.width, spec.height, spec.bitrate_kbps, spec.fps)
            }));
            match attempt {
                Ok(Ok(enc)) => {
                    created = Some(Ok(enc.info()));
                    deferred = deferred_encode_env_enabled() && enc.supports_deferred_output();
                    intra_refresh = enc.intra_refresh_active();
                    encoder = Some(enc);
                }
                Ok(Err(err)) => created = Some(Err(err)),
                Err(_) => {
                    created = Some(Err(RemoteError::Platform("编码器创建 panic".to_owned())));
                }
            }
        }
        let mut outputs = Vec::new();
        let mut error = None;
        if let Some(enc) = encoder.as_mut() {
            let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                encode_worker_item(enc.as_mut(), deferred, &rates, frame.as_ref(), idr, collect)
            }));
            match attempt {
                Ok(Ok(collected)) => outputs = collected,
                Ok(Err(err)) => {
                    // 编码/在线重配置/提交/收集失败：编码器内部状态不可信，就地释放；编排侧
                    // 看到错误后会把 `encoder_live` 置 false，下一帧带 `create` 重建。
                    error = Some(err);
                    encoder = None;
                    deferred = false;
                    intra_refresh = false;
                }
                Err(_) => {
                    error = Some(RemoteError::Platform("画面编码 panic".to_owned()));
                    encoder = None;
                    deferred = false;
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
            })
            .is_err()
        {
            // 编排侧已退出（取消/任务被中止）：丢弃结果并结束线程。
            break;
        }
    }
}

/// 在 `rt-encode` 线程上执行一次工作的编码/提交/收集部分（同步或 deferred）。
fn encode_worker_item(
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
            if had_pending {
                match enc.deferred_collect(DEFERRED_COLLECT_TIMEOUT)? {
                    DeferredCollect::Ready(packet) => outputs.push(packet),
                    DeferredCollect::Pending => {}
                }
            }
            // 非阻塞补收：同步产出的输出（引擎同步回退 / 缩放直通）或已完成的在飞帧
            // 可以在本轮一并取走，不额外等待。
            for _ in 0..DEFERRED_TOPOFF_MAX_ROUNDS {
                match enc.deferred_collect(Duration::ZERO)? {
                    DeferredCollect::Ready(packet) => outputs.push(packet),
                    DeferredCollect::Pending => break,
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
async fn encode_loop(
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
    let mut worker = EncodeWorker::spawn();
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

    'encode: while let Some(job) = rx.recv().await {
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
            match flush_deferred(
                &mut worker,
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
                match flush_deferred(
                    &mut worker,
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
        if out.capacity() == 0 {
            pending_keyframe |= idr;
            pending_encode |= force_encode && !idr;
            window.out_queue_skips = window.out_queue_skips.saturating_add(1);
            debug!("出站队列已满，跳过本轮编码（编码前丢帧，不破坏参考链）");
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
            match flush_deferred(
                &mut worker,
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
            idr_in_flight: None,
        };
        // deferred 流水：有更早的挂起帧才在本轮等它输出；没有（首帧）则只提交，留给下一帧
        // 的提交与它重叠。
        let collect = if deferred_active && !pending_metas.is_empty() {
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
        } = reply;
        deferred_active = deferred;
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
                if !emit.handle(collected, packet).await {
                    break 'encode;
                }
            }
        } else {
            // 同步路径（既有行为完全不变）：`outputs` 至多一帧（本帧的编码结果）。
            let Some(packet) = outputs.into_iter().next() else {
                warn!("编码线程未返回编码结果，重建编码器");
                encoder_live = false;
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
            if !emit.handle(meta, packet).await {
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
            flush_deferred(
                &mut worker,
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
fn reconfig_and_encode(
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
async fn send_video(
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

/// 可取消的发送（由出站写任务 [`writer_loop`] 使用）。
///
/// 对端停读（中继停走、TCP 零窗口）会把写缓冲填满，`writer.send` 随即永久挂起。写任务必须能
/// 被取消信号打断，否则用户点「中断」后写任务会一直挂到 TCP 超时，会话收尾被永久拖住。故每次
/// 发送都同时等取消令牌，取消优先（`biased`）。
///
/// 发送被中途取消是安全的：会话正要结束，半截帧不会被对端当成完整帧（长度前缀 + bincode
/// 自校验），且此后不会再发新帧（写任务转入「只等收尾帧」）。
///
/// # Errors
/// 取消令牌触发时返回 [`RemoteError::Cancelled`]；发送失败时透传底层 IO 错误。
pub(crate) async fn send_cancellable(
    writer: &mut FramedWrite<tokio::io::WriteHalf<BoxDuplex>, SessionCodec>,
    cancel: &CancellationToken,
    frame: SessionFrame,
) -> RemoteResult<()> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(RemoteError::Cancelled),
        res = writer.send(frame) => res.map_err(RemoteError::Io),
    }
}

/// 把 [`TransferHub::abort_all`] 返回的 `FileError` 依次投进出站队列。
///
/// **必须回发**：发送方读文件失败后不会再有任何 chunk 流动，对端既等不到 `FileDone` 也等不到
/// 错误，会一直挂在半途（UI 停在 99%）。`FileError` 属 file 类，按分类只会暂存、不阻塞主循环。
async fn send_file_errors(
    queues: &mut OutboundQueues,
    cancel: &CancellationToken,
    msgs: Vec<SessionMessage>,
) -> RemoteResult<()> {
    for msg in msgs {
        queues
            .dispatch_frame(cancel, SessionFrame::file(msg))
            .await?;
    }
    Ok(())
}

/// 在阻塞线程上跑一次平台调用，但**对取消敏感**。
///
/// 与 [`send_cancellable`] 同一个道理：`select!` 的 handler 里直接 `spawn_blocking(..).await`
/// 会让循环看不见取消信号——`Clipboard::get`/`set` 在 X11 下别的进程持有 selection 时可长时间
/// 阻塞，用户点「中断」后循环照样卡在这里，`Bye` 与 `on_closed` 一并推迟到阻塞调用返回。
///
/// 丢弃 `JoinHandle` 不会终止那个阻塞任务，但它会自行跑完（只是没人等它），不再拖住会话循环。
///
/// # Errors
/// 取消令牌触发时返回 [`RemoteError::Cancelled`]；阻塞任务 panic（`JoinError`）时返回
/// [`RemoteError::Platform`]。闭包自身的错误包在内层 `Result` 里由调用方解释。
async fn blocking_or_cancel<T, F>(cancel: &CancellationToken, f: F) -> RemoteResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(RemoteError::Cancelled),
        res = tokio::task::spawn_blocking(f) => {
            res.map_err(|err| RemoteError::Platform(format!("阻塞任务失败：{err}")))
        }
    }
}

/// 明文回一条拒绝的 `HelloAck`。
async fn reject_handshake<W>(writer: &mut FramedWrite<W, SessionCodec>, reason: &str)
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

/// 一个用于测试/兜底的采集源：无显示器。
#[derive(Debug, Default)]
pub struct EmptyScreenSource;

impl ScreenSource for EmptyScreenSource {
    fn displays(&self) -> Vec<crate::screen::DisplayInfo> {
        Vec::new()
    }

    fn capture(&self, _display: u32) -> RemoteResult<RawFrame> {
        Err(RemoteError::Platform("无可用显示器".to_owned()))
    }
}

/// 一个什么都不做的输入注入目标。
#[derive(Debug, Default)]
pub struct NullInputSink;

impl InputSink for NullInputSink {
    fn mouse_move(&self, _x: i32, _y: i32, _display: u32) -> RemoteResult<()> {
        Ok(())
    }
    fn mouse_button(
        &self,
        _button: crate::screen::MouseButton,
        _pressed: bool,
    ) -> RemoteResult<()> {
        Ok(())
    }
    fn wheel(&self, _dx: i32, _dy: i32) -> RemoteResult<()> {
        Ok(())
    }
    fn key(&self, _event: crate::screen::KeyEvent) -> RemoteResult<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{PendingSession, PendingSessions};
    use crate::crypto::{derive_session_keys, Cipher};
    use crate::error::RemoteResult;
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
    use std::pin::Pin;
    use std::sync::atomic::{AtomicU16, AtomicU32, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::task::{Context, Poll};
    use std::time::{Duration, Instant};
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
            native_resolution: false,
            capture_watchdog,
            unchanged_resend: UNCHANGED_RESEND_INTERVAL,
            stats: SessionStatsReporter::noop(),
            h264_encoder_factory: None,
            h265_encoder_factory: None,
            prefer_h265: true,
            prefer_444: false,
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

    /// 普通（4:2:0）协商矩阵：H.265 优先（受 `prefer_h265` 与本端能力约束），其次 H.264，最后 VP9。
    ///
    /// `offer` 是 `(h264, vp9, h265, h265_444)`；这里没有 4:4:4 能力/偏好（`prefer_444=false`）。
    #[test]
    fn choose_codec_prefers_h265_then_h264_then_vp9() {
        // 全支持 + 偏好 H.265 + 本端有 H.265 编码器 → H.265。
        assert_eq!(
            choose_codec(
                Some((true, true, true, false)),
                true,
                true,
                false,
                true,
                false
            ),
            CodecChoice::plain(CodecId::H265)
        );
        // 本端没有 H.265 编码器 → 退回 H.264（H.264 编码器与对端声明都在）。
        assert_eq!(
            choose_codec(
                Some((true, true, true, false)),
                true,
                false,
                false,
                true,
                false
            ),
            CodecChoice::plain(CodecId::H264)
        );
        // 对端没声明 H.265 → H.264。
        assert_eq!(
            choose_codec(
                Some((true, true, false, false)),
                true,
                true,
                false,
                true,
                false
            ),
            CodecChoice::plain(CodecId::H264)
        );
        // 偏好关闭（即便双方都有 H.265）→ H.264。
        assert_eq!(
            choose_codec(
                Some((true, true, true, false)),
                true,
                true,
                false,
                false,
                false
            ),
            CodecChoice::plain(CodecId::H264)
        );
        // 只有 H.265 能力、偏好关闭、本端无 H.264 编码器 → VP9。
        assert_eq!(
            choose_codec(
                Some((false, true, true, false)),
                false,
                true,
                false,
                false,
                false
            ),
            CodecChoice::plain(CodecId::Vp9)
        );
        // 只有 H.265 编码器、对端只声明 H.265，但偏好关闭 → VP9（不降级选 H.264）。
        assert_eq!(
            choose_codec(
                Some((true, true, true, false)),
                false,
                true,
                false,
                false,
                false
            ),
            CodecChoice::plain(CodecId::Vp9)
        );
        // 本端没有 H.264 编码器：即便对端支持也不能选 H.264。
        assert_eq!(
            choose_codec(
                Some((true, true, false, false)),
                false,
                false,
                false,
                true,
                false
            ),
            CodecChoice::plain(CodecId::Vp9)
        );
        // 对端不支持 H.264：本端有编码器也不选。
        assert_eq!(
            choose_codec(
                Some((false, true, false, false)),
                true,
                false,
                false,
                true,
                false
            ),
            CodecChoice::plain(CodecId::Vp9)
        );
        // 超时/关闭（None）一律回退 VP9。
        assert_eq!(
            choose_codec(None, true, true, true, true, false),
            CodecChoice::plain(CodecId::Vp9)
        );
        assert_eq!(
            choose_codec(None, false, false, false, false, false),
            CodecChoice::plain(CodecId::Vp9)
        );
    }

    /// 4:4:4 优先：有 HEVC 4:4:4 硬件能力时优先它，否则维持原规则（VP9 软件 4:4:4）。
    #[test]
    fn choose_codec_prefer_444_prefers_h265_444_then_vp9() {
        let h265_444 = CodecChoice {
            codec: CodecId::H265,
            h265_444: true,
        };
        // 双方都有 HEVC 4:4:4（控制器声明 + 本端有 4:4:4 编码器）且偏好 H.265：
        // 选 H.265 4:4:4，压过软件 VP9 与 4:2:0 H.264/H.265。
        assert_eq!(
            choose_codec(Some((true, true, true, true)), true, true, true, true, true),
            h265_444
        );
        // 控制器不提供 VP9：仍选 H.265 4:4:4。
        assert_eq!(
            choose_codec(
                Some((true, false, true, true)),
                true,
                true,
                true,
                true,
                true
            ),
            h265_444
        );
        // 控制器声明 4:4:4，但本端没有 4:4:4 编码器 → 保持原行为选 VP9（软件 4:4:4 兜底）。
        assert_eq!(
            choose_codec(
                Some((true, true, true, true)),
                true,
                true,
                false,
                true,
                true
            ),
            CodecChoice::plain(CodecId::Vp9)
        );
        // 本端偏好关闭 H.265（`prefer_h265=false`）：不选 HEVC 4:4:4，回 VP9。
        assert_eq!(
            choose_codec(
                Some((true, true, true, true)),
                true,
                true,
                true,
                false,
                true
            ),
            CodecChoice::plain(CodecId::Vp9)
        );
        // 控制器没声明 4:4:4 能力：`prefer_444` 仍按原规则选 VP9（文字优先）。
        assert_eq!(
            choose_codec(
                Some((true, true, true, false)),
                true,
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
                Some((true, true, false, false)),
                true,
                false,
                false,
                true,
                true
            ),
            CodecChoice::plain(CodecId::Vp9)
        );
        // 控制器不提供 VP9 且没声明 H.265：`prefer_444` 按原规则回落 H.264——
        // 4:4:4 是偏好不是硬要求，不能把会话逼死。
        assert_eq!(
            choose_codec(
                Some((true, false, false, false)),
                true,
                true,
                false,
                true,
                true
            ),
            CodecChoice::plain(CodecId::H264)
        );
        // 控制器不提供 VP9 且本端只有 H.265 编码器、偏好 H.265 → H.265（4:2:0）。
        assert_eq!(
            choose_codec(
                Some((false, false, true, false)),
                false,
                true,
                false,
                true,
                true
            ),
            CodecChoice::plain(CodecId::H265)
        );
        // 关闭 4:4:4（`prefer_444 = false`）同一 offer 回到普通 H.265（4:2:0），行为与原来完全一致。
        assert_eq!(
            choose_codec(
                Some((true, true, true, true)),
                true,
                true,
                true,
                true,
                false
            ),
            CodecChoice::plain(CodecId::H265)
        );
        // 超时/关闭同样回退 VP9（默认 codec）。
        assert_eq!(
            choose_codec(None, true, true, true, true, true),
            CodecChoice::plain(CodecId::Vp9)
        );
    }

    /// 旧用例（保留其语义）：H.264 需要「本端有编码器」且「控制器声明支持」。
    #[test]
    fn choose_codec_requires_both_sides_to_support_h264() {
        // 对端不支持 H.265 + 本端只有 H.264 → H.264。
        assert_eq!(
            choose_codec(
                Some((true, true, false, false)),
                true,
                false,
                false,
                true,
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
        assert!(display_signature(&[]).is_empty());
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
            } => {
                assert!(
                    h264 && vp9 && !h265 && !h265_444,
                    "应原样带回控制器的能力声明"
                );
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
    #[tokio::test(start_paused = true)]
    async fn idle_backoff_lengthens_keepalive_and_change_or_input_wakes_it() {
        async fn expect_frame(
            out_rx: &mut mpsc::Receiver<SessionFrame>,
            keyframe: bool,
            why: &str,
        ) {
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
        let messages =
            build_region_updates(&mut compressor, 3, &patches, 7_000).expect("应在预算内");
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
                    SessionMessage::VideoPacket { flags, .. }
                        if flags & VIDEO_FLAG_KEYFRAME != 0 =>
                    {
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
                    if let SessionMessage::VideoPacket { .. } = next_message(&mut peer_reader).await
                    {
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
                recent.iter().any(|&(bitrate, fps, _)| (bitrate, fps)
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

        fn read_packet(
            &self,
            stop: &AtomicBool,
        ) -> RemoteResult<Option<crate::audio::EncodedAudio>> {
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

    /// 记录创建/编码调用线程的假编码器工厂（`kind`：`"create"` / `"encode"`）。
    #[derive(Debug)]
    struct ProbeEncoderFactory {
        log: Arc<Mutex<Vec<(std::thread::ThreadId, Option<String>, &'static str)>>>,
    }

    /// 与 [`ProbeEncoderFactory`] 配套的假编码器。
    struct ProbeEncoder {
        log: Arc<Mutex<Vec<(std::thread::ThreadId, Option<String>, &'static str)>>>,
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
            let mut log = self.log.lock().expect("锁未中毒");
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
            let mut log = self.log.lock().expect("锁未中毒");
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
    }

    impl DeferredMockFactory {
        fn new() -> (Arc<Self>, Arc<Mutex<DeferredMockState>>) {
            let shared = Arc::new(Mutex::new(DeferredMockState::default()));
            (
                Arc::new(Self {
                    shared: Arc::clone(&shared),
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
                state.events.push(format!(
                    "submit:{}:{force_keyframe}",
                    data.iter().map(|b| format!("{b:02x}")).collect::<String>()
                ));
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
    async fn next_packet(
        out_rx: &mut mpsc::Receiver<SessionFrame>,
    ) -> (u8, u32, u32, u64, Vec<u8>) {
        loop {
            match next_frame(out_rx).await {
                SessionMessage::VideoPacket {
                    flags,
                    width,
                    height,
                    capture_ts_us,
                    data,
                    ..
                } => return (flags, width, height, capture_ts_us, data),
                _ => {}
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
        let st = state.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(st.submitted.len(), 1, "去重跳过的帧不得提交编码");
        drop(st);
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
}
