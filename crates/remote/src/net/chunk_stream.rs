//! 会话字节流的分片帧流适配层（W1-1 线上接线：chunk 优先级抢占 + 帧重排 + pacing）。
//!
//! # 定位
//!
//! `ChunkStream` 是一个**字节流到字节流**的透明适配层：下方是传输建立的双向可靠字节流
//! （TCP 中继 / 直连 / UDP 打洞可靠层），上方是 [`crate::session::SessionCodec`] 的会话帧。
//! 它把每条会话帧切成 ≤1200 字节的 chunk 放进 [`ChunkScheduler`] 按 lane 优先级发送，接收
//! 侧用 [`Reassembler`] 重组并按 `frame_id` 严格重排回原字节流。上层协议、加密与迁移语义
//! **完全不变**：`SessionCodec` 看到的字节流与没有本层时逐字节一致。
//!
//! 解决的问题：旧实现里一条 4K 大视频帧是按 4B 长度前缀 + 整帧字节串行写进字节流的，写完
//! 之前音频/输入/心跳帧一个字节都出不去（单字节流队头阻塞）。接入本层后，大帧被切成分片，
//! 音频/控制帧的 chunk 在**下一个 chunk** 就插到剩余视频分片之前（抢占粒度 = 1 chunk）。
//!
//! # 线上格式（两端一致）
//!
//! ```text
//! 握手首帧：原始会话帧（[u32 len][u8 lane][payload]，明文 Hello / HelloAck），不经过分片
//! 其后每帧：ChunkHeader(16B 冻结布局) + payload，单 chunk 总长 ≤ 1200B
//! ```
//!
//! - **握手首帧为什么保持原始**：控制器的 `Hello` 帧由传输建立阶段在会话循环拿到流之前就
//!   流水线写进裸字节流了，被控端拿到的第一条字节不经过本层。因此两端约定：每个方向的第一
//!   条会话帧（明文 `Hello` / `HelloAck`）保持原始帧格式，之后才进入 chunk 分片。
//!   [`ChunkStreamConfig`] 的 `raw_handshake_read` / `raw_handshake_write` 精确描述本端
//!   期望/发出的首帧形态（见 [`ChunkStreamConfig::for_controller`] /
//!   [`ChunkStreamConfig::for_controlled`]）。
//! - **分片载荷**：分片的是会话帧体（`[u8 lane][payload]`，即长度字段 `len` 覆盖的字节），
//!   **不含** 4 字节长度前缀；接收侧重排时按 `body.len()` 重新补上大端长度前缀。这样最大
//!   16 MiB（[`MAX_CHUNKED_FRAME_BYTES`]）会话帧的帧体恰好等于上限，不会因多出的 4 字节
//!   前缀越过分片层上限。
//! - **无需外层长度前缀**：`frame_len` 与 `chunk_idx` 唯一确定每片载荷长度
//!   （`min(1184, frame_len - chunk_idx * 1184)`），读侧先读 16B 头再精确读载荷。
//! - **`frame_id`**：每方向（每个 `ChunkStream` 实例的写侧）从 1 单调递增，会话内不复用。
//! - **不启用 FEC**（`fec = None`）：本层下方是可靠有序字节流，不存在丢包；`FLAG_PARITY` /
//!   `NackTracker` 留给将来丢包数据报模式。因此每帧 `chunk_count == data_count`、`flags == 0`。
//! - **lane 映射**：`Lane::Control → ChunkLane::Control`、`Lane::Audio → ChunkLane::Audio`、
//!   `Lane::Screen → ChunkLane::Video`、`Lane::File → ChunkLane::File`。加解密在
//!   `SessionCodec` 层完成，本层只看得到密文，无法区分关键帧/P 帧，故画面统一 `Video`
//!   （`ChunkLane::VideoKey` 暂未使用）。
//!
//! # 写方向（`poll_write` / 后台发送任务）
//!
//! - `poll_write` 增量解析会话帧（4B 大端长度 + `len` 字节帧体），**边收边切**：拿到
//!   4B 前缀与 lane 字节后按 `split_frame` 的等价规则预建各片 [`Chunk`]，帧体字节到达时
//!   直接拷进对应分片载荷（每字节只拷一次，不再先汇入 `wr_acc` 再二次拷贝），收满即整帧
//!   入队 [`ChunkScheduler`]。前缀跨多次 `poll_write`、帧体跨多次 `poll_write` 由
//!   [`FrameBuilder`] 状态机拼接；已切好的分片在容量不足时整组暂存 `wr_pending`，不重拷。
//!   容量上限按 lane 独立计：字节上限（生产配置为 [`MAX_QUEUED_BYTES_PER_LANE`] = 18 MiB，
//!   必须 ≥ 单个最大会话帧 16 MiB，另留 2 MiB 吸收 4K 大帧）、帧上限
//!   [`MAX_QUEUED_FRAMES_PER_LANE`]。超限时 `poll_write` 返回 `Pending` 并注册 waker
//!   （`ChunkScheduler` 本身不淘汰已入队帧）；发送任务每弹出一个 chunk 就释放空间并唤醒写侧。
//! - 后台发送任务每次从调度器取**当前最高优先级**的下一片（Control > Audio > VideoKey >
//!   Video > File），用 `write_all` 写出 `Chunk::encode()`（16B 头 + 载荷）并 flush。
//!   写阻塞时调度器继续积压并按容量回压上层写侧，不丢帧。
//! - **pacing（默认关闭）**：环境变量 [`PACING_ENV`]（`RUST_TUNNEL_CHUNK_PACING_KBPS`，
//!   千比特每秒，0/未设 = 不限速）可开启 [`TokenBucket`] 发送节奏；真实限速仍由传输层/QoS
//!   负责，这里只削突发。
//! - **`poll_flush` 语义（关键）**：只保证「此前的字节已被接收进调度器（完整帧已入队）」，
//!   **不等待**发送任务把该帧每个 chunk 都写到线上。否则写循环会在大帧的 `send().await`
//!   上一直等到整帧发完，音频/控制帧仍拿不到入队机会，队头阻塞原样保留。
//!   有序性：同帧内 chunk 按 `chunk_idx` 升序出队；跨帧允许高优先级抢占，接收侧按
//!   `frame_id` 重排回原顺序，语义安全。`poll_flush` 若遇到上一完整帧因容量不足尚未入队，
//!   会先重试入队（仍满则 `Pending`）。
//!
//! # 读方向（`poll_read`，纯 poll 状态机，无后台任务）
//!
//! 任务书原方案是起后台读任务 + 有界通道；实作改为在 `AsyncRead::poll_read` 里直接驱动
//! 读半 + 解析 + 重组，原因有二：
//!
//! 1. **迁移读切换的唤醒**：`migrate::MigratableDuplex::activate_read` 只替换内部读半，不
//!    保存外部 waker。若后台读任务阻塞在旧流的 `read` 上，新流到达不会唤醒它；而
//!    `FramedRead` 由会话主循环每次 `select!` 重新 poll，天然会在读切换后的下一轮重新
//!    poll 到新流。
//! 2. 背压自然：不预读就不会把对端灌爆，也无后台任务泄漏问题。
//!
//! 读侧状态机：可选的原始握手首帧透传 → 16B chunk 头 → 精确长度载荷 → `Reassembler::insert`
//! → `Complete`/`Recovered` 的帧按 `frame_id` 进入重排缓冲，只有 `frame_id == next_expected`
//! （从 1 开始）才把重建后的原始会话帧字节（`[u32 len][lane][payload]`）放进就绪缓冲交给
//! 上层，严格保序。
//!
//! - **整帧零过渡拷贝（[`ReadyQueue`]）**：重组器产出的 `ReassembledFrame` 按 move 所有权
//!   交接，帧体 `Vec<u8>` 直接成为重排条目或就绪段的 `body`；4 字节大端长度前缀内联在就绪
//!   段（`prefix`）里、读出时先交付前缀再借出帧体。相比旧实现「分片拷进帧体 → 帧体拷进
//!   `wire` → `wire` 拷进 `ready`」，分片帧只剩「分片 → 连续帧体」一次整帧拷贝（单分片帧
//!   由重组器直接把分片 `Vec` move 出来，连这一次也没有）；原始握手首帧也整段 move 入队。
//!
//! - **被淘汰 / 超界**：字节流模式下不调用 `evict_expired`（无丢包，慢读不是丢帧）；若
//!   重组器仍因在途预算淘汰了尚未交付的帧（`frame_id >= next_expected`），或重排缓冲超限，
//!   或收到畸形 chunk，则置致命读错误（`InvalidData` / `UnexpectedEof`）由上层走既有错误
//!   路径结束会话——**绝不静默跳过**导致字节流错位。
//! - **EOF**：底层读到 0 字节 → 先排空就绪缓冲里已重组的连续帧，随后读侧返回 EOF；
//!   底层错误原样透传。
//!
//! # 关闭 / Drop / 迁移屏障
//!
//! - `poll_shutdown`：等待调度器/发送任务把已入队数据**全部**写完并 flush，再关闭底层写半。
//! - `Drop`：不 abort 发送任务，而是置「收尾」标志：发送任务只补发最高优先级 Control 车道
//!   的剩余 chunk（典型是收尾 `Bye`），丢弃媒体积压，然后 flush + shutdown 并退出；对端停读
//!   时由 [`SHUTDOWN_GRACE`] 兜底退出，避免后台任务永久滞留。这样 `FramedWrite::send(Bye)`
//!   即使只返回到「已入队」，`Bye` 仍能在会话结束后真正落到线上。
//! - **迁移屏障**：本层包在 `MigratableDuplex` **外层**（单一 `ChunkStream` 会话级复用，
//!   迁移只换其下方字节流，对分片/重组透明）。但 `writer_loop` 原来的切写前提是「屏障帧
//!   （`PathFrozen` / `PathCommit`）已整帧 flush 到旧流」；由于本层 flush 只到入队，接入时
//!   在屏障帧写完后额外等待 [`ChunkStreamHandle::wait_drained`]（调度器清空且底层已
//!   flush），之后才 `activate_write`。此时不会再有 chunk 被切到两条流之间，屏障帧的
//!   chunk 全部落在旧流上，接收侧重排并解码出屏障帧后才 `activate_read`，两端 AEAD 计数
//!   器继续严格连续。
//!
//! # 容量边界
//!
//! `ChunkScheduler` 的容量是**每 lane** 的；5 条 lane 最坏合计 5 × 18 MiB。正常场景只有
//! 视频 lane 会吃到大帧；音频/控制帧很小，远达不到上限。

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _, ReadBuf, ReadHalf, WriteHalf};
use tokio::sync::{watch, Notify};

