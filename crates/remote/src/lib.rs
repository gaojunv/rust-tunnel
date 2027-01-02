// 测试代码豁免 panic 风险 lint（生产代码仍告警）。
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

//! rust-tunnel 远程控制引擎：**纯协议 + 引擎，无平台/ UI 依赖**。
//!
//! # 定位
//!
//! 两个 rust-tunnel GUI 客户端（`crates/client-gui`）之间一键互控的端侧引擎。本 crate
//! 只负责「协议 + 编排」：把控制通道下发的远程消息翻译成数据面会话，把屏幕/输入这类
//! 平台相关动作抽象成 trait 交给上层实现。截屏（`xcap`）、输入注入（`enigo`）、egui
//! 渲染都在 `crates/client-gui`，本 crate 一行平台代码都没有。
//!
//! **但它并非「零原生依赖」**：数据面自阶段 2 起用 VP9 4:4:4 编解码（[`video`]），实现来自
//! vendored 的 `shiguredo_libvpx`（`vendor/shiguredo_libvpx/`，根 `Cargo.toml` 的
//! `[patch.crates-io]` 重定向）——它内联 libvpx 的**便携 C 实现**，构建期下载/编译静态库。
//! 故本 crate 有原生构建步骤与平台矩阵约束（见 `CLAUDE.md`）。许可仍为宽松（wrapper
//! Apache-2.0，内联 libvpx 为 BSD 风格），与项目 MIT/Apache 相容。
//!
//! # 分层
//!
//! - 控制面：服务端经加密控制通道下发/上报 [`rust_tunnel_common::protocol::ControlMessage`]
//!   的 9 个远程变体。本 crate 的 [`manager::RemoteManager`] 实现
//!   [`rust_tunnel_common::remote_bridge::RemoteBridge`]，由 `crates/client` 的读循环驱动。
//! - 数据面：会话帧协议跑在一条**双向字节流**上，由 [`transport::TransportEstablisher`]
//!   建立。建立策略是**三条路径**：**跨 NAT UDP 打洞**（优先，走 [`reliable`] 可靠层）→
//!   **同内网 TCP 直连**（优化）→ **relay_server 中继兜底**（所有 NAT 场景可用）。
//! - 接入确认：被控端默认 [`approval::ApprovalPolicy::Confirm`]——收到 `RemoteSessionIncoming`
//!   后先弹窗等本机用户拍板，**批准了才登记 token 并回 `accepted:true`**（未批准前不登记、
//!   不回包、不派生采集任务）。因此控制器把数据面建立**推迟到看见 `accepted:true` 之后**，
//!   这是「连接中」会停留若干秒的原因。时限见 [`approval`]。
//! - 平台抽象：[`screen::ScreenSource`] / [`screen::InputSink`] / [`screen::FrameSink`] /
//!   [`screen::Clipboard`] 四个 trait 定义在 [`screen`]，实现在上层。
//! - 会话内功能：VP9 视频编码（[`video`]）、文件传输（[`file`] 沙箱 + [`transfer`] 状态机）、
//!   多显示器切换、画质档位、剪贴板，全部由 [`controller`]/[`controlled`] 的会话循环编排。
//!
//! # 数据面协议（自研，跑在中继/直连建立的裸字节流上）
//!
//! - 帧：4 字节大端长度前缀 + 1 字节 `lane` + bincode 载荷，上限
//!   [`session::MAX_SESSION_FRAME`]（16 MiB）。**不复用控制通道的 1 MiB 上限**。
//! - 握手鉴权：服务端经控制通道下发一次性 `token`，控制器发
//!   `HMAC-SHA256(token, session_id ‖ controller_name ‖ nonce)`，被控端用挂起 pending
//!   会话的 token 常数时间比对（`hmac::verify_slice`），TTL 60s、一次性。
//! - 版本：`Hello.proto_version` 硬相等校验（[`session::SESSION_PROTO_VERSION`]）。混合版本在
//!   握手阶段**明文干净拒绝**，不会退化成 bincode 解码失败导致的硬断链。
//! - 保活：[`session::HEARTBEAT_INTERVAL`]（1s，硬性小于 relay_server 的 30s `idle_timeout`）。
//!   1s 的探测节拍同时让 QoS 闭环每秒都拿到新鲜的 RTT 样本；可信上限另由
//!   [`session::TRUSTED_RTT_MAX`]（10s）约束。
//! - 加密：握手交换 X25519 临时公钥，ChaCha20-Poly1305 加密后续帧（见 [`crypto`]）。
//!
//! # 与 `crates/remote-access` 的关系
//!
//! 帧编解码、protobuf 定义、地址编码、会合/中继的**服务端语义**全部复用
//! `rust-tunnel-remote-access`（[`transport`] 与 [`signaling`] 直接调用其 `frame`/`proto`/`addr`）。
//! 本 crate 只实现**客户端侧**的会合与中继编排。

