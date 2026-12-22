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
//! - **ctrl**（深度 [`crate::outbound::CTRL_QUEUE`]）：心跳/输入/QoS/剪贴板/文件协议小消息，可取消地等、绝不丢；
//! - **audio**（深度 [`crate::outbound::AUDIO_QUEUE`]）：`AudioPacket`，只 `try_send`，满则丢最新包（播放侧 PLC
//!   抹平）。排在画面之前，因为音频对时延更敏感，而 96 kbps 的体量不可能饿死画面；
//! - **screen**（深度 [`crate::outbound::SCREEN_QUEUE`]）：`VideoPacket`/`RegionUpdate`/`ScreenConfig`，可取消地等、
//!   绝不丢（时域参考链不能断）；
//! - **file**（深度 [`crate::outbound::FILE_QUEUE`]）：只有 `FileChunk` 及其收尾（`FileDone`/`FileError`）。主循环
//!   **只在有容量时**用 `try_send` 投递，满了就留在 `file_staging` 下一拍重试——文件分块的生产
//!   因此**永不阻塞主循环**（否则采集会停拍、输入/心跳会停摆）。
//!
//! 分类由纯函数 [`crate::outbound::outbound_class`] 决定，新增 `SessionMessage` 变体时编译器会强制在这里归类。
//!
//! **大帧 pacing 只削峰、不重复限速**：真实限速是传输层（UDP 可靠层接收窗口 ≈1.2 MB、TCP
//! 内核流控），应用层按静态码率摊开只会加延迟。所以块间等待的总量被
//! [`crate::outbound::PACING_MAX_TOTAL_WAIT`]（20 ms）封住：一帧 392 KB 的 IDR 不再付 310 ms 的 sleep，IDR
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
//!   [`crate::outbound::SCREEN_QUEUE`] 两深，刚进补丁模式时排在前面的基准 IDR 往往还没写完（真机上一帧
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

mod audio;
mod capture;
mod encode;
mod handshake;
mod patch;
mod rate;

use crate::audio::{AudioSource, AudioState};
use crate::auth::{ack_mac, PendingSessions};
use crate::bw::{BandwidthEstimate, TrendState};
use crate::codec::{vp9_encoder_factory, DeferredCollect, VideoEncoderApi, VideoEncoderFactory};
use crate::crypto::{derive_session_keys, Cipher, EphemeralKeyPair};
use crate::error::{RemoteError, RemoteResult};
use crate::latency::{self, LatencyWindow, Side, Stage};
use crate::migrate::{
    apply_migration_actions, recv_migrate_event, tick_migrate, MigratableDuplex, MigrateEvent,
    MigrateMachine, MigrateRuntime,
};
use crate::outbound::{
    link_closed, send_file_errors, writer_loop, EncodeBudget, IdrTracker, OutboundQueues,
    BYE_TIMEOUT,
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
use crate::transport::BoxDuplex;
use crate::video::{encode_dimensions, EncodedVideo, MAX_ENCODE_WIDTH, NATIVE_MAX_ENCODE_WIDTH};
use futures_util::{SinkExt as _, StreamExt as _};
use rust_tunnel_common::protocol::RemoteMode;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::{interval_at, sleep, timeout, Instant, MissedTickBehavior};
use tokio_util::codec::{FramedRead, FramedWrite};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

#[allow(
    clippy::wildcard_imports,
    reason = "子模块按职责拆分后在此统一重导出，主循环与 tests 继续沿用拆分前的名称路径"
)]
use audio::*;
#[allow(
    clippy::wildcard_imports,
    reason = "同上：子模块统一重导出供主循环与 tests 使用"
)]
use capture::*;
#[allow(
    clippy::wildcard_imports,
    reason = "同上：子模块统一重导出供主循环与 tests 使用"
)]
use encode::*;
#[allow(
    clippy::wildcard_imports,
    reason = "同上：子模块统一重导出供主循环与 tests 使用"
)]
use handshake::*;
#[allow(
    clippy::wildcard_imports,
    reason = "同上：子模块统一重导出供主循环与 tests 使用"
)]
use patch::*;
#[allow(
    clippy::wildcard_imports,
    reason = "同上：子模块统一重导出供主循环与 tests 使用"
)]
use rate::*;