use crate::chunk::{
    data_chunk_count, Chunk, ChunkHeader, ChunkLane, ChunkScheduler, InsertOutcome,
    ReassembledFrame, Reassembler, ReassemblerConfig, TokenBucket, CHUNK_HEADER_LEN,
    MAX_CHUNKED_FRAME_BYTES, MAX_CHUNK_PAYLOAD, MAX_DATAGRAM_BYTES,
};
use crate::session::Lane;
use crate::transport::BoxDuplex;

/// 单 lane 的排队上限（载荷字节 + 未发完帧数）。
///
/// 准入规则见 [`ChunkStream::try_enqueue_chunks`]：lane **为空**时总允许整帧入队（即使单帧
/// 大于字节上限，保证 16 MiB 最大会话帧与 4K 大帧永远进得来）；lane 非空时要求
/// `queued_bytes + 本帧字节 <= max_bytes` 且 `queued_frames + 1 <= max_frames`。
#[derive(Debug, Clone, Copy)]
pub(crate) struct LaneLimit {
    /// 排队载荷字节上限（lane 非空时才参与判定）。
    pub max_bytes: usize,
    /// 排队未发完帧上限。
    pub max_frames: usize,
}

/// 视频 lane 上限：只允许 1 帧在队（正在喂给传输层的那一帧）。拥塞时下一帧的 `poll_write`
/// 立即 `Pending`，背压原样传回 `writer_loop` / 编码出口，避免在传输缓冲外再堆出秒级
/// bufferbloat；同时在当前帧发送期间，Control/Audio 走各自 lane 仍可抢占入队。
pub(crate) const VIDEO_LANE_LIMIT: LaneLimit = LaneLimit {
    max_bytes: 256 * 1024,
    max_frames: 1,
};
/// 音频 lane 上限：约 6 个包（≈120 ms），足以吸收调度抖动，又不至于积压陈旧音频。
pub(crate) const AUDIO_LANE_LIMIT: LaneLimit = LaneLimit {
    max_bytes: 32 * 1024,
    max_frames: 6,
};
/// 控制 lane 上限：控制帧很小，但剪贴板等大消息也走 Control；lane 为空时大帧照样放行。
pub(crate) const CONTROL_LANE_LIMIT: LaneLimit = LaneLimit {
    max_bytes: 1024 * 1024,
    max_frames: 16,
};
/// 文件 lane 上限（最低优先级，单帧 16 KiB 级）：约 8 个文件块。
pub(crate) const FILE_LANE_LIMIT: LaneLimit = LaneLimit {
    max_bytes: 128 * 1024,
    max_frames: 8,
};

/// 按 [`ChunkLane`] 取生产默认上限。
fn default_lane_limits() -> [LaneLimit; ChunkLane::COUNT] {
    let mut limits = [FILE_LANE_LIMIT; ChunkLane::COUNT];
    limits[ChunkLane::Control as usize] = CONTROL_LANE_LIMIT;
    limits[ChunkLane::Audio as usize] = AUDIO_LANE_LIMIT;
    limits[ChunkLane::VideoKey as usize] = VIDEO_LANE_LIMIT;
    limits[ChunkLane::Video as usize] = VIDEO_LANE_LIMIT;
    limits[ChunkLane::File as usize] = FILE_LANE_LIMIT;
    limits
}
/// 开启 pacing 时令牌桶的桶深（字节）：约 8 个 chunk，覆盖一次抢占突发。
// 8 个最大 chunk（8 × 1200 字节），覆盖一次抢占突发。
const PACING_BURST_BYTES: u32 = 8 * 1200;
/// 关闭/排空阶段对底层写的宽限上限：对端停读时不把后台发送任务永久挂在 write 上。
const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);
/// 读侧单次从底层读取的暂存大小。
const READ_SCRATCH_BYTES: usize = 16 * 1024;
/// 重组器在途帧数上限（字节流下按序推进，正常在途只有大帧 + 少量被抢占的小帧）。
const REASSEMBLER_MAX_FRAMES: usize = 64;
/// 重组器在途预算：必须容纳单个最大帧（`frame_len + chunk_count × 32` ≈ 16.5 MiB）。
const REASSEMBLER_MAX_BYTES: usize = 32 * 1024 * 1024;
/// 重排缓冲（已收齐但等更早 frame_id 的完整帧）帧数上限。
const REORDER_MAX_FRAMES: usize = 256;
/// 重排缓冲字节上限（含最大 16 MiB 帧与若干被抢占的小帧）。
const REORDER_MAX_BYTES: usize = 64 * 1024 * 1024;
/// 开启发送 pacing 的环境变量名（值 = 千比特每秒；0 或未设置 = 关闭）。
pub(crate) const PACING_ENV: &str = "RUST_TUNNEL_CHUNK_PACING_KBPS";

/// 从环境变量读取发送 pacing 速率（kbps，0 = 关闭）。解析失败按 0 处理。
fn pacing_kbps_from_env() -> u32 {
    std::env::var(PACING_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .unwrap_or(0)
}

/// 单测替身：包装「扮演被控端」的对端流（首写原始 `HelloAck`，只读 chunk 帧，不读原始首帧）。
#[cfg(test)]
pub(crate) fn wrap_test_peer_controlled(inner: BoxDuplex) -> BoxDuplex {
    let cfg = ChunkStreamConfig {
        raw_handshake_read: false,
        raw_handshake_write: true,
        pacing_kbps: 0,
        lane_limits: default_lane_limits(),
    };
    Box::new(ChunkStream::new(inner, cfg).expect("测试对端 ChunkStream 构造"))
}

/// 单测替身：包装「扮演控制器」的对端流（读写首帧均为原始会话帧，其后 chunk）。
#[cfg(test)]
pub(crate) fn wrap_test_peer_controller(inner: BoxDuplex) -> BoxDuplex {
    let cfg = ChunkStreamConfig {
        raw_handshake_read: true,
        raw_handshake_write: true,
        pacing_kbps: 0,
        lane_limits: default_lane_limits(),
    };
    Box::new(ChunkStream::new(inner, cfg).expect("测试对端 ChunkStream 构造"))
}

/// `ChunkStream` 的构造配置。
///
/// 生产路径只用 [`Self::for_controller`] / [`Self::for_controlled`]；字段公开给单测构造
/// 小型容量或自定义握手首帧形态。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChunkStreamConfig {
    /// 读方向第一帧是否是「原始会话帧」（明文 `Hello` / `HelloAck` 透传），之后进入 chunk 模式。
    pub raw_handshake_read: bool,
    /// 写方向第一帧是否以原始会话帧字节写出（被控端 `HelloAck` 在加密前写出），之后 chunk。
    pub raw_handshake_write: bool,
    /// 发送 pacing 速率（kbps，0 = 关闭）。
    pub pacing_kbps: u32,
    /// 每 lane 排队上限（下标 = [`ChunkLane::as_u8`]）。
    pub lane_limits: [LaneLimit; ChunkLane::COUNT],
}