// 实现按职责分组进子目录（见各组 `mod.rs` 的模块文档）；分组模块本身仅在 crate 内可见，
// 不扩大公开 API。下面随即把每个成员模块按原名重新导出到 crate 根，因此
// `crate::session::…` / `rust_tunnel_remote::screen::…` 等既有路径全部保持不变。
pub(crate) mod app;
pub(crate) mod engine;
pub(crate) mod media;
pub(crate) mod net;

pub mod error;

// 兼容别名：原本 `pub mod` 的用 `pub use`，原本 `pub(crate) mod` 的用 `pub(crate) use`，
// 可见性与重构前逐项一致（不能把原本私有的模块公开）。
pub use app::{approval, file, manager, transfer};
pub use engine::{auth, clock, controlled, controller, crypto, latency, session, stats};
pub(crate) use engine::{input_buffer, outbound};
pub use media::{audio, codec, screen, video};
pub use net::{bw, chunk, fec, qos, signaling, transport};
pub(crate) use net::{
    candidate, chunk_stream, mapped, migrate, nat, punch, reliable, tcp_punch,
};

#[cfg(test)]
mod impairment_tests;
#[cfg(test)]
mod integration_tests;
#[cfg(test)]
mod session_matrix_tests;

pub use approval::{ApprovalPolicy, PendingApproval, APPROVAL_TIMEOUT, APPROVAL_WAIT_TIMEOUT};
pub use audio::{
    AudioPlaybackStats, AudioSink, AudioSource, AudioState, EncodedAudio, ReceivedAudio,
};
pub use codec::{
    vp9_decoder_factory, vp9_encoder_factory, VideoDecoderApi, VideoDecoderFactory,
    VideoEncoderApi, VideoEncoderFactory, Vp9DecoderFactory, Vp9EncoderFactory,
};
pub use controller::ControllerCommand;
pub use error::{RemoteError, RemoteResult};
pub use file::{FileService, TransferMeta};
pub use manager::{
    ActiveSessionInfo, DecoderFactoryPair, DecoderFactoryProbe, RemoteManager, RemoteManagerConfig,
    RemoteUiState, SessionHandle, SessionRole, SessionState, SessionSummary, DEFAULT_FRAME_RATE,
};
pub use qos::{Feedback, QosAction, QosDecision, QosParams, RateController};
pub use reliable::{ReliableMetrics, ReliableSnapshot};
pub use screen::{
    CaptureInfo, Clipboard, CursorShape, DecodedFrame, DecodedNv12, DecoderInfo, DisplayInfo,
    EncodeOptions, EncodeRates, EncoderInfo, FileEntry, FrameSink, GpuFrame, InputEvent, InputSink,
    KeyEvent, MouseButton, QualityPreset, RawFrame, ScreenSource,
};
pub use session::{
    plan_controller_handshake, AudioCodec, CodecId, ControllerHandshake, HostActivity, HostStats,
    Lane, SessionEnd, SessionFrame, SessionMessage, HEARTBEAT_INTERVAL, LIVENESS_TIMEOUT,
    MAX_SESSION_FRAME, SESSION_PROTO_VERSION, VIDEO_FLAG_CONFIG, VIDEO_FLAG_KEYFRAME,
};
pub use stats::{KeyframeReason, SessionStats, SessionStatsReporter, TransportStats};
pub use transfer::{
    TransferCommand, TransferDirection, TransferEvent, TransferHub, TransferProgress, CHUNK_PAUSE,
    CHUNK_SIZE,
};
pub use transport::{
    BoxDuplex, EstablishRequest, EstablishedStream, Role, TransportEstablisher, TransportPath,
};
pub use video::{
    encode_dimensions, DecodedVideoFrame, EncodedVideo, VideoDecoder, VideoEncoder,
    MAX_ENCODE_WIDTH, MAX_FRAME_DIM,
};