/// 是否启用远程控制画面的网络流量限制。
///
/// **已启用**：QoS 闭环（AIMD + 延迟梯度估计）按控制器反馈下调/回升码率与帧率（解码
/// 饱和时降分辨率）；内容面积上限仅对 VP9 生效（H.264/H.265 是峰值受限 VBR，见
/// [`RateController::set_content_caps_enabled`]）；大帧分块 pacing 与出码链路预算令牌桶
/// 按生效码率动态收紧，避免大帧在慢上行上堆出秒级排队。起步用 `start_capacity_probe`
/// 按 [`crate::qos::STARTUP_PROBE_KBPS`] 保守探路，健康反馈再逐秒爬回档位上限。
const NETWORK_LIMITS_ENABLED: bool = true;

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
    /// 是否**允许对端请求原生分辨率**（4K）编码（默认 `false`）。
    ///
    /// 被控端只保留「允许/上限」：是否真的要 4K 由**控制端**经 `SetQuality` 显式选
    /// [`QualityPreset::Native`] 档决定（切档时 `config.allow_native_resolution && 档位 == Native`
    /// 才放宽）；本开关关闭时即使控制端选了原生档也按 [`MAX_ENCODE_WIDTH`]（1920）封顶。仅硬件 H.264/H.265 生效：允许且控制端选了原生档时，
    /// 编码宽度上限从 [`MAX_ENCODE_WIDTH`]（1920）放宽到 [`NATIVE_MAX_ENCODE_WIDTH`]（3840），
    /// 档位码率经 [`crate::screen::native_bitrate_ceiling`] 按显示器面积放大（封顶 60 Mbps）；
    /// VP9 路径不受影响。这一项只在**会话开始**时读入配置快照，运行中改管理器开关只影响下一次会话。
    pub allow_native_resolution: bool,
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
    /// `None` = 本端没有 H.265 编码器，协商时不会选 H.265。是否选它由**控制端**的请求决定
    /// （`CodecOffer.h265 == true`），被控端只提供能力；要选 HEVC 4:4:4 还要求控制端声明
    /// `h265_444`、本端允许 [`Self::allow_444`] 且本工厂支持 4:4:4。
    pub h265_encoder_factory: Option<Arc<dyn VideoEncoderFactory>>,
    /// 是否**允许对端请求 4:4:4（文字优先）**（默认 `false`）。
    ///
    /// 被控端只保留「允许/上限」：是否文字优先由控制端经 `CodecOffer.want_444` 请求，本开关
    /// 关闭时该请求被忽略，按普通优先级选 H.265/H.264/VP9。允许且控制端请求时：双方都具备
    /// HEVC 4:4:4 硬件能力（`CodecOffer.h265 && h265_444` 且本端工厂支持 4:4:4）选 HEVC 4:4:4；
    /// 否则回退 VP9 profile 1 软件 4:4:4（I444 色度不子采样，ClearType 文字的彩边最少）。
    /// 优先级**高于**普通 H.265/H.264——文字清晰度的诉求比码率更硬；控制器不提供 VP9 时按普通
    /// 规则回落，不会把会话逼死。这一项只在**会话开始**时读入配置快照，运行中改管理器开关只影响下一次会话。
    pub allow_444: bool,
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
    let established = match establish_session(duplex, &config, &screen, &cancel, migration).await? {
        SessionSetup::Ready(established) => *established,
        SessionSetup::Ended(end) => return Ok(end),
    };
    let EstablishedSession {
        mut reader,
        mut queues,
        mut displays,
        mut codec,
        offer,
        encoder_factory,
        audio_enabled_tx,
        mut max_encode_width,
        mut native_active,
        max_encode_width_shared,
        writer_task,
        migration,
        mig_handle,
        mig_evt_tx,
        mut mig_evt_rx,
        mut machine,
        mut migrate_tick,
        idr_tracker,
        latency_window,
    } = established;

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
    let h264_fallback = if codec == CodecId::H265 && offer.is_some_and(|(h264, _, _, _, _)| h264) {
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
    let mut capture_request_us: Option<u64> = None;
    let mut diag = LoopDiag::default();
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
    // 同窗口的实测帧数与窗口起点由 [`SendMeterWindow`] 一并持有。
    let mut meter_window = SendMeterWindow::new();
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
                diag.tick_dt_sum_ms = diag.tick_dt_sum_ms.saturating_add(dt_ms);
                diag.tick_dt_count = diag.tick_dt_count.saturating_add(1);
                if dt_ms > 40 {
                    diag.tick_slow = diag.tick_slow.saturating_add(1);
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
                diag.tick_spawn_skip = diag.tick_spawn_skip.saturating_add(1);
            }
            continue;
        }

        tokio::select! {
            () = cancel.cancelled() => {
                "用户中断".clone_into(&mut reason);
                break Ok(SessionEnd { reason: reason.clone(), deliberate: true });
            }
            _ = heartbeat.tick() => {
                match handle_heartbeat_tick(
                    &mut heartbeat_sent,
                    last_ack_at,
                    &last_keyframe_us,
                    &screen_mode,
                    &mut force_keyframe,
                    &encode_snapshot,
                    &queues,
                    &cancel,
                    &screen,
                    &encode,
                    &rate,
                    &displays,
                    display_id,
                    native_active,
                    &mut capture_failures,
                    &mut last_capture_info,
                    &config.stats,
                    &latency_window,
                    &mut diag,
                )
                .await
                {
                    Ok(None) => {}
                    Ok(Some(timeout_reason)) => {
                        reason = timeout_reason;
                        break Ok(SessionEnd {
                            reason: reason.clone(),
                            deliberate: false,
                        });
                    }
                    Err(err) => break Err(err),
                }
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
                            diag.cap_wait_sum_ms = diag.cap_wait_sum_ms.saturating_add(wait_ms);
                            diag.cap_wait_count = diag.cap_wait_count.saturating_add(1);
                            diag.cap_wait_max_ms = diag.cap_wait_max_ms.max(wait_ms);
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
                                if let Err(err) = handle_video_capture(
                                    frame,
                                    &mut last_changed_permille,
                                    &mut rate,
                                    &mut encode,
                                    &queues,
                                    &mut capture_tick,
                                    &mut next_capture_at,
                                    &mut screen_mode,
                                    &mut force_keyframe,
                                    &mut force_encode,
                                    patch_capable,
                                    &base_frame_sent,
                                    max_encode_width,
                                    display_id,
                                    capture_us,
                                    capture_wait_us,
                                    capture_ts_us,
                                    input_to_capture_us,
                                    input_to_change_us,
                                    &mut capture_failures,
                                    &encode_tx,
                                ) {
                                    break Err(err);
                                }
                            }
                            CapturePayload::Patches(patches) => {
                                if let Err(err) = handle_patch_capture(
                                    patches,
                                    capture_us,
                                    &mut screen_mode,
                                    &mut patch_staging,
                                    &mut force_encode,
                                    &mut force_keyframe,
                                    &mut last_changed_permille,
                                    &mut capture_tick,
                                    &mut next_capture_at,
                                    &mut rate,
                                    &mut encode,
                                    &queues,
                                    &screen_send_meter,
                                    &displays,
                                    &screen,
                                    display_id,
                                    max_encode_width,
                                    &idr_tracker,
                                ) {
                                    break Err(err);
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
                if let Err(err) = handle_display_recheck(
                    &screen,
                    &mut displays,
                    &mut display_id,
                    &queues,
                    &cancel,
                    &mut screen_mode,
                    &mut patch_staging,
                    &mut force_keyframe,
                    &mut capture_tick,
                    &mut next_capture_at,
                    &mut diag.display_max_ms,
                )
                .await
                {
                    break Err(err);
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
                            handle_input_message(
                                event,
                                inject,
                                capture,
                                &input,
                                &mut diag.input_events,
                                &latency_window,
                                &mut last_input_us,
                                &mut pending_input_capture_us,
                                &input_activity,
                                capture_deadline.is_some(),
                                &mut input_capture_pending,
                                last_capture_tick,
                                screen_mode.mode,
                                &encode,
                                &mut capture_tick,
                                &mut next_capture_at,
                            );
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
                            handle_set_quality(
                                preset,
                                &config,
                                codec,
                                &mut max_encode_width,
                                &mut native_active,
                                &screen,
                                &max_encode_width_shared,
                                &mut rate,
                                selected_fps,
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
                            let _ = meter_window.advance(&screen_send_meter);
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
                            let _ = meter_window.advance(&screen_send_meter);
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
                            handle_qos_feedback(
                                rtt_ms,
                                recv_kbps,
                                decode_ms,
                                backlog,
                                bw_kbps,
                                trend_permille,
                                trend_state,
                                loss_permille,
                                &mut rate,
                                &mut encode,
                                &queues,
                                &mut capture_tick,
                                &mut next_capture_at,
                                &mut meter_window,
                                &screen_send_meter,
                                last_changed_permille,
                                &mut force_keyframe,
                                &mut last_qos_log,
                            );
                        }
                        SessionMessage::RequestKeyframe { display } => {
                            handle_keyframe_request(
                                display,
                                display_id,
                                &mut force_keyframe,
                                &idr_tracker,
                                &mut screen_mode,
                                &mut patch_staging,
                                &mut force_encode,
                                &base_frame_sent,
                                &mut capture_tick,
                                &mut next_capture_at,
                            );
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

    finish_controlled_session(
        result,
        reason,
        capture_worker,
        transfer,
        queues,
        encode_tx,
        encode_task,
        writer_task,
    )
    .await
}

/// 被控端会话收尾：归一取消语义、停止采集线程与在途传输、限时送出 `Bye` 并回收编码/写任务。
///
/// 所有退出路径（取消/对端关闭/错误）都汇到这里；逻辑与原 `run_controlled_inner` 末尾逐字
/// 一致：编码任务先停（限时 `BYE_TIMEOUT` 后中止），再丢弃普通队列发送端，最后限时等待
/// 写任务并中止。
///
/// # Errors
/// 返回收尾后的会话结果（取消统一归一成正常结束；其它结果原样透传）。
#[expect(
    clippy::too_many_arguments,
    reason = "收尾要接管主循环持有的全部任务句柄与出站队列；打包结构体反而要在主循环退出点逐个搬运"
)]
async fn finish_controlled_session(
    result: RemoteResult<SessionEnd>,
    mut reason: String,
    capture_worker: Option<CaptureWorker>,
    mut transfer: TransferHub,
    queues: OutboundQueues,
    encode_tx: mpsc::Sender<EncodeJob>,
    encode_task: tokio::task::JoinHandle<()>,
    writer_task: tokio::task::JoinHandle<()>,
) -> RemoteResult<SessionEnd> {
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
    if let Some(worker) = capture_worker {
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

/// 在阻塞线程上跑一次平台调用，但**对取消敏感**。
///
/// 与 [`crate::outbound::send_cancellable`] 同一个道理：`select!` 的 handler 里直接 `spawn_blocking(..).await`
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
mod tests;