impl ChunkStreamConfig {
    /// 控制器侧：读首帧为原始 `HelloAck`（被控端加密前写出），此后 chunk；写方向从第一帧起
    /// 就是 chunk（控制器的 `Hello` 由建立阶段写出，不经过本层；本层第一条写是加密的
    /// `CodecOffer`）。
    pub(crate) fn for_controller() -> Self {
        Self {
            raw_handshake_read: true,
            raw_handshake_write: false,
            pacing_kbps: pacing_kbps_from_env(),
            lane_limits: default_lane_limits(),
        }
    }

    /// 被控端侧：读首帧为原始 `Hello`（控制器建立阶段流水线写出）；写首帧为原始 `HelloAck`
    /// （加密前写出），此后两个方向都走 chunk。
    pub(crate) fn for_controlled() -> Self {
        Self {
            raw_handshake_read: true,
            raw_handshake_write: true,
            pacing_kbps: pacing_kbps_from_env(),
            lane_limits: default_lane_limits(),
        }
    }

    /// 单测用的纯 chunk 配置（无握手首帧、无 pacing、无界容量）。
    #[cfg(test)]
    fn plain() -> Self {
        Self {
            raw_handshake_read: false,
            raw_handshake_write: false,
            pacing_kbps: 0,
            lane_limits: default_lane_limits(),
        }
    }
}

/// 写侧/读侧的错误快照（`io::Error` 不可 Clone，保存 kind + 文案以便重复上报）。
#[derive(Debug, Clone)]
struct Failure {
    kind: io::ErrorKind,
    message: String,
}

impl Failure {
    fn new(kind: io::ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn from_io(err: &io::Error) -> Self {
        Self {
            kind: err.kind(),
            message: err.to_string(),
        }
    }

    fn to_io(&self) -> io::Error {
        io::Error::new(self.kind, self.message.clone())
    }
}

/// 调度器/发送任务共享状态（短临界区 std::Mutex，绝不跨 await 持锁）。
#[expect(
    clippy::struct_excessive_bools,
    reason = "收尾相位需要分别记录「排空全部/仅补发 Control/已关闭/任务已退出」四个正交事实"
)]
struct State {
    /// 待发 chunk 调度器。
    sched: ChunkScheduler,
    /// 每 lane 尚未发完的帧数（与调度器 `active_frames` 同步：入队 +1，最后一片出队 -1）。
    lane_frames: [usize; ChunkLane::COUNT],
    /// 原始握手帧（写首帧）待发队列；优先于所有 chunk 写出。
    raw_queue: VecDeque<Vec<u8>>,
    /// 已完整入队（或推送）的帧序号，用于迁移屏障的排空判定。
    enqueued_epoch: u64,
    /// 已被发送任务真正写出并 flush 的帧序号。
    drained_epoch: u64,
    /// 发送任务的致命错误（I/O 失败或调度器拒绝）。
    write_failure: Option<Failure>,
    /// 写侧因容量不足被阻塞时的 waker。
    write_waker: Option<Waker>,
    /// `poll_shutdown` 请求：把已入队数据全部发完后关闭底层。
    drain_shutdown: bool,
    /// `Drop` 请求：只补发 Control 车道（`Bye`），其余积压丢弃后关闭底层。
    drop_requested: bool,
    /// 底层 flush + shutdown 已完成。
    shutdown_done: bool,
    /// 发送任务已退出（正常关闭或错误）。
    sender_exited: bool,
    /// 等待 `poll_shutdown` 完成的通知。
    shutdown_waker: Option<Waker>,
}

struct Shared {
    state: Mutex<State>,
    /// 发送任务的工作唤醒（`Notify::notify_one` 在无等待者时存 permit，不丢唤醒）。
    work: Notify,
    /// 关闭/排空请求唤醒（给写宽限 future 用）。
    shutdown_notify: Notify,
    /// `drained_epoch` 变化通知（迁移屏障排空等待）。
    drain_tx: watch::Sender<u64>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // 临界区全是纯内存操作；锁中毒按「数据未损坏」处理（与 crate 其它模块一致）。
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// 就绪队列中的一段线上字节（恰好对应一条待交付上层的原始会话帧）。
///
/// - 分片帧：4 字节大端长度前缀内联在 `prefix` 里（零分配），帧体 `body` 是重组器 move
///   出来的 owned `Vec<u8>`（入队、重排、出队全程不再整帧拷贝）。
/// - 原始握手首帧：字节已自带长度前缀，整段放进 `body`（`prefix_len == 0`）。
struct ReadySeg {
    /// 内联的 4 字节大端长度前缀（仅分片帧使用）。
    prefix: [u8; 4],
    /// `prefix` 有效字节数（0 = 原始握手帧；4 = 分片帧）。
    prefix_len: usize,
    /// `prefix` 已交付字节数。
    prefix_pos: usize,
    /// 帧体字节（move 所有权入队）。
    body: Vec<u8>,
    /// `body` 已交付字节数。
    body_pos: usize,
}

/// 多段就绪缓冲：按帧顺序保存已重建的线上字节，读侧逐段借出。
///
/// 不再把所有帧拼进单一 `Vec<u8>`：入队只是把 owned 帧体 push 进队尾，交付时先拷内联的
/// 4 字节长度前缀、再从 `body` 的已交付偏移继续搬运，支持小 buffer 跨前缀/跨帧/跨多帧读取，
/// 支持逐字节读；一段交付完即弹出并释放该帧内存。
struct ReadyQueue {
    /// 按交付顺序排列的段（队首 = 当前正在交付的帧）。
    segs: VecDeque<ReadySeg>,
}

impl ReadyQueue {
    fn new() -> Self {
        Self {
            segs: VecDeque::new(),
        }
    }

    /// 追加一条分片帧：`len_be` 是帧体的大端长度前缀，`body` 是 move 进来的帧体（不拷贝）。
    fn push_frame(&mut self, len_be: [u8; 4], body: Vec<u8>) {
        self.segs.push_back(ReadySeg {
            prefix: len_be,
            prefix_len: len_be.len(),
            prefix_pos: 0,
            body,
            body_pos: 0,
        });
    }

    /// 追加一条原始握手首帧（字节已含自身 4 字节长度前缀，整段 move，不拷贝）。
    fn push_raw(&mut self, raw: Vec<u8>) {
        self.segs.push_back(ReadySeg {
            prefix: [0; 4],
            prefix_len: 0,
            prefix_pos: 0,
            body: raw,
            body_pos: 0,
        });
    }

    /// 是否已无待交付字节（单测观测用；生产路径以 `read_into` 返回值判断）。
    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.segs.is_empty()
    }

    /// 把就绪段里的后续字节搬进 `buf`（先补 4 字节长度前缀、再借出帧体），直到 `buf` 填满或
    /// 所有就绪段交付完；返回本次写入 `buf` 的字节数。跨段搬运时上一段余量与下一段前缀/
    /// 帧体可落在同一次调用里。
    fn read_into(&mut self, buf: &mut ReadBuf<'_>) -> usize {
        let mut written = 0_usize;
        while buf.remaining() > 0 {
            let Some(seg) = self.segs.front_mut() else {
                break;
            };
            // 1) 内联的 4 字节大端长度前缀（未交付完时优先）。
            let prefix = seg
                .prefix
                .get(seg.prefix_pos..seg.prefix_len)
                .unwrap_or(&[]);
            if !prefix.is_empty() {
                let n = prefix.len().min(buf.remaining());
                if let Some(part) = prefix.get(..n) {
                    buf.put_slice(part);
                }
                seg.prefix_pos = seg.prefix_pos.saturating_add(n);
                written = written.saturating_add(n);
                if seg.prefix_pos < seg.prefix_len {
                    break;
                }
            }
            // 2) 帧体已交付偏移之后的字节。
            let body = seg.body.get(seg.body_pos..).unwrap_or(&[]);
            if !body.is_empty() {
                let n = body.len().min(buf.remaining());
                if let Some(part) = body.get(..n) {
                    buf.put_slice(part);
                }
                seg.body_pos = seg.body_pos.saturating_add(n);
                written = written.saturating_add(n);
            }
            // 3) 本段交付完即弹出（释放该帧内存），继续消费下一段。
            let seg_done = seg.body_pos >= seg.body.len();
            if seg_done {
                self.segs.pop_front();
            }
        }
        written
    }

    /// 尚未交付给上层的字节总数（单测观测用）。
    #[cfg(test)]
    fn pending_bytes(&self) -> usize {
        self.segs.iter().fold(0_usize, |acc, seg| {
            let prefix_left = seg.prefix_len.saturating_sub(seg.prefix_pos);
            let body_left = seg.body.len().saturating_sub(seg.body_pos);
            acc.saturating_add(prefix_left).saturating_add(body_left)
        })
    }
}

/// 写侧「边收边切」的帧构建器：预建一条会话帧的全部分片，帧体字节到达时直接拷进对应
/// [`Chunk::payload`]（每字节只拷一次），收满后整组交给调度器（容量不足时整组进 `wr_pending`，
/// 不重拷）。等价于对完整帧体调用 `split_frame(frame_id, lane, body, None)` 的结果。
struct FrameBuilder {
    /// 本帧的 `frame_id`（帧收满时才由 `wr_next_frame_id` 推进）。
    frame_id: u32,
    /// 会话帧体总字节数（= 长度前缀声明的 `len`，含首字节 lane）。
    frame_len: usize,
    /// 已切好的分片：头已填好，载荷按到达顺序填充（容量已预分配为规范载荷长度）。
    chunks: Vec<Chunk>,
    /// 已填入各分片的帧体字节数。
    filled: usize,
}

impl FrameBuilder {
    /// 把 `data` 中至多填满本帧所需的字节拷进各分片载荷，返回实际消费的字节数。
    fn fill(&mut self, data: &[u8]) -> usize {
        let remaining_frame = self.frame_len.saturating_sub(self.filled);
        let total = remaining_frame.min(data.len());
        let mut src = 0_usize;
        while src < total {
            let global = self.filled.saturating_add(src);
            let chunk_idx = global / MAX_CHUNK_PAYLOAD;
            let in_chunk = global % MAX_CHUNK_PAYLOAD;
            let Some(chunk) = self.chunks.get_mut(chunk_idx) else {
                break;
            };
            let expected = usize::try_from(chunk.header.frame_len)
                .unwrap_or(0)
                .saturating_sub(chunk_idx.saturating_mul(MAX_CHUNK_PAYLOAD))
                .min(MAX_CHUNK_PAYLOAD);
            let take = expected.saturating_sub(in_chunk).min(total - src);
            if take == 0 {
                break;
            }
            if let Some(part) = data.get(src..src + take) {
                chunk.payload.extend_from_slice(part);
            }
            src += take;
        }
        self.filled = self.filled.saturating_add(src);
        src
    }

    /// 帧体是否已全部填满。
    fn is_complete(&self) -> bool {
        self.filled >= self.frame_len
    }
}

/// 为一条会话帧预建无 FEC 的数据分片（头齐备、载荷容量就位），规则与 `split_frame` 一致：
/// 每片 ≤ [`MAX_CHUNK_PAYLOAD`]，末片可短，`chunk_count = ceil(frame_len / 1184)`。
fn alloc_frame_chunks(
    frame_id: u32,
    lane: ChunkLane,
    frame_len: usize,
) -> Result<Vec<Chunk>, io::Error> {
    let frame_len_u32 = u32::try_from(frame_len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("会话帧长度超出 u32：{frame_len}"),
        )
    })?;
    let count = data_chunk_count(frame_len);
    let chunk_count = u16::try_from(count).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("会话帧分片数超出 u16：{count}"),
        )
    })?;
    let mut chunks = Vec::with_capacity(count);
    let mut offset = 0_usize;
    for idx in 0..count {
        let chunk_idx = u16::try_from(idx).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("会话帧分片下标超出 u16：{idx}"),
            )
        })?;
        let payload_len = frame_len.saturating_sub(offset).min(MAX_CHUNK_PAYLOAD);
        chunks.push(Chunk {
            header: ChunkHeader::new(frame_id, chunk_idx, chunk_count, frame_len_u32, lane, 0),
            payload: Vec::with_capacity(payload_len),
        });
        offset = offset.saturating_add(MAX_CHUNK_PAYLOAD);
    }
    Ok(chunks)
}

/// 会话数据面的分片帧流适配层（详见模块文档）。
pub(crate) struct ChunkStream {
    shared: Arc<Shared>,
    config: ChunkStreamConfig,
    /// 内层读半（直接由 `poll_read` 驱动）。
    read_half: ReadHalf<BoxDuplex>,

    // ── 读侧状态 ──
    /// 是否仍在等原始握手首帧。
    rd_raw_pending: bool,
    /// 原始握手首帧累积缓冲。
    rd_raw_acc: Vec<u8>,
    /// 原始握手首帧总字节（4 + len），读到 4 字节长度后确定。
    rd_raw_target: Option<usize>,
    /// 当前 chunk 的 16 字节头累积。
    rd_hdr_buf: [u8; CHUNK_HEADER_LEN],
    /// 已填充的头字节数。
    rd_hdr_filled: usize,
    /// 已解析出的当前 chunk 头（载荷读完前暂存）。
    rd_hdr: Option<ChunkHeader>,
    /// 当前 chunk 载荷累积。
    rd_payload: Vec<u8>,
    /// 当前 chunk 载荷目标长度。
    rd_payload_target: usize,
    /// 重组器。
    reassembler: Reassembler,
    /// 下一个应交付给上层的 `frame_id`（从 1 开始）。
    next_expected_frame_id: u32,
    /// 已收齐但等待更早帧的帧体字节（key = frame_id；4 字节长度前缀在交付时就地补回）。
    reorder: BTreeMap<u32, Vec<u8>>,
    /// 重排缓冲当前字节数（按「前缀 4 字节 + 帧体」计，与历史上限语义一致）。
    reorder_bytes: usize,
    /// 多段就绪缓冲（按顺序重建好的原始会话帧字节，帧体 move 入队不再整帧拷贝）。
    ready: ReadyQueue,
    /// 致命读错误。
    read_failure: Option<Failure>,
    /// 底层已 EOF。
    read_eof: bool,

    // ── 写侧状态 ──
    /// 是否已写出原始握手首帧（写侧不再有 raw 首帧时为 true）。
    wr_raw_done: bool,
    /// 原始握手首帧累积缓冲（仅写首帧 raw 路径使用，含 4 字节长度前缀）。
    wr_raw_acc: Vec<u8>,
    /// 当前会话帧 4 字节大端长度前缀的累积（可能跨多次 `poll_write` 到达）。
    wr_prefix: [u8; 4],
    /// `wr_prefix` 已填充字节数（0..=4；帧完成后归零）。
    wr_prefix_filled: usize,
    /// 已解析长度前缀、正在收帧体时的帧体总长 `len`（含 lane 字节）；`None` = 还在收前缀。
    wr_body_len: Option<usize>,
    /// 分片帧的边收边切构建器（收到首个帧体字节、确定 lane 后建立）。
    wr_builder: Option<FrameBuilder>,
    /// 已切好但尚未入队的 chunk 列表（容量不足时暂存，重试时不重拷）。
    wr_pending: Option<Vec<Chunk>>,
    /// 下一个要分配的 `frame_id`（从 1 开始）。
    wr_next_frame_id: u32,
    /// 写侧本地致命错误（畸形输入 / 编码失败）。
    wr_local_failure: Option<Failure>,
}

impl ChunkStream {
    /// 用默认容量与给定配置包装一条双向流。
    ///
    /// # Errors
    ///
    /// 仅在内部重组器配置非法时返回错误（常量配置下不会发生）。
    pub(crate) fn new(inner: BoxDuplex, config: ChunkStreamConfig) -> io::Result<Self> {
        let reassembler_cfg = ReassemblerConfig {
            max_inflight_frames: REASSEMBLER_MAX_FRAMES,
            max_inflight_bytes: REASSEMBLER_MAX_BYTES,
            // 字节流模式下不调用 `evict_expired`（见模块文档），这里仅占位。
            frame_timeout: Duration::from_secs(3600),
            fec: None,
        };
        let reassembler = Reassembler::new(reassembler_cfg)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
        let (drain_tx, _drain_rx) = watch::channel(0_u64);
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                sched: ChunkScheduler::unbounded(),
                lane_frames: [0; ChunkLane::COUNT],
                raw_queue: VecDeque::new(),
                enqueued_epoch: 0,
                drained_epoch: 0,
                write_failure: None,
                write_waker: None,
                drain_shutdown: false,
                drop_requested: false,
                shutdown_done: false,
                sender_exited: false,
                shutdown_waker: None,
            }),
            work: Notify::new(),
            shutdown_notify: Notify::new(),
            drain_tx,
        });
        let (read_half, write_half) = tokio::io::split(inner);
        // 发送任务脱离管理：生命周期由 shared 标志与宽限超时约束，会话结束/Drop 时收尾。
        drop(tokio::spawn(sender_task(
            write_half,
            Arc::clone(&shared),
            config.pacing_kbps,
        )));
        Ok(Self {
            shared,
            config,
            read_half,
            rd_raw_pending: config.raw_handshake_read,
            rd_raw_acc: Vec::new(),
            rd_raw_target: None,
            rd_hdr_buf: [0u8; CHUNK_HEADER_LEN],
            rd_hdr_filled: 0,
            rd_hdr: None,
            rd_payload: Vec::new(),
            rd_payload_target: 0,
            reassembler,
            next_expected_frame_id: 1,
            reorder: BTreeMap::new(),
            reorder_bytes: 0,
            ready: ReadyQueue::new(),
            read_failure: None,
            read_eof: false,
            wr_raw_done: !config.raw_handshake_write,
            wr_raw_acc: Vec::new(),
            wr_prefix: [0u8; 4],
            wr_prefix_filled: 0,
            wr_body_len: None,
            wr_builder: None,
            wr_pending: None,
            wr_next_frame_id: 1,
            wr_local_failure: None,
        })
    }

    /// 取一个迁移屏障排空句柄（`writer_loop` 在切写前等待调度器清空 + 底层 flush）。
    #[must_use]
    pub(crate) fn drain_handle(&self) -> ChunkStreamHandle {
        ChunkStreamHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// 读取当前写侧错误（本地输入错误优先，其次发送任务失败）。
    fn write_failure(&self) -> Option<io::Error> {
        if let Some(f) = self.wr_local_failure.as_ref() {
            return Some(f.to_io());
        }
        let st = self.shared.lock();
        st.write_failure.as_ref().map(Failure::to_io)
    }

    fn fail_read(&mut self, kind: io::ErrorKind, message: impl Into<String>) {
        if self.read_failure.is_none() {
            self.read_failure = Some(Failure::new(kind, message));
        }
    }

    /// 尝试把已切好的 chunk 列表整帧入队；容量不足时注册写 waker 并把列表原样退回。
    fn try_enqueue_chunks(
        &self,
        chunks: Vec<Chunk>,
        cx: &mut Context<'_>,
    ) -> Result<(), Vec<Chunk>> {
        let Some(first) = chunks.first() else {
            return Ok(());
        };
        let lane = first.header.lane;
        let lane_idx = usize::from(lane.as_u8());
        let payload_bytes = chunks.iter().fold(0_usize, |acc, chunk| {
            acc.saturating_add(chunk.payload.len())
        });
        let mut st = self.shared.lock();
        let queued_bytes = st.sched.lane_pending_bytes(lane);
        let lane_frame_count = st.lane_frames.get(lane_idx).copied().unwrap_or(usize::MAX);
        let limit = self
            .config
            .lane_limits
            .get(lane_idx)
            .copied()
            .unwrap_or(FILE_LANE_LIMIT);
        // lane 为空时无条件放行整帧（最大 16 MiB 的帧也进得来）；非空时按字节/帧数双上限背压。
        let lane_empty = queued_bytes == 0 && lane_frame_count == 0;
        let fits = queued_bytes.saturating_add(payload_bytes) <= limit.max_bytes
            && lane_frame_count.saturating_add(1) <= limit.max_frames;
        if !lane_empty && !fits {
            st.write_waker = Some(cx.waker().clone());
            return Err(chunks);
        }
        // 调度器本身无界，容量由上面的每 lane 准入统一把关；入队失败只可能是非法条件。
        match st.sched.enqueue_frame(chunks) {
            Ok(()) => {
                if let Some(slot) = st.lane_frames.get_mut(lane_idx) {
                    *slot = slot.saturating_add(1);
                }
                st.enqueued_epoch = st.enqueued_epoch.wrapping_add(1);
                drop(st);
                self.shared.work.notify_one();
                Ok(())
            }
            Err(err) => {
                st.write_failure = Some(Failure::new(
                    io::ErrorKind::InvalidData,
                    format!("chunk 调度器拒绝入队：{err}"),
                ));
                drop(st);
                Ok(())
            }
        }
    }

    /// 处理一条已收齐的完整帧：按 `frame_id` 严格顺序放入就绪队列或重排缓冲。
    ///
    /// 帧字节以 move 方式交接：`frame.bytes` 直接成为就绪段 / 重排条目（旧实现里
    /// 「新建 `wire` 拷前缀 + 整帧」与「拷进 `ready`」两次整帧拷贝均已消除）。
    fn on_frame_complete(&mut self, frame: ReassembledFrame) {
        let frame_id = frame.frame_id;
        if frame_id < self.next_expected_frame_id {
            // 已交付过的旧帧（不应发生）：忽略。
            return;
        }
        let Ok(len) = u32::try_from(frame.bytes.len()) else {
            self.fail_read(io::ErrorKind::InvalidData, "重组帧长度超出 u32");
            return;
        };
        let prefix = len.to_be_bytes();
        let wire_len = frame.bytes.len().saturating_add(prefix.len());
        if frame_id == self.next_expected_frame_id {
            self.ready.push_frame(prefix, frame.bytes);
            self.advance_expected();
            self.drain_reorder();
        } else {
            if self.reorder.len() >= REORDER_MAX_FRAMES
                || self.reorder_bytes.saturating_add(wire_len) > REORDER_MAX_BYTES
            {
                let waiting = self.next_expected_frame_id;
                self.fail_read(
                    io::ErrorKind::InvalidData,
                    format!("帧重排缓冲超限（等待 frame_id={waiting}，实收 {frame_id}）"),
                );
                return;
            }
            self.reorder_bytes = self.reorder_bytes.saturating_add(wire_len);
            self.reorder.insert(frame_id, frame.bytes);
        }
    }

    fn advance_expected(&mut self) {
        match self.next_expected_frame_id.checked_add(1) {
            Some(next) => self.next_expected_frame_id = next,
            None => self.fail_read(io::ErrorKind::InvalidData, "frame_id 序号耗尽"),
        }
    }

    fn drain_reorder(&mut self) {
        while let Some(body) = self.reorder.remove(&self.next_expected_frame_id) {
            let wire_len = body.len().saturating_add(4);
            self.reorder_bytes = self.reorder_bytes.saturating_sub(wire_len);
            let Ok(len) = u32::try_from(body.len()) else {
                self.fail_read(io::ErrorKind::InvalidData, "重组帧长度超出 u32");
                return;
            };
            // 直接把重排条目里的帧体 move 进就绪段，不再整帧拷贝。
            self.ready.push_frame(len.to_be_bytes(), body);
            if self.read_failure.is_some() {
                return;
            }
            self.advance_expected();
        }
    }

    /// 把一个 chunk 插入重组器并处理结果（完成 / 淘汰 / 致命错误）。
    fn insert_chunk(&mut self, hdr: &ChunkHeader, payload: &[u8]) {
        let now = std::time::Instant::now();
        let outcome = match self.reassembler.insert(hdr, payload, now) {
            Ok(outcome) => outcome,
            Err(err) => {
                self.fail_read(io::ErrorKind::InvalidData, format!("chunk 重组失败：{err}"));
                return;
            }
        };
        // 淘汰了尚未交付的帧 = 字节流缺口，必须报错而不是跳过。
        for ev in self.reassembler.take_evicted() {
            if ev.frame_id >= self.next_expected_frame_id {
                self.fail_read(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "在途帧 frame_id={} 被重组器淘汰（{:?}），字节流无法按序还原",
                        ev.frame_id, ev.reason
                    ),
                );
                return;
            }
        }
        match outcome {
            InsertOutcome::Stored | InsertOutcome::Duplicate | InsertOutcome::Stale => {}
            InsertOutcome::Complete(frame) | InsertOutcome::Recovered(frame) => {
                self.on_frame_complete(frame);
            }
        }
    }

    /// 把从底层新读到的字节喂进读侧状态机（原始握手帧 → chunk 头 → 载荷 → 重组）。
    #[expect(
        clippy::too_many_lines,
        reason = "读侧是单字节流状态机，三阶段解析在同一个循环里逐步推进，拆开后相位传递更易错"
    )]
    fn feed_bytes(&mut self, data: &[u8]) {
        let mut pos = 0_usize;
        while pos < data.len() {
            if self.read_failure.is_some() {
                return;
            }
            // 1) 原始握手首帧透传（仅第一帧）。
            if self.rd_raw_pending {
                if self.rd_raw_target.is_none() {
                    let need = 4_usize.saturating_sub(self.rd_raw_acc.len());
                    let take = need.min(data.len().saturating_sub(pos));
                    let end = pos.saturating_add(take);
                    self.rd_raw_acc.extend_from_slice(&data[pos..end]);
                    pos = end;
                    if self.rd_raw_acc.len() == 4 {
                        let Ok(len_bytes) = <[u8; 4]>::try_from(self.rd_raw_acc.as_slice()) else {
                            self.fail_read(io::ErrorKind::InvalidData, "握手帧长度前缀读取失败");
                            return;
                        };
                        let len_u32 = u32::from_be_bytes(len_bytes);
                        let len = usize::try_from(len_u32).unwrap_or(usize::MAX);
                        if len == 0 || len > MAX_CHUNKED_FRAME_BYTES {
                            self.fail_read(
                                io::ErrorKind::InvalidData,
                                format!("握手帧长度非法：{len}"),
                            );
                            return;
                        }
                        self.rd_raw_target = Some(4_usize.saturating_add(len));
                        self.rd_raw_acc.reserve(len);
                    }
                    continue;
                }
                let Some(target) = self.rd_raw_target else {
                    continue;
                };
                let need = target.saturating_sub(self.rd_raw_acc.len());
                let take = need.min(data.len().saturating_sub(pos));
                let end = pos.saturating_add(take);
                self.rd_raw_acc.extend_from_slice(&data[pos..end]);
                pos = end;
                if self.rd_raw_acc.len() >= target {
                    // 原始握手首帧整段 move 进就绪队列（字节序不变，不再拷进 `ready`）。
                    let frame = std::mem::take(&mut self.rd_raw_acc);
                    self.ready.push_raw(frame);
                    self.rd_raw_pending = false;
                    self.rd_raw_target = None;
                }
                continue;
            }
            // 2) chunk 头（16 字节）。
            if self.rd_hdr.is_none() {
                let need = CHUNK_HEADER_LEN.saturating_sub(self.rd_hdr_filled);
                let take = need.min(data.len().saturating_sub(pos));
                let end = pos.saturating_add(take);
                if let Some(dst) = self
                    .rd_hdr_buf
                    .get_mut(self.rd_hdr_filled..self.rd_hdr_filled.saturating_add(take))
                {
                    dst.copy_from_slice(&data[pos..end]);
                }
                self.rd_hdr_filled = self.rd_hdr_filled.saturating_add(take);
                pos = end;
                if self.rd_hdr_filled < CHUNK_HEADER_LEN {
                    continue;
                }
                match ChunkHeader::parse(&self.rd_hdr_buf) {
                    Err(err) => {
                        self.fail_read(io::ErrorKind::InvalidData, format!("chunk 头非法：{err}"));
                        return;
                    }
                    Ok(hdr) => {
                        let frame_len = usize::try_from(hdr.frame_len).unwrap_or(usize::MAX);
                        if frame_len == 0
                            || frame_len > MAX_CHUNKED_FRAME_BYTES
                            || hdr.chunk_count == 0
                            || hdr.chunk_idx >= hdr.chunk_count
                        {
                            self.fail_read(
                                io::ErrorKind::InvalidData,
                                format!("chunk 头字段越界：{hdr:?}"),
                            );
                            return;
                        }
                        let offset = usize::from(hdr.chunk_idx).saturating_mul(MAX_CHUNK_PAYLOAD);
                        let expected = if offset >= frame_len {
                            0
                        } else {
                            frame_len.saturating_sub(offset).min(MAX_CHUNK_PAYLOAD)
                        };
                        self.rd_hdr = Some(hdr);
                        self.rd_payload.clear();
                        self.rd_payload.reserve(expected);
                        self.rd_payload_target = expected;
                    }
                }
                continue;
            }
            // 3) chunk 载荷：收满即插入重组器（即使恰好在本批数据末尾也要处理）。
            let need = self.rd_payload_target.saturating_sub(self.rd_payload.len());
            if need > 0 {
                let take = need.min(data.len().saturating_sub(pos));
                let end = pos.saturating_add(take);
                self.rd_payload.extend_from_slice(&data[pos..end]);
                pos = end;
            }
            if self.rd_payload.len() >= self.rd_payload_target {
                if let Some(hdr) = self.rd_hdr.take() {
                    self.rd_hdr_filled = 0;
                    self.rd_payload_target = 0;
                    let payload = std::mem::take(&mut self.rd_payload);
                    self.insert_chunk(&hdr, &payload);
                }
            }
        }
    }

    /// 重置「当前帧」的写侧解析状态（原始首帧入队 / 分片帧收满后调用）。
    fn reset_write_frame(&mut self) {
        self.wr_prefix_filled = 0;
        self.wr_body_len = None;
    }

    /// 把一条已收满的分片帧交给调度器：推进 `frame_id`，容量不足时整组暂存 `wr_pending`
    /// （已是切好的分片，重试时不重拷）。仅 `frame_id` 耗尽时返回致命错误。
    fn enqueue_completed_frame(
        &mut self,
        builder: FrameBuilder,
        cx: &mut Context<'_>,
    ) -> Result<(), io::Error> {
        let next_id = builder
            .frame_id
            .checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "chunk frame_id 序号耗尽"))?;
        self.wr_next_frame_id = next_id;
        match self.try_enqueue_chunks(builder.chunks, cx) {
            Ok(()) => Ok(()),
            Err(returned) => {
                self.wr_pending = Some(returned);
                Ok(())
            }
        }
    }

    /// 推进写侧解析：把 `buf[*consumed..]` 喂进「4B 长度前缀 → 帧体」状态机。
    ///
    /// - 原始握手首帧：整帧字节累积进 `wr_raw_acc`，收满后整段 move 进 `raw_queue`。
    /// - 其后每条会话帧：收到首个帧体字节（lane）后预建 [`FrameBuilder`]，帧体字节直接拷进
    ///   各分片载荷（每字节只拷一次），收满即整帧入队；容量不足时把切好的分片放进
    ///   `wr_pending` 并停止消费（返回 `Ok`，由调用方按 `wr_pending` 决定背压）。
    ///
    /// 返回 `Err` 表示本地致命错误（长度非法 / 未知 lane / `frame_id` 耗尽）。
    #[expect(
        clippy::too_many_lines,
        reason = "写侧是单字节流状态机：前缀 / 原始首帧 / 边收边切分片帧三个相位共享 consumed 游标，拆开更易错"
    )]
    fn advance_write(
        &mut self,
        cx: &mut Context<'_>,
        consumed: &mut usize,
        buf: &[u8],
    ) -> Result<(), io::Error> {
        loop {
            // 1) 4 字节大端长度前缀（可能跨多次 poll_write 到达）。
            if self.wr_body_len.is_none() {
                if *consumed >= buf.len() {
                    return Ok(());
                }
                let need = 4_usize.saturating_sub(self.wr_prefix_filled);
                let take = need.min(buf.len() - *consumed);
                let start = *consumed;
                let end = start.saturating_add(take);
                let prefix_end = self.wr_prefix_filled.saturating_add(take);
                if let (Some(dst), Some(src)) = (
                    self.wr_prefix.get_mut(self.wr_prefix_filled..prefix_end),
                    buf.get(start..end),
                ) {
                    dst.copy_from_slice(src);
                }
                self.wr_prefix_filled = prefix_end;
                *consumed = end;
                if self.wr_prefix_filled < 4 {
                    return Ok(());
                }
                let len = usize::try_from(u32::from_be_bytes(self.wr_prefix)).unwrap_or(usize::MAX);
                if len == 0 || len > MAX_CHUNKED_FRAME_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("会话帧长度非法：{len}"),
                    ));
                }
                self.wr_body_len = Some(len);
                if !self.wr_raw_done {
                    // 原始握手首帧：缓冲从这 4 字节前缀开始累积（整帧原样写出）。
                    self.wr_raw_acc.clear();
                    self.wr_raw_acc.reserve(len);
                    self.wr_raw_acc.extend_from_slice(&self.wr_prefix);
                }
            }
            let Some(body_len) = self.wr_body_len else {
                return Ok(());
            };
            // 2) 原始握手首帧（被控端 HelloAck，加密前写出）：原样累积，收满整段 move 进 raw_queue。
            if !self.wr_raw_done {
                let target = 4_usize.saturating_add(body_len);
                let need = target.saturating_sub(self.wr_raw_acc.len());
                let take = need.min(buf.len() - *consumed);
                let start = *consumed;
                let end = start.saturating_add(take);
                if let Some(src) = buf.get(start..end) {
                    self.wr_raw_acc.extend_from_slice(src);
                }
                *consumed = end;
                if self.wr_raw_acc.len() < target {
                    return Ok(());
                }
                let raw = std::mem::take(&mut self.wr_raw_acc);
                self.wr_raw_done = true;
                self.reset_write_frame();
                {
                    let mut st = self.shared.lock();
                    st.raw_queue.push_back(raw);
                    st.enqueued_epoch = st.enqueued_epoch.wrapping_add(1);
                }
                self.shared.work.notify_one();
                continue;
            }
            // 3) 分片帧：首个帧体字节到达后确定 lane 并预建分片，此后直接往分片载荷里填。
            if self.wr_builder.is_none() {
                if *consumed >= buf.len() {
                    return Ok(());
                }
                let lane_byte = buf[*consumed];
                let Some(lane) = Lane::from_u8(lane_byte) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("未知会话 lane 值：{lane_byte}"),
                    ));
                };
                let frame_id = self.wr_next_frame_id;
                let chunks = alloc_frame_chunks(frame_id, chunk_lane_for(lane), body_len)?;
                self.wr_builder = Some(FrameBuilder {
                    frame_id,
                    frame_len: body_len,
                    chunks,
                    filled: 0,
                });
            }
            let complete = match self.wr_builder.as_mut() {
                Some(builder) => {
                    let rest = buf.get(*consumed..).unwrap_or(&[]);
                    let n = builder.fill(rest);
                    *consumed = (*consumed).saturating_add(n);
                    builder.is_complete()
                }
                None => return Ok(()),
            };
            if !complete {
                return Ok(());
            }
            let Some(builder) = self.wr_builder.take() else {
                return Ok(());
            };
            self.reset_write_frame();
            self.enqueue_completed_frame(builder, cx)?;
            if self.wr_pending.is_some() {
                // 容量不足：整帧已暂存，停止消费（保留调用方 buf 里其后的帧）。
                return Ok(());
            }
        }
    }

    /// `poll_write` 内部实现：增量解析会话帧并整帧入队，容量不足则背压。
    fn poll_write_inner(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let mut consumed = 0_usize;
        loop {
            if let Some(err) = self.write_failure() {
                return Poll::Ready(Err(err));
            }
            // 1) 重试上一帧因容量不足被退回的 chunk 列表（已是切好的分片，不重拷）。
            if let Some(chunks) = self.wr_pending.take() {
                match self.try_enqueue_chunks(chunks, cx) {
                    Ok(()) => {}
                    Err(returned) => {
                        self.wr_pending = Some(returned);
                        break;
                    }
                }
                continue;
            }
            if consumed >= buf.len() {
                break;
            }
            // 2) 推进当前帧（前缀 / 原始首帧 / 边收边切分片帧），直到字节耗尽或整帧进 `wr_pending`。
            if let Err(err) = self.advance_write(cx, &mut consumed, buf) {
                self.wr_local_failure = Some(Failure::from_io(&err));
                return Poll::Ready(Err(err));
            }
            if self.wr_pending.is_some() {
                break;
            }
        }
        if self.wr_pending.is_some() {
            if consumed > 0 {
                return Poll::Ready(Ok(consumed));
            }
            return Poll::Pending;
        }
        Poll::Ready(Ok(consumed))
    }
}

/// 会话 `Lane` 到调度优先级的映射（画面统一 `Video`，见模块文档）。
fn chunk_lane_for(lane: Lane) -> ChunkLane {
    match lane {
        Lane::Control => ChunkLane::Control,
        Lane::Screen => ChunkLane::Video,
        Lane::File => ChunkLane::File,
        Lane::Audio => ChunkLane::Audio,
    }
}

impl AsyncRead for ChunkStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            // 1) 就绪队列优先交付：先补内联的 4 字节长度前缀、再借出帧体，支持跨段/跨帧填充。
            if me.ready.read_into(buf) > 0 {
                return Poll::Ready(Ok(()));
            }
            // 2) 致命读错误。
            if let Some(failure) = me.read_failure.as_ref() {
                return Poll::Ready(Err(failure.to_io()));
            }
            // 3) 已 EOF：就绪缓冲已排空，返回 0 字节。
            if me.read_eof {
                return Poll::Ready(Ok(()));
            }
            // 4) 从内层读一些字节喂给状态机。
            let mut scratch = [0_u8; READ_SCRATCH_BYTES];
            let mut rb = ReadBuf::new(&mut scratch);
            match Pin::new(&mut me.read_half).poll_read(cx, &mut rb) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => {
                    me.fail_read(err.kind(), format!("底层读取失败：{err}"));
                    return Poll::Ready(Err(err));
                }
                Poll::Ready(Ok(())) => {
                    // 直接借用底层读暂存喂给状态机，省去每次读一次 `to_vec()` 中转拷贝。
                    if rb.filled().is_empty() {
                        me.read_eof = true;
                        continue;
                    }
                    me.feed_bytes(rb.filled());
                }
            }
        }
    }
}

impl AsyncWrite for ChunkStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        me.poll_write_inner(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        if let Some(err) = me.write_failure() {
            return Poll::Ready(Err(err));
        }
        // flush 语义：只保证此前完整帧已入队，不等待底层发完（见模块文档）。
        // 完整帧在 `poll_write` 内收满即入队（或进 `wr_pending`），这里只需重试暂存的整帧分片。
        if let Some(chunks) = me.wr_pending.take() {
            match me.try_enqueue_chunks(chunks, cx) {
                Ok(()) => {}
                Err(returned) => {
                    me.wr_pending = Some(returned);
                    return Poll::Pending;
                }
            }
        }
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // 先把已到齐的完整帧/待入队帧送进调度器（shutdown 前不能丢数据）。
        match AsyncWrite::poll_flush(self.as_mut(), cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => {}
        }
        let me = self.get_mut();
        let mut st = me.shared.lock();
        if let Some(f) = st.write_failure.as_ref() {
            let err = f.to_io();
            drop(st);
            return Poll::Ready(Err(err));
        }
        if st.shutdown_done || st.sender_exited {
            return Poll::Ready(Ok(()));
        }
        st.drain_shutdown = true;
        st.shutdown_waker = Some(cx.waker().clone());
        drop(st);
        me.shared.work.notify_one();
        me.shared.shutdown_notify.notify_one();
        Poll::Pending
    }
}

impl Drop for ChunkStream {
    fn drop(&mut self) {
        {
            let mut st = self.shared.lock();
            st.drop_requested = true;
            st.shutdown_waker = None;
        }
        self.shared.work.notify_one();
        self.shared.shutdown_notify.notify_one();
    }
}

/// 迁移屏障排空句柄：等待「此刻之前入队的所有帧都已真正写出并 flush」。
#[derive(Clone)]
pub(crate) struct ChunkStreamHandle {
    shared: Arc<Shared>,
}

impl ChunkStreamHandle {
    /// 等待当前已入队的全部帧写出并 flush。返回 `true` = 已排空；`false` = 写侧已失败/退出。
    pub(crate) async fn wait_drained(&self) -> bool {
        let mut rx = self.shared.drain_tx.subscribe();
        loop {
            {
                let st = self.shared.lock();
                if st.write_failure.is_some() || st.sender_exited {
                    return false;
                }
                if st.sched.is_empty()
                    && st.raw_queue.is_empty()
                    && st.enqueued_epoch == st.drained_epoch
                {
                    return true;
                }
            }
            if rx.changed().await.is_err() {
                return false;
            }
        }
    }
}

/// 发送任务的取件结果。
enum Step {
    /// 没有待发数据。
    Idle,
    /// 发一帧原始握手字节。
    Raw(Vec<u8>),
    /// 发 `buf` 里编码好的一个 chunk。
    Chunk,
    /// 队列已空且收到关闭请求：flush + shutdown 后退出。
    Shutdown,
    /// 已失败：直接退出。
    Abort,
}

/// 一次写任务批量取出的分片上限。
///
/// 旧实现每个 1200 B 分片单独 `write_all + flush`：一个 4K P 帧（20–150 KB）要几十到上百次
/// 异步写 / 系统调用与锁往返。批量后每次最多拼 8 片（≈9.6 KB）一次写出，写次数降约 8×，
/// 同时把最坏抢占等待压在「至多 8 片」的串行化时间（5 Mbps 上约 15 ms、40 Mbps 上约 2 ms），
/// 不会让控制/输入 chunk 排在一整帧之后。
const MAX_BATCH_CHUNKS: usize = 8;

/// 把一片追加到批量缓冲（由 [`pop_step`] 在循环外先清空）。
fn append_chunk_into(header: &ChunkHeader, payload: &[u8], buf: &mut Vec<u8>) {
    buf.extend_from_slice(&header.encode());
    buf.extend_from_slice(payload);
}

/// 从共享状态取下一步工作并更新每 lane 帧计数（持锁调用）。
///
/// 返回 `Step::Chunk` 时 `buf` 中可能是多片连续 chunk（至多 [`MAX_BATCH_CHUNKS`] 片）：
/// 调度器按 lane 优先级逐片挑选并追加，因此同一批内仍严格保持「Control > Audio > Video」
/// 的抢占顺序，只是把多次底层写合并成一次。
fn pop_step(st: &mut State, buf: &mut Vec<u8>) -> Step {
    if let Some(raw) = st.raw_queue.pop_front() {
        return Step::Raw(raw);
    }
    buf.clear();
    if st.drop_requested {
        // 会话收尾：只补发最高优先级的 Control（Bye），其余媒体积压直接丢弃。
        while buf.len() < MAX_BATCH_CHUNKS * MAX_DATAGRAM_BYTES {
            let Some(chunk) = st.sched.next_chunk() else {
                break;
            };
            let header = chunk.header;
            let lane_idx = usize::from(header.lane.as_u8());
            if header.chunk_idx.saturating_add(1) == header.chunk_count {
                if let Some(slot) = st.lane_frames.get_mut(lane_idx) {
                    *slot = slot.saturating_sub(1);
                }
            }
            if header.lane == ChunkLane::Control {
                append_chunk_into(&header, &chunk.payload, buf);
            }
        }
        if !buf.is_empty() {
            return Step::Chunk;
        }
    } else {
        for _ in 0..MAX_BATCH_CHUNKS {
            let Some(chunk) = st.sched.next_chunk() else {
                break;
            };
            let header = chunk.header;
            let lane_idx = usize::from(header.lane.as_u8());
            if header.chunk_idx.saturating_add(1) == header.chunk_count {
                if let Some(slot) = st.lane_frames.get_mut(lane_idx) {
                    *slot = slot.saturating_sub(1);
                }
            }
            // 不可变借用 `chunk` 与 `&mut buf` 不冲突；`next_chunk` 返回的 `&Chunk` 在下一轮
            // 调用前使用完毕（NLL），循环内的借用不会跨迭代保留。
            let (header, payload) = (chunk.header, &chunk.payload);
            append_chunk_into(&header, payload, buf);
        }
        if !buf.is_empty() {
            return Step::Chunk;
        }
    }
    if st.drop_requested || st.drain_shutdown {
        Step::Shutdown
    } else {
        Step::Idle
    }
}

/// 后台写任务：按调度优先级逐 chunk 写出，直到失败 / 关闭排空。
async fn sender_task(mut write_half: WriteHalf<BoxDuplex>, shared: Arc<Shared>, pacing_kbps: u32) {
    let mut bucket = if pacing_kbps > 0 {
        Some(TokenBucket::new(pacing_kbps, PACING_BURST_BYTES))
    } else {
        None
    };
    let mut buf: Vec<u8> = Vec::with_capacity(MAX_BATCH_CHUNKS * MAX_DATAGRAM_BYTES);
    loop {
        let mut wake_w: Option<Waker> = None;
        let mut drain_send: Option<u64> = None;
        let step = {
            let mut st = shared.lock();
            if st.write_failure.is_some() {
                st.sender_exited = true;
                st.drained_epoch = st.enqueued_epoch;
                drain_send = Some(st.drained_epoch);
                wake_w = st.shutdown_waker.take();
                Step::Abort
            } else {
                let step = pop_step(&mut st, &mut buf);
                match &step {
                    Step::Chunk | Step::Raw(_) => {
                        wake_w = st.write_waker.take();
                    }
                    Step::Idle => {
                        if st.sched.is_empty()
                            && st.raw_queue.is_empty()
                            && st.enqueued_epoch != st.drained_epoch
                        {
                            st.drained_epoch = st.enqueued_epoch;
                            drain_send = Some(st.drained_epoch);
                        }
                    }
                    Step::Shutdown | Step::Abort => {}
                }
                step
            }
        };
        if let Some(waker) = wake_w {
            waker.wake();
        }
        if let Some(epoch) = drain_send {
            let _ = shared.drain_tx.send(epoch);
        }
        match step {
            Step::Abort => {
                shared.shutdown_notify.notify_waiters();
                return;
            }
            Step::Idle => {
                shared.work.notified().await;
            }
            Step::Shutdown => {
                let result = shutdown_writer(&mut write_half).await;
                let (waker, drain_epoch) = {
                    let mut st = shared.lock();
                    if let Err(err) = result {
                        if st.write_failure.is_none() {
                            st.write_failure = Some(Failure::from_io(&err));
                        }
                    }
                    st.shutdown_done = true;
                    st.sender_exited = true;
                    st.drained_epoch = st.enqueued_epoch;
                    (st.shutdown_waker.take(), st.drained_epoch)
                };
                let _ = shared.drain_tx.send(drain_epoch);
                if let Some(waker) = waker {
                    waker.wake();
                }
                return;
            }
            Step::Raw(raw) => {
                if let Err(err) = write_bytes(&mut write_half, &raw, &shared).await {
                    fail_sender(&shared, &err);
                    return;
                }
                mark_drained_if_empty(&shared);
            }
            Step::Chunk => {
                if let Some(b) = bucket.as_mut() {
                    if let Some(wait) = b.try_consume(buf.len(), std::time::Instant::now()) {
                        if wait != Duration::MAX {
                            tokio::time::sleep(wait).await;
                        }
                    }
                }
                if let Err(err) = write_bytes(&mut write_half, &buf, &shared).await {
                    fail_sender(&shared, &err);
                    return;
                }
                mark_drained_if_empty(&shared);
            }
        }
    }
}

/// 队列已空时把 `enqueued_epoch` 记为已排空并通知等待者。
fn mark_drained_if_empty(shared: &Shared) {
    let drained = {
        let mut st = shared.lock();
        if st.write_failure.is_some() {
            return;
        }
        if st.sched.is_empty() && st.raw_queue.is_empty() && st.drained_epoch != st.enqueued_epoch {
            st.drained_epoch = st.enqueued_epoch;
            Some(st.drained_epoch)
        } else {
            None
        }
    };
    if let Some(epoch) = drained {
        let _ = shared.drain_tx.send(epoch);
    }
}

/// 记录发送任务致命错误并唤醒排空/关闭/写背压的等待者。
fn fail_sender(shared: &Shared, err: &io::Error) {
    let (write_waker, shutdown_waker, drained) = {
        let mut st = shared.lock();
        if st.write_failure.is_none() {
            st.write_failure = Some(Failure::from_io(err));
        }
        st.sender_exited = true;
        st.drained_epoch = st.enqueued_epoch;
        (
            st.write_waker.take(),
            st.shutdown_waker.take(),
            st.drained_epoch,
        )
    };
    let _ = shared.drain_tx.send(drained);
    if let Some(waker) = write_waker {
        waker.wake();
    }
    if let Some(waker) = shutdown_waker {
        waker.wake();
    }
    shared.shutdown_notify.notify_waiters();
}

/// 关闭宽限定时：一旦进入收尾阶段（Drop / poll_shutdown），单次底层写最多再等
/// [`SHUTDOWN_GRACE`]，避免对端停读时发送任务永久挂起。
async fn shutdown_grace(shared: &Shared) {
    loop {
        let notified = shared.shutdown_notify.notified();
        {
            let st = shared.lock();
            if st.drop_requested || st.drain_shutdown {
                break;
            }
        }
        notified.await;
    }
    tokio::time::sleep(SHUTDOWN_GRACE).await;
}

/// 写出一个完整 chunk/原始帧（`write_all` + `flush`），受关闭宽限约束。
async fn write_bytes(
    write_half: &mut WriteHalf<BoxDuplex>,
    bytes: &[u8],
    shared: &Shared,
) -> io::Result<()> {
    let write = async {
        write_half.write_all(bytes).await?;
        write_half.flush().await
    };
    tokio::select! {
        result = write => result,
        () = shutdown_grace(shared) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "关闭宽限期内底层写未完成",
        )),
    }
}

/// 关闭底层写半（`flush` + `shutdown`），限时 [`SHUTDOWN_GRACE`]。
async fn shutdown_writer(write_half: &mut WriteHalf<BoxDuplex>) -> io::Result<()> {
    let close = async {
        write_half.flush().await?;
        write_half.shutdown().await
    };
    tokio::select! {
        result = close => result,
        () = tokio::time::sleep(SHUTDOWN_GRACE) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "关闭宽限期内底层 flush/shutdown 未完成",
        )),
    }
}

#[cfg(test)]
mod tests;
