//! 会话帧分片/重组、优先级抢占调度、发送节奏与 NACK（W1-1 传输层基础模块）。
//!
//! # 定位（未接线）
//!
//! 本模块是数据面优化的**纯逻辑层**，不参与 [`crate::session`] 现有帧协议，也不触碰
//! [`crate::reliable`] 的段格式与连接状态机；v13 协议接入时由会话层直接复用：
//!
//! ```text
//! 发送端：split_frame(一帧字节 → data chunk [+ parity chunk])
//!            → ChunkScheduler::enqueue_frame（按 lane 排队）
//!            → TokenBucket::try_consume 取额度 → next_chunk 取下一片 → 交给可靠层/中继发送
//! 接收端：insert_datagram（解析头 + Reassembler::insert 乱序重组 / FEC 本地恢复）
//!            → 缺失的 data chunk 交给 NackTracker::poll_nack 限频上报
//!            → 发送端用 RetransmitSet 对收到的 NackFrame 去重、限频后重发
//! ```
//!
//! 所有长度、下标都做防御校验，畸形输入一律返回结构化 [`ChunkError`]，**不 panic、不无界分配**。
//!
//! # 线上布局（冻结）
//!
//! 一个 chunk 就是一个 datagram：16 字节头 + 载荷，总长不超过 [`MAX_DATAGRAM_BYTES`]（1200 字节，
//! 与可靠层段载荷上限对齐），故载荷上限 [`MAX_CHUNK_PAYLOAD`] = 1184 字节。
//!
//! | 偏移 | 长度 | 字段 | 说明 |
//! |---|---|---|---|
//! | 0 | 4 | `frame_id`（u32 大端） | 帧标识；在途窗口内唯一（允许回绕，但不许短时间复用） |
//! | 4 | 2 | `chunk_idx`（u16 大端） | 分片下标：`0..data_count` 为数据片，其后为校验片 |
//! | 6 | 2 | `chunk_count`（u16 大端） | 分片总数（数据 + 校验） |
//! | 8 | 4 | `frame_len`（u32 大端） | 原始帧字节数（重组后按它截断） |
//! | 12 | 1 | `lane`（u8） | [`ChunkLane`]，数值即优先级（越小越高） |
//! | 13 | 1 | `flags`（u8） | bit0 = [`FLAG_PARITY`]（校验片）；其余位保留必须为 0 |
//! | 14 | 2 | `reserved`（u16 大端） | 保留，发送写 0，解析忽略 |
//!
//! 分片规则（[`split_frame`]）：
//!
//! - **不带 FEC**：按 [`MAX_CHUNK_PAYLOAD`] 顺序切片，末片可以短；`chunk_count == data_count`，
//!   每片载荷长度是唯一确定的（`min(1184, frame_len - idx * 1184)`）。
//! - **带 FEC**：`data_count` 必须等于 [`FecScheme`] 的 `data_shards`（即
//!   `ceil(frame_len / 1184)`，所以单组 FEC 只覆盖 `k <= 254` 的帧，约 ≤ 300 KB；更大的帧由上层
//!   决定分组交织或不用帧内 FEC）。校验片追加在数据片之后（`chunk_idx = data_count..chunk_count`，
//!   `flags` 置 [`FLAG_PARITY`]）。FEC 要求等长，故**所有片（含末片）零填充**到
//!   `shard_len = min(frame_len, 1184)`；接收端恢复后按 `frame_len` 截断，填充字节永不解释为数据。
//!
//! # 重组（[`Reassembler`]）
//!
//! - 乱序、重复、缺片均可；收齐数据片即返回 [`InsertOutcome::Complete`]；若配置了
//!   [`FecScheme`]，在「缺失总分片数 ≤ 校验片数」（即已收分片数 ≥ `data_count`）时**本地
//!   自动恢复**，返回 [`InsertOutcome::Recovered`]，无需等 NACK 重传。
//! - 硬上界：同时在途帧数、在途预算字节数（按 `frame_len + chunk_count × 32` 预留，含少量
//!   元数据开销）双上限，超限时淘汰最旧帧并返回 [`EvictedFrame`]（含 `frame_id`），由上层
//!   决定是否请求关键帧。超时（自首片到达起算 [`ReassemblerConfig::frame_timeout`]）由
//!   [`Reassembler::evict_expired`] 淘汰。
//! - 已完成或已淘汰的 `frame_id` 进入 64 项「过期环」（[`STALE_HISTORY`]），其迟到分片返回
//!   [`InsertOutcome::Stale`] 被忽略——避免 FEC 模式下数据片先齐、随后到达的校验片或重传片
//!   在表里留下永远收不齐的幽灵条目。**因此 `frame_id` 在短时间内不得复用。**
//! - 配置的 FEC 方案对**所有帧**生效：启用后每帧的 `chunk_count` 必须等于 `k + m`；未启用时
//!   收到带 [`FLAG_PARITY`] 的片报错。校验片与数据片的标记必须与 `chunk_idx` 位置一致。
//!
//! # 优先级抢占调度（[`ChunkScheduler`]）
//!
//! 每个 lane 一条先进先出队列，`next_chunk` 每次挑**当前最高优先级**（[`ChunkLane`] 数值最小）的
//! 非空 lane 取队首帧的下一片：Control > Audio > VideoKey > Video > File。抢占粒度 = 一个
//! chunk：大视频帧发到一半时，新入队的音频/控制帧在**下一次** `next_chunk` 就被先发。同 lane
//! 内帧间 FIFO、帧内严格按 `chunk_idx` 升序（入队时排序并校验）。一帧发完自动移除。
//! 上限按 lane 独立计（backpressure）：超限拒绝新帧（[`SchedulerError::ByteLimit`] /
//! [`SchedulerError::FrameLimit`]），**不淘汰**已入队帧、也不影响其它 lane——控制/音频队列满时
//! 是丢帧还是等待由调用方决定。
//!
//! # 发送节奏（[`TokenBucket`]）
//!
//! 段级令牌桶：`rate_kbps` 是**千比特每秒**（1 kbps = 125 字节/秒），`burst_bytes` 是桶深。
//! 时间由调用方传入 `Instant`（便于 paused-time 单测，不读系统时钟）；内部用「字节·纳秒」
//! 整数定点累计，无浮点误差。额度不足时**不扣减**并返回需要等待的时长。
//!
//! # NACK（[`NackTracker`] / [`RetransmitSet`]）
//!
//! - 接收侧 [`NackTracker`]：按帧记录缺失 data chunk 集合；同一帧同一缺失至多每
//!   [`NackConfig::interval`]（默认 20 ms）上报一次；两次 [`NackFrame`] 之间至少隔
//!   [`NackConfig::min_nack_gap`]（默认 10 ms）；帧完成（[`NackTracker::on_frame_complete`]）
//!   或重传到达（[`NackTracker::note_received`]）即清除对应记录。
//! - 发送侧 [`RetransmitSet`]：给定 NACK 与仍在发送缓存里的该帧 chunk 表，返回本次该重发的
//!   chunk（去重、升序、按 `(frame_id, chunk_idx)` 限频、不存在的下标跳过）。

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use crate::fec::{FecError, FecScheme};

/// Chunk 头长度（线上布局冻结为 16 字节）。
pub const CHUNK_HEADER_LEN: usize = 16;
/// 单 datagram 总长上限，与可靠层段载荷上限（[`crate::reliable::MAX_PAYLOAD`]）对齐。
pub const MAX_DATAGRAM_BYTES: usize = crate::reliable::MAX_PAYLOAD;
/// 单个 chunk 的载荷上限：1200 - 16 = 1184 字节。
pub const MAX_CHUNK_PAYLOAD: usize = MAX_DATAGRAM_BYTES - CHUNK_HEADER_LEN;
/// 可分片帧的字节上限，复用会话帧上限（16 MiB）。
pub const MAX_CHUNKED_FRAME_BYTES: usize = crate::session::MAX_SESSION_FRAME;
/// `flags` 的 bit0：该 chunk 是 FEC 校验片。
pub const FLAG_PARITY: u8 = 0x01;
/// `flags` 中已定义的位（解析时其余位必须为 0）。
pub const FLAG_KNOWN_MASK: u8 = FLAG_PARITY;
/// 已淘汰/已完成 `frame_id` 的过期环容量（见模块文档）。
pub const STALE_HISTORY: usize = 64;
/// 在途预算里每个分片槽位的预留开销（字节，覆盖 `Option<Vec<u8>>` 槽位与少量元数据）。
pub const ENTRY_OVERHEAD_BYTES: usize = 32;

/// chunk 所属通道，同时决定调度优先级：**判别值越小优先级越高**。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum ChunkLane {
    /// 控制（输入事件、心跳、握手类消息）：最高优先级。
    Control = 0,
    /// 音频：紧随控制，延迟敏感。
    Audio = 1,
    /// 视频关键帧：允许插在普通视频帧的分片之间。
    VideoKey = 2,
    /// 普通视频帧（P 帧）。
    Video = 3,
    /// 文件块：最低优先级，可被任意其它 lane 抢占。
    File = 4,
}

impl ChunkLane {
    /// 全部 lane，按优先级从高到低排列。
    pub const ALL: [Self; 5] = [
        Self::Control,
        Self::Audio,
        Self::VideoKey,
        Self::Video,
        Self::File,
    ];
    /// lane 总数。
    pub const COUNT: usize = 5;

    /// 取线上字节值（同时是优先级序号，越小越高）。
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// 从线上字节值解析；未知值返回 `None`。
    #[must_use]
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Control),
            1 => Some(Self::Audio),
            2 => Some(Self::VideoKey),
            3 => Some(Self::Video),
            4 => Some(Self::File),
            _ => None,
        }
    }

    /// 调度优先级序号（越小越高），等价于 [`ChunkLane::as_u8`]。
    #[must_use]
    pub const fn priority(self) -> u8 {
        self as u8
    }

    /// 是否为延迟敏感 lane（Control / Audio）。
    #[must_use]
    pub const fn is_realtime(self) -> bool {
        matches!(self, Self::Control | Self::Audio)
    }
}

/// 16 字节冻结 chunk 头（大端）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChunkHeader {
    /// 帧标识。
    pub frame_id: u32,
    /// 分片下标（`0..chunk_count`）。
    pub chunk_idx: u16,
    /// 分片总数（数据 + 校验）。
    pub chunk_count: u16,
    /// 原始帧字节数（重组后按它截断）。
    pub frame_len: u32,
    /// 所属 lane。
    pub lane: ChunkLane,
    /// [`FLAG_PARITY`] 等标志位。
    pub flags: u8,
    /// 保留字段（发送恒为 0，解析忽略）。
    pub reserved: u16,
}

impl ChunkHeader {
    /// 构造头（`reserved` 置 0）。
    #[must_use]
    pub const fn new(
        frame_id: u32,
        chunk_idx: u16,
        chunk_count: u16,
        frame_len: u32,
        lane: ChunkLane,
        flags: u8,
    ) -> Self {
        Self {
            frame_id,
            chunk_idx,
            chunk_count,
            frame_len,
            lane,
            flags,
            reserved: 0,
        }
    }

    /// 是否为 FEC 校验片。
    #[must_use]
    pub const fn is_parity(&self) -> bool {
        self.flags & FLAG_PARITY != 0
    }

    /// 编码为 16 字节（大端）。
    #[must_use]
    pub fn encode(&self) -> [u8; CHUNK_HEADER_LEN] {
        let mut out = [0u8; CHUNK_HEADER_LEN];
        out[0..4].copy_from_slice(&self.frame_id.to_be_bytes());
        out[4..6].copy_from_slice(&self.chunk_idx.to_be_bytes());
        out[6..8].copy_from_slice(&self.chunk_count.to_be_bytes());
        out[8..12].copy_from_slice(&self.frame_len.to_be_bytes());
        out[12] = self.lane.as_u8();
        out[13] = self.flags;
        out[14..16].copy_from_slice(&self.reserved.to_be_bytes());
        out
    }

    /// 从字节前缀解析头（要求至少 16 字节；多余字节忽略）。
    ///
    /// # Errors
    ///
    /// - 不足 16 字节 → [`ChunkError::HeaderTooShort`]
    /// - `lane` 不在 [`ChunkLane`] 取值内 → [`ChunkError::UnknownLane`]
    /// - `flags` 含未定义位 → [`ChunkError::UnknownFlags`]
    pub fn parse(bytes: &[u8]) -> Result<Self, ChunkError> {
        if bytes.len() < CHUNK_HEADER_LEN {
            return Err(ChunkError::HeaderTooShort(bytes.len()));
        }
        let lane_raw = bytes[12];
        let lane = ChunkLane::from_u8(lane_raw).ok_or(ChunkError::UnknownLane(lane_raw))?;
        let flags = bytes[13];
        if flags & !FLAG_KNOWN_MASK != 0 {
            return Err(ChunkError::UnknownFlags(flags));
        }
        Ok(Self {
            frame_id: read_u32(bytes, 0),
            chunk_idx: read_u16(bytes, 4),
            chunk_count: read_u16(bytes, 6),
            frame_len: read_u32(bytes, 8),
            lane,
            flags,
            reserved: read_u16(bytes, 14),
        })
    }
}

/// 大端读 u32（调用方已保证区间在界内；越界按 0 处理，不 panic）。
fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    let mut buf = [0u8; 4];
    if let Some(src) = bytes.get(offset..offset + 4) {
        buf.copy_from_slice(src);
    }
    u32::from_be_bytes(buf)
}

/// 大端读 u16（调用方已保证区间在界内；越界按 0 处理，不 panic）。
fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    let mut buf = [0u8; 2];
    if let Some(src) = bytes.get(offset..offset + 2) {
        buf.copy_from_slice(src);
    }
    u16::from_be_bytes(buf)
}

/// 头 + 载荷的一个分片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// 16 字节头。
    pub header: ChunkHeader,
    /// 载荷（非空、≤ [`MAX_CHUNK_PAYLOAD`]）。
    pub payload: Vec<u8>,
}

impl Chunk {
    /// 编码为完整 datagram（16 字节头 + 载荷）。
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(CHUNK_HEADER_LEN + self.payload.len());
        out.extend_from_slice(&self.header.encode());
        out.extend_from_slice(&self.payload);
        out
    }

    /// datagram 编码后的字节数（16 + 载荷长度）。
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        CHUNK_HEADER_LEN + self.payload.len()
    }

    /// 从完整 datagram 解码（头 + 载荷）；校验头合法、载荷非空且不超上限。
    ///
    /// # Errors
    ///
    /// - 头非法 → 见 [`ChunkHeader::parse`]
    /// - 载荷为空 → [`ChunkError::EmptyPayload`]
    /// - 载荷超过 1184 字节 → [`ChunkError::PayloadTooLong`]
    pub fn decode(datagram: &[u8]) -> Result<Self, ChunkError> {
        let header = ChunkHeader::parse(datagram)?;
        let payload = datagram.get(CHUNK_HEADER_LEN..).unwrap_or(&[]);
        if payload.is_empty() {
            return Err(ChunkError::EmptyPayload);
        }
        if payload.len() > MAX_CHUNK_PAYLOAD {
            return Err(ChunkError::PayloadTooLong {
                len: payload.len(),
                max: MAX_CHUNK_PAYLOAD,
            });
        }
        Ok(Self {
            header,
            payload: payload.to_vec(),
        })
    }
}

/// 分片/重组/调度层的结构化错误（不 panic）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChunkError {
    /// 报文不足 16 字节，或没有完整头。
    #[error("chunk 报文过短：{0} 字节（至少需要 16 字节头）")]
    HeaderTooShort(usize),
    /// `lane` 字节不在 [`ChunkLane`] 取值内。
    #[error("未知 lane 值：{0}")]
    UnknownLane(u8),
    /// `flags` 含未定义位。
    #[error("未知 flags 位：0x{0:02x}")]
    UnknownFlags(u8),
    /// 载荷长度超过 1184 字节（datagram 总长超过 1200）。
    #[error("chunk 载荷过长：{len} 字节（上限 {max} 字节）")]
    PayloadTooLong {
        /// 实际长度。
        len: usize,
        /// 允许的上限。
        max: usize,
    },
    /// 载荷为空（合法 chunk 的载荷至少 1 字节）。
    #[error("chunk 载荷为空")]
    EmptyPayload,
    /// `chunk_count == 0`。
    #[error("chunk_count 为 0")]
    ZeroChunkCount,
    /// `chunk_idx >= chunk_count`。
    #[error("chunk_idx {idx} 越界（chunk_count={count}）")]
    IndexOutOfRange {
        /// 越界下标。
        idx: u16,
        /// 分片总数。
        count: u16,
    },
    /// `frame_len == 0`。
    #[error("frame_len 为 0")]
    ZeroFrameLen,
    /// `frame_len` 超过 [`MAX_CHUNKED_FRAME_BYTES`]。
    #[error("frame_len {len} 超过上限 {max}")]
    FrameTooLarge {
        /// 声明的帧长度。
        len: usize,
        /// 允许的上限。
        max: usize,
    },
    /// `chunk_count` 无法由 `frame_len` 合理推出（数据片数必须在
    /// `ceil(frame_len / 1184) ..= frame_len` 之内）。
    #[error("chunk_count={chunk_count} 与 frame_len={frame_len} 不相容")]
    ChunkCountMismatch {
        /// 头里的分片总数。
        chunk_count: u16,
        /// 头里的帧长度。
        frame_len: usize,
    },
    /// 载荷长度不是该分片位置的规范长度（被截断/拼接/伪造）。
    #[error("chunk 载荷长度不符：chunk {chunk_idx} 为 {actual} 字节，期望 {expected} 字节")]
    PayloadLengthMismatch {
        /// 分片下标。
        chunk_idx: u16,
        /// 规范长度。
        expected: usize,
        /// 实际长度。
        actual: usize,
    },
    /// 未启用 FEC 却收到带 [`FLAG_PARITY`] 的 chunk。
    #[error("未启用 FEC 却收到 parity 标记的 chunk（idx={chunk_idx}）")]
    UnexpectedParity {
        /// 分片下标。
        chunk_idx: u16,
    },
    /// [`FLAG_PARITY`] 与 `chunk_idx` 所处区间（数据区/校验区）不一致。
    #[error("parity 标记与 chunk_idx={chunk_idx} 的位置不符")]
    ParityFlagMismatch {
        /// 分片下标。
        chunk_idx: u16,
    },
    /// `chunk_count` 与重组器配置的 FEC 方案不符。
    #[error("chunk_count={chunk_count} 与 FEC 方案不符（期望 {expected}）")]
    FecPlanMismatch {
        /// 头里的分片总数。
        chunk_count: u16,
        /// 方案要求的总分片数 `k + m`。
        expected: usize,
    },
    /// 同一 `frame_id` 的 `chunk_count` / `frame_len` / `lane` 与在途条目不一致。
    #[error("同一 frame_id={frame_id} 的 chunk 元数据不一致")]
    InconsistentFrame {
        /// 冲突的帧标识。
        frame_id: u32,
    },
    /// [`split_frame`] 启用 FEC 时数据分片数与方案不符。
    #[error(
        "帧 {frame_len} 字节需 {data_chunks} 个数据分片，与 FEC 方案的 data_shards={scheme_data}（parity={scheme_parity}）不符"
    )]
    FecShardMismatch {
        /// 帧字节数。
        frame_len: usize,
        /// 帧实际需要的数据分片数。
        data_chunks: usize,
        /// 方案的 `data_shards`。
        scheme_data: u8,
        /// 方案的 `parity_shards`。
        scheme_parity: u8,
    },
    /// 分片总数超过 `u16::MAX`。
    #[error("分片总数 {chunk_count} 超过 u16 上限")]
    TooManyChunks {
        /// 期望的分片总数。
        chunk_count: usize,
    },
    /// [`split_frame`] 收到空帧。
    #[error("帧数据为空")]
    EmptyFrame,
    /// 重组器构造参数非法。
    #[error("重组器配置非法：{0}")]
    InvalidConfig(&'static str),
    /// 单帧预留预算已超过在途总预算，该帧永远无法被接受。
    #[error("单帧预算 {needed} 字节超过在途总预算 {limit} 字节")]
    InflightBudgetTooSmall {
        /// 该帧需要的预留字节数。
        needed: usize,
        /// 配置的在途总预算。
        limit: usize,
    },
    /// 底层 FEC 编解码错误。
    #[error("FEC 编解码失败：{0}")]
    Fec(#[from] FecError),
}

/// 帧切成数据分片后需要的数据片数 `ceil(frame_len / 1184)`；空帧返回 0。
#[must_use]
pub fn data_chunk_count(frame_len: usize) -> usize {
    frame_len.div_ceil(MAX_CHUNK_PAYLOAD)
}

/// 把一帧字节切成 [`Chunk`] 列表（数据片，必要时追加 FEC 校验片）。
///
/// - 不带 `fec`：顺序切 ≤1184 字节的片，末片可短；`chunk_count = 片数`，`flags = 0`。
/// - 带 `fec`：要求 `fec.data_shards() == ceil(bytes.len() / 1184)`；所有片（含末片）零填充至
///   `shard_len = min(bytes.len(), 1184)`，校验片追加在后、`chunk_idx` 接续数据片、
///   `flags = FLAG_PARITY`。重组后按 `frame_len` 截断。
///
/// # Errors
///
/// - `bytes` 为空 → [`ChunkError::EmptyFrame`]
/// - `bytes.len() > MAX_CHUNKED_FRAME_BYTES` → [`ChunkError::FrameTooLarge`]
/// - 带 FEC 但数据片数与方案不符 → [`ChunkError::FecShardMismatch`]
/// - 分片总数超 `u16::MAX` → [`ChunkError::TooManyChunks`]
/// - FEC 编码失败 → [`ChunkError::Fec`]
pub fn split_frame(
    frame_id: u32,
    lane: ChunkLane,
    bytes: &[u8],
    fec: Option<FecScheme>,
) -> Result<Vec<Chunk>, ChunkError> {
    if bytes.is_empty() {
        return Err(ChunkError::EmptyFrame);
    }
    if bytes.len() > MAX_CHUNKED_FRAME_BYTES {
        return Err(ChunkError::FrameTooLarge {
            len: bytes.len(),
            max: MAX_CHUNKED_FRAME_BYTES,
        });
    }
    let frame_len = u32::try_from(bytes.len()).map_err(|_| ChunkError::FrameTooLarge {
        len: bytes.len(),
        max: MAX_CHUNKED_FRAME_BYTES,
    })?;
    let data_chunks = data_chunk_count(bytes.len());
    let parity_chunks = match fec {
        Some(scheme) => {
            if usize::from(scheme.data_shards()) != data_chunks {
                return Err(ChunkError::FecShardMismatch {
                    frame_len: bytes.len(),
                    data_chunks,
                    scheme_data: scheme.data_shards(),
                    scheme_parity: scheme.parity_shards(),
                });
            }
            usize::from(scheme.parity_shards())
        }
        None => 0,
    };
    let total = data_chunks + parity_chunks;
    let chunk_count =
        u16::try_from(total).map_err(|_| ChunkError::TooManyChunks { chunk_count: total })?;
    // FEC 要求等长：所有数据片（含末片）零填充到 shard_len。
    let shard_len = bytes.len().min(MAX_CHUNK_PAYLOAD);
    let mut chunks = Vec::with_capacity(total);
    for (idx, part) in bytes.chunks(MAX_CHUNK_PAYLOAD).enumerate() {
        let mut payload = part.to_vec();
        if fec.is_some() && payload.len() < shard_len {
            payload.resize(shard_len, 0);
        }
        let chunk_idx =
            u16::try_from(idx).map_err(|_| ChunkError::TooManyChunks { chunk_count: total })?;
        chunks.push(Chunk {
            header: ChunkHeader::new(frame_id, chunk_idx, chunk_count, frame_len, lane, 0),
            payload,
        });
    }
    if let Some(scheme) = fec {
        let parity = {
            let slices: Vec<&[u8]> = chunks.iter().map(|c| c.payload.as_slice()).collect();
            scheme.encode(&slices)?
        };
        for (p, payload) in parity.into_iter().enumerate() {
            let chunk_idx = u16::try_from(data_chunks + p)
                .map_err(|_| ChunkError::TooManyChunks { chunk_count: total })?;
            chunks.push(Chunk {
                header: ChunkHeader::new(
                    frame_id,
                    chunk_idx,
                    chunk_count,
                    frame_len,
                    lane,
                    FLAG_PARITY,
                ),
                payload,
            });
        }
    }
    Ok(chunks)
}

/// 通过防御校验后的分片计划（供 [`Reassembler`] 使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChunkPlan {
    /// 原始帧字节数。
    frame_len: usize,
    /// 数据片数量（不带 FEC 时等于 `chunk_count`；带 FEC 时等于方案的 `data_shards`）。
    data_count: usize,
}

/// 校验单个 chunk 的头与载荷长度（不分配内存），返回解析出的计划。
fn validate_chunk(
    hdr: &ChunkHeader,
    payload_len: usize,
    fec: Option<FecScheme>,
) -> Result<ChunkPlan, ChunkError> {
    let count = usize::from(hdr.chunk_count);
    let idx = usize::from(hdr.chunk_idx);
    if count == 0 {
        return Err(ChunkError::ZeroChunkCount);
    }
    if idx >= count {
        return Err(ChunkError::IndexOutOfRange {
            idx: hdr.chunk_idx,
            count: hdr.chunk_count,
        });
    }
    let frame_len = usize::try_from(hdr.frame_len).unwrap_or(usize::MAX);
    if frame_len == 0 {
        return Err(ChunkError::ZeroFrameLen);
    }
    if frame_len > MAX_CHUNKED_FRAME_BYTES {
        return Err(ChunkError::FrameTooLarge {
            len: frame_len,
            max: MAX_CHUNKED_FRAME_BYTES,
        });
    }
    let is_parity = hdr.is_parity();
    let data_count = if let Some(scheme) = fec {
        let expected = scheme.total_shards();
        if count != expected {
            return Err(ChunkError::FecPlanMismatch {
                chunk_count: hdr.chunk_count,
                expected,
            });
        }
        usize::from(scheme.data_shards())
    } else {
        if is_parity {
            return Err(ChunkError::UnexpectedParity {
                chunk_idx: hdr.chunk_idx,
            });
        }
        count
    };
    // 校验片必须落在 [data_count, count)，数据片必须落在 [0, data_count)。
    if is_parity != (idx >= data_count) {
        return Err(ChunkError::ParityFlagMismatch {
            chunk_idx: hdr.chunk_idx,
        });
    }
    // 数据片数必须与 frame_len 相容：每片 1..=1184 字节（FEC 模式还要求片数 == ceil(len/1184)）。
    let min_data = data_chunk_count(frame_len);
    if data_count < min_data || data_count > frame_len {
        return Err(ChunkError::ChunkCountMismatch {
            chunk_count: hdr.chunk_count,
            frame_len,
        });
    }
    // 规范载荷长度：无 FEC 时末片可短；有 FEC 时所有片等长 = min(frame_len, 1184)。
    let expected_payload = if fec.is_some() || is_parity {
        frame_len.min(MAX_CHUNK_PAYLOAD)
    } else {
        frame_len
            .saturating_sub(idx.saturating_mul(MAX_CHUNK_PAYLOAD))
            .min(MAX_CHUNK_PAYLOAD)
    };
    if payload_len == 0 {
        return Err(ChunkError::EmptyPayload);
    }
    if payload_len > MAX_CHUNK_PAYLOAD {
        return Err(ChunkError::PayloadTooLong {
            len: payload_len,
            max: MAX_CHUNK_PAYLOAD,
        });
    }
    if payload_len != expected_payload {
        return Err(ChunkError::PayloadLengthMismatch {
            chunk_idx: hdr.chunk_idx,
            expected: expected_payload,
            actual: payload_len,
        });
    }
    Ok(ChunkPlan {
        frame_len,
        data_count,
    })
}

// ============================================================================
// 重组
// ============================================================================

/// [`Reassembler`] 配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReassemblerConfig {
    /// 同时最多在途的帧数（硬上界，超限淘汰最旧帧）。必须 ≥ 1。
    pub max_inflight_frames: usize,
    /// 在途帧预留字节总预算（硬上界，按 `frame_len + chunk_count × 32` 计）。必须 ≥ 1。
    pub max_inflight_bytes: usize,
    /// 帧超时：自**首片到达**起算，超过此时长由 [`Reassembler::evict_expired`] 淘汰。
    pub frame_timeout: Duration,
    /// 帧内 FEC 方案（`None` 表示所有帧都不带校验片）。
    pub fec: Option<FecScheme>,
}

impl Default for ReassemblerConfig {
    fn default() -> Self {
        Self {
            max_inflight_frames: 64,
            max_inflight_bytes: 32 * 1024 * 1024,
            frame_timeout: Duration::from_millis(500),
            fec: None,
        }
    }
}

/// 帧被淘汰的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EvictReason {
    /// 超过 [`ReassemblerConfig::frame_timeout`]。
    Timeout,
    /// 在途帧数达到 [`ReassemblerConfig::max_inflight_frames`]，为该帧腾位。
    FrameLimit,
    /// 在途字节预算达到 [`ReassemblerConfig::max_inflight_bytes`]，为该帧腾位。
    ByteLimit,
}

/// 被淘汰的在途帧（上层可据此对视频帧请求关键帧）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EvictedFrame {
    /// 被淘汰的帧标识。
    pub frame_id: u32,
    /// 该帧的 lane。
    pub lane: ChunkLane,
    /// 淘汰原因。
    pub reason: EvictReason,
}

/// 收齐（或经 FEC 恢复）后重组出的完整帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReassembledFrame {
    /// 帧标识。
    pub frame_id: u32,
    /// 所属 lane。
    pub lane: ChunkLane,
    /// 完整帧字节（长度恰为 `frame_len`）。
    pub bytes: Vec<u8>,
}

/// [`Reassembler::insert`] 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsertOutcome {
    /// 已存入，帧仍缺分片（在途）。
    Stored,
    /// 收齐全部数据片，帧完成。
    Complete(ReassembledFrame),
    /// 数据片原本缺失，经帧内 FEC 本地恢复后帧完成（无需等重传）。
    Recovered(ReassembledFrame),
    /// 该分片此前已收到（在途帧内重复），忽略。
    Duplicate,
    /// 迟到的分片：所属 `frame_id` 已完成或被淘汰（在过期环内），忽略。
    Stale,
}

/// 在途帧条目。
struct FrameEntry {
    frame_id: u32,
    lane: ChunkLane,
    chunk_count: u16,
    frame_len: u32,
    data_count: usize,
    /// 全局单调递增的到达序号（用于「淘汰最旧」）。
    seq: u64,
    created_at: Instant,
    /// 槽位表：长度 = `chunk_count`，下标与 `chunk_idx` 一致。
    shards: Vec<Option<Vec<u8>>>,
    /// 已收到的分片数（数据 + 校验）。
    received: usize,
    /// 已收到的载荷字节总数（仅观测）。
    stored_bytes: usize,
    /// 在途预算占用。
    reserved: usize,
}

/// 单次写入分片后的内部步骤。
enum EntryStep {
    Stored,
    Duplicate,
    Complete(ReassembledFrame),
    Recovered(ReassembledFrame),
    FecFailed(FecError),
}

impl FrameEntry {
    /// 写入一个分片并推进完成/FEC 恢复状态机（调用前已通过 [`validate_chunk`]）。
    fn insert_shard(&mut self, idx: usize, payload: &[u8], fec: Option<FecScheme>) -> EntryStep {
        let Some(slot) = self.shards.get_mut(idx) else {
            // 不可达：validate_chunk 已保证 idx < chunk_count == shards.len()。
            return EntryStep::Duplicate;
        };
        if slot.is_some() {
            return EntryStep::Duplicate;
        }
        *slot = Some(payload.to_vec());
        self.stored_bytes = self.stored_bytes.saturating_add(payload.len());
        self.received += 1;

        let all_data = self
            .shards
            .iter()
            .take(self.data_count)
            .all(Option::is_some);
        if all_data {
            return EntryStep::Complete(self.assemble());
        }
        if let Some(scheme) = fec {
            // 缺失总分片数 = chunk_count - received ≤ m ⇔ received ≥ data_count。
            if self.received >= self.data_count {
                return match scheme.recover(&mut self.shards) {
                    Ok(_) => EntryStep::Recovered(self.assemble()),
                    Err(err) => EntryStep::FecFailed(err),
                };
            }
        }
        EntryStep::Stored
    }

    /// 拼出完整帧：多数据片时把各片拷进一个连续 `Vec`（整帧一次拷贝）；单数据片时直接把该片
    /// `Vec` move 出来（≤1184 字节的小帧零拷贝），并按 `frame_len` 截断。
    fn assemble(&mut self) -> ReassembledFrame {
        let frame_len = usize::try_from(self.frame_len).unwrap_or(0);
        let bytes = if self.data_count == 1 {
            let mut bytes = self
                .shards
                .first_mut()
                .and_then(Option::take)
                .unwrap_or_default();
            bytes.truncate(frame_len);
            bytes
        } else {
            let mut bytes = Vec::with_capacity(frame_len.min(MAX_CHUNKED_FRAME_BYTES));
            for shard in self.shards.iter().take(self.data_count).flatten() {
                bytes.extend_from_slice(shard);
            }
            bytes.truncate(frame_len);
            bytes
        };
        ReassembledFrame {
            frame_id: self.frame_id,
            lane: self.lane,
            bytes,
        }
    }
}

/// 已淘汰/已完成 `frame_id` 的过期环（LRU 去重，容量 [`STALE_HISTORY`]）。
struct StaleRing {
    ids: VecDeque<u32>,
    capacity: usize,
}

impl StaleRing {
    fn new(capacity: usize) -> Self {
        Self {
            ids: VecDeque::with_capacity(capacity.min(256)),
            capacity,
        }
    }

    /// 标记 `frame_id` 过期（已在环内则移到最新）。
    fn mark(&mut self, frame_id: u32) {
        if self.capacity == 0 {
            return;
        }
        if let Some(pos) = self.ids.iter().position(|&id| id == frame_id) {
            self.ids.remove(pos);
        }
        self.ids.push_back(frame_id);
        while self.ids.len() > self.capacity {
            self.ids.pop_front();
        }
    }

    fn contains(&self, frame_id: u32) -> bool {
        self.ids.contains(&frame_id)
    }
}

/// 帧重组器：乱序收集分片、FEC 本地恢复、超时与在途上界淘汰。
///
/// 使用顺序：
/// 1. [`Reassembler::new`] 传入 [`ReassemblerConfig`]；
/// 2. 每收到一个 datagram 调 [`Reassembler::insert_datagram`]（或已解析头时调 [`Reassembler::insert`]）；
/// 3. 周期性调 [`Reassembler::evict_expired`] 回收超时帧，调 [`Reassembler::take_evicted`] 取走
///    插入时触发上界淘汰的帧（[`EvictedFrame`]）；
/// 4. 对仍在途的帧用 [`Reassembler::missing_chunks`] 取缺失数据片，喂给 `NackTracker`。
pub struct Reassembler {
    config: ReassemblerConfig,
    frames: BTreeMap<u32, FrameEntry>,
    reserved_bytes: usize,
    next_seq: u64,
    pending_evicted: Vec<EvictedFrame>,
    stale: StaleRing,
}

impl Reassembler {
    /// 按配置构造重组器。
    ///
    /// # Errors
    ///
    /// `max_inflight_frames == 0` 或 `max_inflight_bytes == 0` 时返回
    /// [`ChunkError::InvalidConfig`]。
    pub fn new(config: ReassemblerConfig) -> Result<Self, ChunkError> {
        if config.max_inflight_frames == 0 {
            return Err(ChunkError::InvalidConfig("max_inflight_frames 必须 ≥ 1"));
        }
        if config.max_inflight_bytes == 0 {
            return Err(ChunkError::InvalidConfig("max_inflight_bytes 必须 ≥ 1"));
        }
        Ok(Self {
            config,
            frames: BTreeMap::new(),
            reserved_bytes: 0,
            next_seq: 0,
            pending_evicted: Vec::new(),
            stale: StaleRing::new(STALE_HISTORY),
        })
    }

    /// 当前配置。
    #[must_use]
    pub fn config(&self) -> &ReassemblerConfig {
        &self.config
    }

    /// 写入一个分片（已解析的头 + 载荷）。
    ///
    /// 返回 [`InsertOutcome::Complete`] / [`InsertOutcome::Recovered`] 时该帧已从在途表移除，
    /// 其预算同时释放。插入时若触发硬上界，被淘汰的旧帧不在返回值里，用
    /// [`Reassembler::take_evicted`] 取走。
    ///
    /// # Errors
    ///
    /// 头部/载荷不合法（见 [`ChunkError`]）、同一 `frame_id` 元数据不一致
    /// （[`ChunkError::InconsistentFrame`]）、单帧预算超过总预算
    /// （[`ChunkError::InflightBudgetTooSmall`]）、或 FEC 恢复失败（[`ChunkError::Fec`]）。
    /// 任何 `Err` 都不会让重组器进入不一致状态。
    pub fn insert(
        &mut self,
        hdr: &ChunkHeader,
        payload: &[u8],
        now: Instant,
    ) -> Result<InsertOutcome, ChunkError> {
        let plan = validate_chunk(hdr, payload.len(), self.config.fec)?;
        let frame_id = hdr.frame_id;
        let idx = usize::from(hdr.chunk_idx);

        if let Some(entry) = self.frames.get(&frame_id) {
            if entry.chunk_count != hdr.chunk_count
                || entry.frame_len != hdr.frame_len
                || entry.lane != hdr.lane
            {
                return Err(ChunkError::InconsistentFrame { frame_id });
            }
        } else if self.stale.contains(frame_id) {
            return Ok(InsertOutcome::Stale);
        } else {
            let chunk_count = usize::from(hdr.chunk_count);
            let reserved = plan
                .frame_len
                .saturating_add(chunk_count.saturating_mul(ENTRY_OVERHEAD_BYTES));
            let evicted = self.make_room(reserved)?;
            for ev in &evicted {
                self.stale.mark(ev.frame_id);
            }
            self.pending_evicted.extend(evicted);
            self.next_seq = self.next_seq.wrapping_add(1);
            let entry = FrameEntry {
                frame_id,
                lane: hdr.lane,
                chunk_count: hdr.chunk_count,
                frame_len: hdr.frame_len,
                data_count: plan.data_count,
                seq: self.next_seq,
                created_at: now,
                shards: vec![None; chunk_count],
                received: 0,
                stored_bytes: 0,
                reserved,
            };
            self.reserved_bytes = self.reserved_bytes.saturating_add(reserved);
            self.frames.insert(frame_id, entry);
        }

        let Some(entry) = self.frames.get_mut(&frame_id) else {
            return Err(ChunkError::InconsistentFrame { frame_id });
        };
        let step = entry.insert_shard(idx, payload, self.config.fec);
        let outcome = match step {
            EntryStep::Stored => InsertOutcome::Stored,
            EntryStep::Duplicate => InsertOutcome::Duplicate,
            EntryStep::Complete(frame) => InsertOutcome::Complete(frame),
            EntryStep::Recovered(frame) => InsertOutcome::Recovered(frame),
            EntryStep::FecFailed(err) => return Err(ChunkError::Fec(err)),
        };
        if matches!(
            &outcome,
            InsertOutcome::Complete(_) | InsertOutcome::Recovered(_)
        ) {
            if let Some(entry) = self.frames.remove(&frame_id) {
                self.reserved_bytes = self.reserved_bytes.saturating_sub(entry.reserved);
            }
            self.stale.mark(frame_id);
        }
        Ok(outcome)
    }

    /// 解析一个完整 datagram（16 字节头 + 载荷）并写入。
    ///
    /// # Errors
    ///
    /// 同 [`Reassembler::insert`]，外加头解析错误（[`ChunkHeader::parse`]）。
    pub fn insert_datagram(
        &mut self,
        datagram: &[u8],
        now: Instant,
    ) -> Result<InsertOutcome, ChunkError> {
        let hdr = ChunkHeader::parse(datagram)?;
        let payload = datagram.get(CHUNK_HEADER_LEN..).unwrap_or(&[]);
        self.insert(&hdr, payload, now)
    }

    /// 为即将新建的在途帧腾出空间：按到达顺序淘汰最旧帧，返回被淘汰者。
    fn make_room(&mut self, reserved: usize) -> Result<Vec<EvictedFrame>, ChunkError> {
        let limit = self.config.max_inflight_bytes;
        if reserved > limit {
            return Err(ChunkError::InflightBudgetTooSmall {
                needed: reserved,
                limit,
            });
        }
        let mut evicted = Vec::new();
        while !self.frames.is_empty()
            && (self.frames.len() >= self.config.max_inflight_frames
                || self.reserved_bytes.saturating_add(reserved) > limit)
        {
            let by_frames = self.frames.len() >= self.config.max_inflight_frames;
            let oldest = self
                .frames
                .values()
                .min_by_key(|entry| entry.seq)
                .map(|entry| entry.frame_id);
            let Some(oldest_id) = oldest else {
                break;
            };
            if let Some(entry) = self.frames.remove(&oldest_id) {
                self.reserved_bytes = self.reserved_bytes.saturating_sub(entry.reserved);
                evicted.push(EvictedFrame {
                    frame_id: entry.frame_id,
                    lane: entry.lane,
                    reason: if by_frames {
                        EvictReason::FrameLimit
                    } else {
                        EvictReason::ByteLimit
                    },
                });
            }
        }
        Ok(evicted)
    }

    /// 取走自上次调用以来因硬上界（[`EvictReason::FrameLimit`] / [`EvictReason::ByteLimit`]）
    /// 被淘汰的帧（按淘汰顺序）。
    pub fn take_evicted(&mut self) -> Vec<EvictedFrame> {
        std::mem::take(&mut self.pending_evicted)
    }

    /// 淘汰所有自首片到达起已超时（`>= frame_timeout`）的在途帧，按到达顺序返回。
    pub fn evict_expired(&mut self, now: Instant) -> Vec<EvictedFrame> {
        let timeout = self.config.frame_timeout;
        let mut expired: Vec<(u64, u32)> = self
            .frames
            .values()
            .filter(|entry| now.saturating_duration_since(entry.created_at) >= timeout)
            .map(|entry| (entry.seq, entry.frame_id))
            .collect();
        expired.sort_unstable();
        let mut evicted = Vec::with_capacity(expired.len());
        for (_, frame_id) in expired {
            if let Some(entry) = self.frames.remove(&frame_id) {
                self.reserved_bytes = self.reserved_bytes.saturating_sub(entry.reserved);
                evicted.push(EvictedFrame {
                    frame_id,
                    lane: entry.lane,
                    reason: EvictReason::Timeout,
                });
                self.stale.mark(frame_id);
            }
        }
        evicted
    }

    /// 某在途帧缺失的**数据片**下标（升序）；未知/已完成帧返回空 `Vec`。
    #[must_use]
    pub fn missing_chunks(&self, frame_id: u32) -> Vec<u16> {
        let Some(entry) = self.frames.get(&frame_id) else {
            return Vec::new();
        };
        (0..entry.data_count)
            .filter(|&i| entry.shards.get(i).is_some_and(Option::is_none))
            .filter_map(|i| u16::try_from(i).ok())
            .collect()
    }

    /// 该 `frame_id` 是否有在途条目。
    #[must_use]
    pub fn contains(&self, frame_id: u32) -> bool {
        self.frames.contains_key(&frame_id)
    }

    /// 在途帧数。
    #[must_use]
    pub fn pending_frames(&self) -> usize {
        self.frames.len()
    }

    /// 在途帧的 `frame_id`（升序）。
    #[must_use]
    pub fn pending_frame_ids(&self) -> Vec<u32> {
        self.frames.keys().copied().collect()
    }

    /// 在途预算已占用字节数（每帧 `frame_len + chunk_count × 32`）。
    #[must_use]
    pub fn reserved_bytes(&self) -> usize {
        self.reserved_bytes
    }

    /// 在途帧已实际收到的载荷字节总数（仅观测）。
    #[must_use]
    pub fn stored_bytes(&self) -> usize {
        self.frames.values().map(|entry| entry.stored_bytes).sum()
    }
}

// ============================================================================
// 优先级抢占调度
// ============================================================================

/// [`ChunkScheduler`] 的每 lane 上限（背压阈值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerLimits {
    /// 单 lane 排队载荷字节上限（未发出的 chunk 载荷之和）。
    pub max_queued_bytes: usize,
    /// 单 lane 排队帧数上限（至少还有一片未发出的帧）。
    pub max_queued_frames: usize,
}

impl SchedulerLimits {
    /// 无界（不背压）。
    #[must_use]
    pub const fn unlimited() -> Self {
        Self {
            max_queued_bytes: usize::MAX,
            max_queued_frames: usize::MAX,
        }
    }
}

/// [`ChunkScheduler::enqueue_frame`] 的结构化错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SchedulerError {
    /// 传入的 chunk 列表为空。
    #[error("帧不含任何 chunk")]
    EmptyFrame,
    /// 同一帧的 chunk 的 `frame_id` 或 `lane` 不一致。
    #[error("同一帧的 chunk frame_id / lane 不一致")]
    InconsistentFrame,
    /// 同一帧内出现重复的 `chunk_idx`。
    #[error("同一帧存在重复 chunk_idx：{0}")]
    DuplicateChunkIndex(u16),
    /// 单个 chunk 载荷非法（空或超长）。
    #[error("chunk 载荷非法：{0}")]
    InvalidChunk(#[from] ChunkError),
    /// 该 lane 排队字节数超限（背压：整帧被拒绝，队列不变）。
    #[error("队列字节数超限：需要 {needed} 字节，上限 {limit} 字节")]
    ByteLimit {
        /// 若接受该帧，该 lane 的排队字节数。
        needed: usize,
        /// 配置上限。
        limit: usize,
    },
    /// 该 lane 排队帧数超限（背压：整帧被拒绝，队列不变）。
    #[error("队列帧数超限：上限 {limit} 帧")]
    FrameLimit {
        /// 配置上限。
        limit: usize,
    },
}

/// 一帧的待发队列条目。
struct QueuedFrame {
    chunks: Vec<Chunk>,
    /// 下一个待发 chunk 在 `chunks` 里的下标（`chunks` 已按 `chunk_idx` 升序）。
    next: usize,
    remaining_bytes: usize,
    remaining_chunks: usize,
}

/// 单 lane 的 FIFO 队列与计数。
#[derive(Default)]
struct LaneQueue {
    frames: VecDeque<QueuedFrame>,
    queued_bytes: usize,
    queued_chunks: usize,
    /// 至少还有一片未发出的帧数（已发完但尚未弹出的队首不计）。
    active_frames: usize,
}

/// 发送侧优先级抢占调度器：按 lane 严格优先、同 lane FIFO、帧内按 `chunk_idx` 顺序出队。
///
/// `next_chunk` 每次只出一个 chunk，所以抢占粒度就是一个 chunk：大视频帧发到一半时，
/// 新入队的 Control/Audio/VideoKey 帧在下一次 `next_chunk` 立即先发；高优先级 lane 清空后
/// 自动回到被打断的大帧继续下一片。一帧的全部 chunk 出队后自动移除。
pub struct ChunkScheduler {
    limits: SchedulerLimits,
    lanes: [LaneQueue; ChunkLane::COUNT],
    total_bytes: usize,
    total_chunks: usize,
    total_active_frames: usize,
}

impl Default for ChunkScheduler {
    fn default() -> Self {
        Self::unbounded()
    }
}

impl ChunkScheduler {
    /// 无界调度器（不做背压）。
    #[must_use]
    pub fn unbounded() -> Self {
        Self::with_limits(SchedulerLimits::unlimited())
    }

    /// 带每 lane 上限（背压）的调度器。
    #[must_use]
    pub fn with_limits(limits: SchedulerLimits) -> Self {
        Self {
            limits,
            lanes: std::array::from_fn(|_| LaneQueue::default()),
            total_bytes: 0,
            total_chunks: 0,
            total_active_frames: 0,
        }
    }

    /// 当前上限配置。
    #[must_use]
    pub const fn limits(&self) -> SchedulerLimits {
        self.limits
    }

    /// 整帧入队（chunk 列表会被按 `chunk_idx` 升序排序；lane 取首片）。
    ///
    /// 校验：列表非空、所有 chunk 的 `frame_id` 与 `lane` 一致、无重复 `chunk_idx`、载荷
    /// 非空且 ≤ [`MAX_CHUNK_PAYLOAD`]。上限按 lane 独立计：超限时整帧拒绝（队列不变）并返回
    /// 背压错误，由调用方决定丢帧或稍后重试；不会淘汰已入队的帧，也不影响其它 lane。
    ///
    /// # Errors
    ///
    /// 见 [`SchedulerError`]：`EmptyFrame`、`InconsistentFrame`、`DuplicateChunkIndex`、
    /// `InvalidChunk`、`ByteLimit`、`FrameLimit`。
    pub fn enqueue_frame(&mut self, mut chunks: Vec<Chunk>) -> Result<(), SchedulerError> {
        let Some(first) = chunks.first() else {
            return Err(SchedulerError::EmptyFrame);
        };
        let lane = first.header.lane;
        let frame_id = first.header.frame_id;
        let mut bytes = 0usize;
        for chunk in &chunks {
            if chunk.header.lane != lane || chunk.header.frame_id != frame_id {
                return Err(SchedulerError::InconsistentFrame);
            }
            if chunk.payload.is_empty() {
                return Err(SchedulerError::InvalidChunk(ChunkError::EmptyPayload));
            }
            if chunk.payload.len() > MAX_CHUNK_PAYLOAD {
                return Err(SchedulerError::InvalidChunk(ChunkError::PayloadTooLong {
                    len: chunk.payload.len(),
                    max: MAX_CHUNK_PAYLOAD,
                }));
            }
            bytes = bytes.saturating_add(chunk.payload.len());
        }
        chunks.sort_by_key(|chunk| chunk.header.chunk_idx);
        for pair in chunks.windows(2) {
            if let [a, b] = pair {
                if a.header.chunk_idx == b.header.chunk_idx {
                    return Err(SchedulerError::DuplicateChunkIndex(a.header.chunk_idx));
                }
            }
        }
        let lane_idx = usize::from(lane.as_u8());
        let Some(queue) = self.lanes.get(lane_idx) else {
            return Err(SchedulerError::InconsistentFrame);
        };
        let needed = queue.queued_bytes.saturating_add(bytes);
        if needed > self.limits.max_queued_bytes {
            return Err(SchedulerError::ByteLimit {
                needed,
                limit: self.limits.max_queued_bytes,
            });
        }
        if queue.active_frames.saturating_add(1) > self.limits.max_queued_frames {
            return Err(SchedulerError::FrameLimit {
                limit: self.limits.max_queued_frames,
            });
        }
        let Some(queue) = self.lanes.get_mut(lane_idx) else {
            return Err(SchedulerError::InconsistentFrame);
        };
        let chunk_len = chunks.len();
        queue.frames.push_back(QueuedFrame {
            chunks,
            next: 0,
            remaining_bytes: bytes,
            remaining_chunks: chunk_len,
        });
        queue.queued_bytes = needed;
        queue.queued_chunks = queue.queued_chunks.saturating_add(chunk_len);
        queue.active_frames = queue.active_frames.saturating_add(1);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.total_chunks = self.total_chunks.saturating_add(chunk_len);
        self.total_active_frames = self.total_active_frames.saturating_add(1);
        Ok(())
    }

    /// 弹出各 lane 队首已经发完的帧（它们剩余的计数已归零）。
    fn prune_drained_fronts(&mut self) {
        for queue in &mut self.lanes {
            while queue
                .frames
                .front()
                .is_some_and(|frame| frame.remaining_chunks == 0)
            {
                queue.frames.pop_front();
            }
        }
    }

    /// 取下一个要发送的 chunk：严格按 [`ChunkLane`] 优先级（Control > Audio > VideoKey >
    /// Video > File），同 lane 内先入队先发，帧内按 `chunk_idx` 升序。队列全空返回 `None`。
    pub fn next_chunk(&mut self) -> Option<&Chunk> {
        self.prune_drained_fronts();
        let lane_idx = (0..ChunkLane::COUNT).find(|&i| {
            self.lanes
                .get(i)
                .is_some_and(|queue| !queue.frames.is_empty())
        })?;
        let idx = self.lanes.get(lane_idx)?.frames.front()?.next;
        {
            let queue = self.lanes.get_mut(lane_idx)?;
            let frame = queue.frames.front_mut()?;
            let payload_len = frame.chunks.get(idx)?.payload.len();
            frame.next = idx + 1;
            frame.remaining_bytes = frame.remaining_bytes.saturating_sub(payload_len);
            frame.remaining_chunks = frame.remaining_chunks.saturating_sub(1);
            let finished = frame.remaining_chunks == 0;
            queue.queued_bytes = queue.queued_bytes.saturating_sub(payload_len);
            queue.queued_chunks = queue.queued_chunks.saturating_sub(1);
            if finished {
                queue.active_frames = queue.active_frames.saturating_sub(1);
                self.total_active_frames = self.total_active_frames.saturating_sub(1);
            }
            self.total_bytes = self.total_bytes.saturating_sub(payload_len);
            self.total_chunks = self.total_chunks.saturating_sub(1);
        }
        self.lanes.get(lane_idx)?.frames.front()?.chunks.get(idx)
    }

    /// 尚未发出的载荷字节总数（所有 lane）。
    #[must_use]
    pub fn pending_bytes(&self) -> usize {
        self.total_bytes
    }

    /// 尚未发出的 chunk 总数（所有 lane）。
    #[must_use]
    pub fn pending_chunks(&self) -> usize {
        self.total_chunks
    }

    /// 尚未发完的帧数（所有 lane）。
    #[must_use]
    pub fn pending_frames(&self) -> usize {
        self.total_active_frames
    }

    /// 指定 lane 尚未发出的载荷字节数。
    #[must_use]
    pub fn lane_pending_bytes(&self, lane: ChunkLane) -> usize {
        self.lanes
            .get(usize::from(lane.as_u8()))
            .map_or(0, |queue| queue.queued_bytes)
    }

    /// 是否所有 lane 都为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total_chunks == 0
    }
}

// ============================================================================
// 发送节奏
// ============================================================================

/// 1 纳秒的字节单位缩放：令牌以「字节·纳秒」整数定点计数。
const NANOS_PER_SECOND: u128 = 1_000_000_000;
/// 1 kbps = 1000 bit/s = 125 B/s。
const BYTES_PER_SEC_PER_KBPS: u64 = 125;

/// 段级令牌桶 pacer（整数定点，无浮点误差；时间完全由调用方传入）。
///
/// - `rate_kbps` 单位为**千比特每秒**（1 kbps = 125 字节/秒）；`burst_bytes` 为桶深（字节），
///   初始满桶。
/// - [`TokenBucket::try_consume`] 额度够时扣减并返回 `None`；不够时**不扣减**，返回还需等待
///   的时长（调用方等待后重试）。`rate_kbps == 0` 视为暂停发送：额度不足时返回
///   `Some(Duration::MAX)`。
/// - [`TokenBucket::set_rate_kbps`] 只改速率，不重置已累计的令牌；上一次 `try_consume` 之后
///   流逝的时间按**新速率**折算，故建议在刚消费完时调整。
#[derive(Debug, Clone)]
pub struct TokenBucket {
    rate_kbps: u32,
    burst_bytes: u32,
    /// 当前令牌数，单位「字节·纳秒」。
    tokens: u128,
    /// 上次补充令牌的时刻（`None` 表示尚未开始计时，首次消费时置位）。
    last_update: Option<Instant>,
}

impl TokenBucket {
    /// 构造满桶 pacer。`rate_kbps` 为千比特每秒，`burst_bytes` 为桶深（字节，建议 ≥ 一个
    /// datagram 的 1200）。
    #[must_use]
    pub fn new(rate_kbps: u32, burst_bytes: u32) -> Self {
        let tokens = u128::from(burst_bytes) * NANOS_PER_SECOND;
        Self {
            rate_kbps,
            burst_bytes,
            tokens,
            last_update: None,
        }
    }

    /// 当前速率（kbps）。
    #[must_use]
    pub const fn rate_kbps(&self) -> u32 {
        self.rate_kbps
    }

    /// 桶深（字节）。
    #[must_use]
    pub const fn burst_bytes(&self) -> u32 {
        self.burst_bytes
    }

    /// 当前速率折算的字节/秒。
    #[must_use]
    pub fn rate_bytes_per_sec(&self) -> u64 {
        u64::from(self.rate_kbps) * BYTES_PER_SEC_PER_KBPS
    }

    /// 运行时调整速率（kbps）；不重置令牌。
    pub fn set_rate_kbps(&mut self, rate_kbps: u32) {
        self.rate_kbps = rate_kbps;
    }

    /// 按流逝时间补充令牌（上限为桶深）；时钟回退时不补也不倒扣。
    fn refill(&mut self, now: Instant) {
        let Some(last) = self.last_update else {
            self.last_update = Some(now);
            return;
        };
        if now <= last {
            return;
        }
        self.last_update = Some(now);
        let elapsed_ns = now.saturating_duration_since(last).as_nanos();
        let added = elapsed_ns.saturating_mul(u128::from(self.rate_bytes_per_sec()));
        let capacity = u128::from(self.burst_bytes) * NANOS_PER_SECOND;
        self.tokens = self.tokens.saturating_add(added).min(capacity);
    }

    /// 尝试消费 `bytes` 字节的发送额度。
    ///
    /// - 额度足够：扣减并返回 `None`（可以立即发送）。
    /// - 额度不足：**不扣减**，返回需要等待的时长（`ceil(缺口 / 速率)`）。
    /// - 速率为 0 且额度不足：返回 `Some(Duration::MAX)`（暂停发送）。
    pub fn try_consume(&mut self, bytes: usize, now: Instant) -> Option<Duration> {
        self.refill(now);
        let need = u128::try_from(bytes)
            .unwrap_or(u128::MAX)
            .saturating_mul(NANOS_PER_SECOND);
        if self.tokens >= need {
            self.tokens -= need;
            return None;
        }
        let rate = self.rate_bytes_per_sec();
        if rate == 0 {
            return Some(Duration::MAX);
        }
        let deficit = need - self.tokens;
        let wait_ns = deficit.div_ceil(u128::from(rate));
        Some(Duration::from_nanos(
            u64::try_from(wait_ns).unwrap_or(u64::MAX),
        ))
    }
}

// ============================================================================
// NACK
// ============================================================================

/// [`NackTracker`] 配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NackConfig {
    /// 同一帧同一缺失分片的最小重报间隔（默认 20 ms，可设为 1 RTT）。
    pub interval: Duration,
    /// 两次 [`NackFrame`] 之间的最小间隔（总速率限制，默认 10 ms）。
    pub min_nack_gap: Duration,
    /// 单个 [`NackFrame`] 最多携带的缺失下标数（默认 64；0 按 1 处理）。
    pub max_indices_per_nack: usize,
    /// 最多同时跟踪的帧数（默认 64；超限淘汰最旧；0 按 1 处理）。
    pub max_frames: usize,
}

impl Default for NackConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_millis(20),
            min_nack_gap: Duration::from_millis(10),
            max_indices_per_nack: 64,
            max_frames: 64,
        }
    }
}

/// 一次 NACK 上报：某帧缺失的 data chunk 下标（升序）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NackFrame {
    /// 缺片的帧标识。
    pub frame_id: u32,
    /// 需要重传的 data chunk 下标（升序、无重复、非空）。
    pub chunk_indices: Vec<u16>,
}

/// 单帧的缺失记录。
struct NackFrameState {
    /// `chunk_idx` → 上次上报时刻（`None` 表示尚未上报）。
    missing: BTreeMap<u16, Option<Instant>>,
    /// 到达序号（用于超限淘汰最旧）。
    seq: u64,
}

/// 接收侧 NACK 限频器。
///
/// - [`NackTracker::note_missing`] 记录缺失（重复记录同一 `(frame_id, chunk_idx)` 幂等）；
/// - [`NackTracker::poll_nack`] 选一个帧、批量产出当前可上报的缺失下标：[`NackConfig::interval`]
///   内已报过的不重复报；两次产出之间至少隔 [`NackConfig::min_nack_gap`]；
/// - 收到重传后 [`NackTracker::note_received`] 移除该下标；帧完成调用
///   [`NackTracker::on_frame_complete`] 清除整帧。
pub struct NackTracker {
    config: NackConfig,
    frames: BTreeMap<u32, NackFrameState>,
    last_nack_at: Option<Instant>,
    next_seq: u64,
}

impl NackTracker {
    /// 按配置构造（`max_indices_per_nack` / `max_frames` 的 0 会被钳到 1）。
    #[must_use]
    pub fn new(mut config: NackConfig) -> Self {
        config.max_indices_per_nack = config.max_indices_per_nack.max(1);
        config.max_frames = config.max_frames.max(1);
        Self {
            config,
            frames: BTreeMap::new(),
            last_nack_at: None,
            next_seq: 0,
        }
    }

    /// 当前配置。
    #[must_use]
    pub fn config(&self) -> &NackConfig {
        &self.config
    }

    /// 记录 `(frame_id, chunk_idx)` 缺失（幂等：已记录则不改变其上报时刻）。
    pub fn note_missing(&mut self, frame_id: u32, chunk_idx: u16) {
        if !self.frames.contains_key(&frame_id) {
            while self.frames.len() >= self.config.max_frames {
                let oldest = self
                    .frames
                    .iter()
                    .min_by_key(|(_, state)| state.seq)
                    .map(|(&id, _)| id);
                let Some(oldest_id) = oldest else {
                    break;
                };
                self.frames.remove(&oldest_id);
            }
            self.next_seq = self.next_seq.wrapping_add(1);
            self.frames.insert(
                frame_id,
                NackFrameState {
                    missing: BTreeMap::new(),
                    seq: self.next_seq,
                },
            );
        }
        if let Some(state) = self.frames.get_mut(&frame_id) {
            state.missing.entry(chunk_idx).or_insert(None);
        }
    }

    /// 批量记录一帧的缺失下标（等价于逐个 [`NackTracker::note_missing`]）。
    pub fn note_missing_chunks(&mut self, frame_id: u32, chunk_indices: &[u16]) {
        for &chunk_idx in chunk_indices {
            self.note_missing(frame_id, chunk_idx);
        }
    }

    /// 记录某缺失分片已收到（重传到达或乱序补到），不再上报；该帧无缺失时同时清掉帧记录。
    pub fn note_received(&mut self, frame_id: u32, chunk_idx: u16) {
        let empty = match self.frames.get_mut(&frame_id) {
            Some(state) => {
                state.missing.remove(&chunk_idx);
                state.missing.is_empty()
            }
            None => false,
        };
        if empty {
            self.frames.remove(&frame_id);
        }
    }

    /// 帧已完成/已放弃：清除该帧全部缺失记录。
    pub fn on_frame_complete(&mut self, frame_id: u32) {
        self.frames.remove(&frame_id);
    }

    /// 清空全部状态（含总速率限制的时间戳，用于会话重置）。
    pub fn clear(&mut self) {
        self.frames.clear();
        self.last_nack_at = None;
    }

    /// 当前跟踪的帧数。
    #[must_use]
    pub fn tracked_frames(&self) -> usize {
        self.frames.len()
    }

    /// 某帧当前记录的缺失分片数（未知帧返回 0）。
    #[must_use]
    pub fn missing_count(&self, frame_id: u32) -> usize {
        self.frames
            .get(&frame_id)
            .map_or(0, |state| state.missing.len())
    }

    /// 按限频规则产出一个 [`NackFrame`]；当前没有可上报的缺失或未到总间隔时返回 `None`。
    ///
    /// 选帧：`frame_id` 升序的第一个存在可上报下标的帧；帧内下标升序，最多
    /// [`NackConfig::max_indices_per_nack`] 个。同一帧同一缺失在 [`NackConfig::interval`]
    /// 内只报一次；两次成功产出之间至少隔 [`NackConfig::min_nack_gap`]。
    pub fn poll_nack(&mut self, now: Instant) -> Option<NackFrame> {
        if let Some(last) = self.last_nack_at {
            if now.saturating_duration_since(last) < self.config.min_nack_gap {
                return None;
            }
        }
        let mut chosen: Option<(u32, Vec<u16>)> = None;
        for (&frame_id, state) in &self.frames {
            // 先收齐当前可上报的缺失，再按「最久没报的优先」（从未报过的最优先），最后按
            // chunk_idx 升序，取前 max_indices_per_nack 个——保证新出现的缺失不会被老缺失
            // 周期性重报挤掉（不饿死）。
            let mut eligible: Vec<(Option<Instant>, u16)> = state
                .missing
                .iter()
                .filter(|(_, last)| match last {
                    None => true,
                    Some(reported_at) => {
                        now.saturating_duration_since(*reported_at) >= self.config.interval
                    }
                })
                .map(|(&chunk_idx, last)| (*last, chunk_idx))
                .collect();
            if eligible.is_empty() {
                continue;
            }
            eligible.sort_unstable();
            let mut indices: Vec<u16> = eligible
                .into_iter()
                .take(self.config.max_indices_per_nack)
                .map(|(_, chunk_idx)| chunk_idx)
                .collect();
            indices.sort_unstable();
            chosen = Some((frame_id, indices));
            break;
        }
        let (frame_id, indices) = chosen?;
        if let Some(state) = self.frames.get_mut(&frame_id) {
            for &chunk_idx in &indices {
                if let Some(slot) = state.missing.get_mut(&chunk_idx) {
                    *slot = Some(now);
                }
            }
        }
        self.last_nack_at = Some(now);
        Some(NackFrame {
            frame_id,
            chunk_indices: indices,
        })
    }
}

/// `RetransmitSet` 超过该条目数时清理已过期的限频记录（清理在语义上无损）。
const RETRANSMIT_PRUNE_THRESHOLD: usize = 512;

/// 发送侧重传选择器：把收到的 [`NackFrame`] 翻译成该重发的 chunk（去重、限频）。
///
/// 限频粒度为 `(frame_id, chunk_idx)`：同一分片两次重发至少间隔 [`RetransmitSet::min_interval`]。
pub struct RetransmitSet {
    min_interval: Duration,
    last_sent: std::collections::HashMap<(u32, u16), Instant>,
}

impl RetransmitSet {
    /// 构造：同一分片的最小重发间隔为 `min_interval`。
    #[must_use]
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_sent: std::collections::HashMap::new(),
        }
    }

    /// 当前限频间隔。
    #[must_use]
    pub const fn min_interval(&self) -> Duration {
        self.min_interval
    }

    /// 选择本次应重发的 chunk 下标：NACK 下标去重、升序；`frame_chunks` 中找不到的跳过；
    /// `min_interval` 内已重发过的跳过。被选中的下标会记录本次时刻。
    pub fn select_indices(
        &mut self,
        nack: &NackFrame,
        frame_chunks: &[Chunk],
        now: Instant,
    ) -> Vec<u16> {
        let mut wanted = nack.chunk_indices.clone();
        wanted.sort_unstable();
        wanted.dedup();
        let mut selected = Vec::new();
        for chunk_idx in wanted {
            let exists = frame_chunks.iter().any(|chunk| {
                chunk.header.frame_id == nack.frame_id && chunk.header.chunk_idx == chunk_idx
            });
            if !exists {
                continue;
            }
            let key = (nack.frame_id, chunk_idx);
            if let Some(last) = self.last_sent.get(&key) {
                if now.saturating_duration_since(*last) < self.min_interval {
                    continue;
                }
            }
            self.last_sent.insert(key, now);
            selected.push(chunk_idx);
        }
        self.prune(now);
        selected
    }

    /// 同 [`RetransmitSet::select_indices`]，直接返回待重发 chunk 的克隆（升序，可直接入队）。
    pub fn select_chunks(
        &mut self,
        nack: &NackFrame,
        frame_chunks: &[Chunk],
        now: Instant,
    ) -> Vec<Chunk> {
        let indices = self.select_indices(nack, frame_chunks, now);
        indices
            .iter()
            .filter_map(|&chunk_idx| {
                frame_chunks
                    .iter()
                    .find(|chunk| {
                        chunk.header.frame_id == nack.frame_id
                            && chunk.header.chunk_idx == chunk_idx
                    })
                    .cloned()
            })
            .collect()
    }

    /// 条目过多时清理已超出限频窗口的记录（超窗记录下次本就可重发，删掉不影响语义）。
    fn prune(&mut self, now: Instant) {
        if self.last_sent.len() <= RETRANSMIT_PRUNE_THRESHOLD {
            return;
        }
        let min_interval = self.min_interval;
        self.last_sent
            .retain(|_, last| now.saturating_duration_since(*last) < min_interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 生成可区分的确定性测试帧（不同 seed 内容不同）。
    fn test_frame(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| {
                let a = u8::try_from(i % 251).unwrap();
                let s = seed.wrapping_mul(31);
                a.wrapping_mul(7).wrapping_add(s)
            })
            .collect()
    }

    fn t0() -> Instant {
        Instant::now()
    }

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn plain_header(frame_id: u32, idx: u16, count: u16, frame_len: u32) -> ChunkHeader {
        ChunkHeader::new(frame_id, idx, count, frame_len, ChunkLane::Video, 0)
    }

    // ---------------- 头布局冻结 ----------------

    #[test]
    fn header_layout_is_frozen_16_bytes_big_endian() {
        let header = ChunkHeader {
            frame_id: 0x0102_0304,
            chunk_idx: 0x0506,
            chunk_count: 0x0708,
            frame_len: 0x090A_0B0C,
            lane: ChunkLane::VideoKey,
            flags: FLAG_PARITY,
            reserved: 0x0D0E,
        };
        let bytes = header.encode();
        assert_eq!(bytes.len(), 16);
        assert_eq!(
            bytes,
            [
                0x01, 0x02, 0x03, 0x04, // frame_id
                0x05, 0x06, // chunk_idx
                0x07, 0x08, // chunk_count
                0x09, 0x0A, 0x0B, 0x0C, // frame_len
                0x02, // lane = VideoKey
                0x01, // flags = parity
                0x0D, 0x0E, // reserved
            ]
        );
        // 往返一致（reserved 原样保留在结构体里；线上发送方恒写 0）。
        assert_eq!(ChunkHeader::parse(&bytes).unwrap(), header);
        // 字段偏移逐一核对（防止相邻字段写错位置）。
        let mut probe = ChunkHeader::new(0, 0, 1, 1, ChunkLane::Control, 0);
        probe.frame_id = 0x1122_3344;
        assert_eq!(probe.encode()[0..4], [0x11, 0x22, 0x33, 0x44]);
        probe.chunk_idx = 0x5566;
        assert_eq!(probe.encode()[4..6], [0x55, 0x66]);
        probe.chunk_count = 0x7788;
        assert_eq!(probe.encode()[6..8], [0x77, 0x88]);
        probe.frame_len = 0x99AA_BBCC;
        assert_eq!(probe.encode()[8..12], [0x99, 0xAA, 0xBB, 0xCC]);
    }

    #[test]
    fn lane_wire_values_are_frozen_and_ordered_by_priority() {
        let expected = [
            (ChunkLane::Control, 0u8),
            (ChunkLane::Audio, 1),
            (ChunkLane::VideoKey, 2),
            (ChunkLane::Video, 3),
            (ChunkLane::File, 4),
        ];
        for (lane, byte) in expected {
            assert_eq!(lane.as_u8(), byte);
            assert_eq!(lane.priority(), byte);
            assert_eq!(ChunkLane::from_u8(byte), Some(lane));
            assert_eq!(ChunkHeader::new(1, 0, 1, 1, lane, 0).encode()[12], byte);
        }
        assert_eq!(ChunkLane::from_u8(5), None);
        assert_eq!(ChunkLane::from_u8(255), None);
        assert_eq!(ChunkLane::ALL.len(), ChunkLane::COUNT);
        assert!(ChunkLane::Control < ChunkLane::Audio);
        assert!(ChunkLane::Audio < ChunkLane::VideoKey);
        assert!(ChunkLane::VideoKey < ChunkLane::Video);
        assert!(ChunkLane::Video < ChunkLane::File);
        assert!(ChunkLane::Control.is_realtime());
        assert!(ChunkLane::Audio.is_realtime());
        assert!(!ChunkLane::Video.is_realtime());
    }

    #[test]
    fn header_parse_rejects_malformed_input() {
        let valid = plain_header(7, 0, 1, 10).encode();
        for len in 0..16usize {
            assert_eq!(
                ChunkHeader::parse(&valid[..len]),
                Err(ChunkError::HeaderTooShort(len))
            );
        }
        let mut bad_lane = valid;
        bad_lane[12] = 9;
        assert_eq!(
            ChunkHeader::parse(&bad_lane),
            Err(ChunkError::UnknownLane(9))
        );
        let mut bad_flags = valid;
        bad_flags[13] = 0x80;
        assert_eq!(
            ChunkHeader::parse(&bad_flags),
            Err(ChunkError::UnknownFlags(0x80))
        );
        // 多余尾随字节被忽略（只解析头）。
        let mut padded = valid.to_vec();
        padded.extend_from_slice(&[0xEE; 8]);
        assert_eq!(
            ChunkHeader::parse(&padded).unwrap(),
            ChunkHeader::parse(&valid).unwrap()
        );
    }

    #[test]
    fn constants_align_with_segment_payload_budget() {
        assert_eq!(CHUNK_HEADER_LEN, 16);
        assert_eq!(MAX_DATAGRAM_BYTES, 1200);
        assert_eq!(MAX_DATAGRAM_BYTES, crate::reliable::MAX_PAYLOAD);
        assert_eq!(MAX_CHUNK_PAYLOAD, 1184);
        assert_eq!(MAX_CHUNKED_FRAME_BYTES, crate::session::MAX_SESSION_FRAME);
        assert_eq!(data_chunk_count(0), 0);
        assert_eq!(data_chunk_count(1), 1);
        assert_eq!(data_chunk_count(MAX_CHUNK_PAYLOAD), 1);
        assert_eq!(data_chunk_count(MAX_CHUNK_PAYLOAD + 1), 2);
    }

    #[test]
    fn chunk_datagram_encode_decode_roundtrip_and_limits() {
        let header = ChunkHeader::new(42, 1, 3, 2500, ChunkLane::Audio, 0);
        let chunk = Chunk {
            header,
            payload: vec![0xAB; MAX_CHUNK_PAYLOAD],
        };
        let datagram = chunk.encode();
        assert_eq!(datagram.len(), MAX_DATAGRAM_BYTES);
        assert_eq!(chunk.encoded_len(), MAX_DATAGRAM_BYTES);
        assert_eq!(Chunk::decode(&datagram).unwrap(), chunk);

        // 载荷为空 → EmptyPayload；过短 → HeaderTooShort。
        let empty = Chunk {
            header,
            payload: Vec::new(),
        };
        assert_eq!(
            Chunk::decode(&empty.encode()),
            Err(ChunkError::EmptyPayload)
        );
        assert_eq!(
            Chunk::decode(&datagram[..15]),
            Err(ChunkError::HeaderTooShort(15))
        );
        // 超长（1201 字节 datagram）→ PayloadTooLong。
        let mut oversized = datagram.clone();
        oversized.push(0x00);
        assert_eq!(
            Chunk::decode(&oversized),
            Err(ChunkError::PayloadTooLong {
                len: MAX_CHUNK_PAYLOAD + 1,
                max: MAX_CHUNK_PAYLOAD
            })
        );
    }

    // ---------------- split_frame ----------------

    #[test]
    fn split_without_fec_slices_frame() {
        let bytes = test_frame(3000, 1);
        let chunks = split_frame(9, ChunkLane::Video, &bytes, None).unwrap();
        assert_eq!(chunks.len(), 3);
        let lens: Vec<usize> = chunks.iter().map(|c| c.payload.len()).collect();
        assert_eq!(lens, vec![1184, 1184, 632]);
        for (idx, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk.header.frame_id, 9);
            assert_eq!(chunk.header.lane, ChunkLane::Video);
            assert_eq!(chunk.header.chunk_idx, u16::try_from(idx).unwrap());
            assert_eq!(chunk.header.chunk_count, 3);
            assert_eq!(chunk.header.frame_len, 3000);
            assert_eq!(chunk.header.flags, 0);
            assert!(!chunk.header.is_parity());
            assert!(chunk.encoded_len() <= MAX_DATAGRAM_BYTES);
        }
        let joined: Vec<u8> = chunks.iter().flat_map(|c| c.payload.clone()).collect();
        assert_eq!(joined, bytes);
    }

    #[test]
    fn split_without_fec_edge_lengths() {
        // 单字节帧。
        let one = split_frame(1, ChunkLane::Control, &[0x5A], None).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].payload, vec![0x5A]);
        assert_eq!(one[0].header.chunk_count, 1);
        assert_eq!(one[0].header.frame_len, 1);
        // 恰好整片。
        let exact = test_frame(2 * MAX_CHUNK_PAYLOAD, 2);
        let chunks = split_frame(2, ChunkLane::File, &exact, None).unwrap();
        assert_eq!(chunks.len(), 2);
        assert!(chunks.iter().all(|c| c.payload.len() == MAX_CHUNK_PAYLOAD));
        // 多 1 字节 → 多一片 1 字节末片。
        let plus_one = test_frame(2 * MAX_CHUNK_PAYLOAD + 1, 2);
        let chunks = split_frame(3, ChunkLane::File, &plus_one, None).unwrap();
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[2].payload.len(), 1);
    }

    #[test]
    fn split_rejects_empty_and_oversized_frames() {
        assert_eq!(
            split_frame(1, ChunkLane::Video, &[], None),
            Err(ChunkError::EmptyFrame)
        );
        let huge = vec![0u8; MAX_CHUNKED_FRAME_BYTES + 1];
        assert_eq!(
            split_frame(1, ChunkLane::Video, &huge, None),
            Err(ChunkError::FrameTooLarge {
                len: MAX_CHUNKED_FRAME_BYTES + 1,
                max: MAX_CHUNKED_FRAME_BYTES
            })
        );
    }

    #[test]
    fn split_with_fec_pads_last_data_chunk_and_appends_parity() {
        let scheme = FecScheme::new(3, 2).unwrap();
        let bytes = test_frame(2500, 3); // 3 片：1184 + 1184 + 132
        let chunks = split_frame(11, ChunkLane::VideoKey, &bytes, Some(scheme)).unwrap();
        assert_eq!(chunks.len(), 5);
        for (idx, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk.header.chunk_count, 5);
            assert_eq!(chunk.header.frame_len, 2500);
            assert_eq!(chunk.header.lane, ChunkLane::VideoKey);
            assert_eq!(usize::from(chunk.header.chunk_idx), idx);
            // FEC 模式：所有片等长 1184（末片零填充）。
            assert_eq!(chunk.payload.len(), MAX_CHUNK_PAYLOAD);
            assert_eq!(chunk.header.is_parity(), idx >= 3);
            assert_eq!(chunk.header.flags, if idx >= 3 { FLAG_PARITY } else { 0 });
        }
        // 数据片 = 原始数据 + 零填充。
        let mut expected_data = bytes.clone();
        expected_data.resize(3 * MAX_CHUNK_PAYLOAD, 0);
        let actual_data: Vec<u8> = chunks[..3].iter().flat_map(|c| c.payload.clone()).collect();
        assert_eq!(actual_data, expected_data);
        assert!(chunks[2].payload[132..].iter().all(|&b| b == 0));
        // 校验片与直接调 FEC encode 一致。
        let refs: Vec<&[u8]> = chunks[..3].iter().map(|c| c.payload.as_slice()).collect();
        let parity = scheme.encode(&refs).unwrap();
        assert_eq!(chunks[3].payload, parity[0]);
        assert_eq!(chunks[4].payload, parity[1]);
    }

    #[test]
    fn split_with_fec_single_data_shard_uses_frame_len_as_shard_len() {
        // k=1, m=2：单数据片帧，shard_len = frame_len（不放大到 1184）。
        let scheme = FecScheme::new(1, 2).unwrap();
        let bytes = test_frame(100, 4);
        let chunks = split_frame(12, ChunkLane::Audio, &bytes, Some(scheme)).unwrap();
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.payload.len() == 100));
        assert_eq!(chunks[0].payload, bytes);
        assert!(chunks[1].header.is_parity());
        assert!(chunks[2].header.is_parity());
    }

    #[test]
    fn split_with_fec_rejects_mismatched_data_shards() {
        let bytes = test_frame(2500, 5); // 需要 3 个数据片
        let err = split_frame(
            13,
            ChunkLane::Video,
            &bytes,
            Some(FecScheme::new(2, 1).unwrap()),
        )
        .unwrap_err();
        assert_eq!(
            err,
            ChunkError::FecShardMismatch {
                frame_len: 2500,
                data_chunks: 3,
                scheme_data: 2,
                scheme_parity: 1
            }
        );
        let bytes = test_frame(100, 5); // 只需要 1 个数据片
        assert!(matches!(
            split_frame(
                13,
                ChunkLane::Video,
                &bytes,
                Some(FecScheme::new(2, 1).unwrap())
            ),
            Err(ChunkError::FecShardMismatch { data_chunks: 1, .. })
        ));
    }

    // ---------------- Reassembler（无 FEC） ----------------

    #[test]
    fn reassemble_out_of_order_and_release_budget() {
        let mut reasm = Reassembler::new(ReassemblerConfig::default()).unwrap();
        let bytes = test_frame(3000, 6);
        let chunks = split_frame(21, ChunkLane::Video, &bytes, None).unwrap();
        let now = t0();
        assert_eq!(
            reasm
                .insert(&chunks[2].header, &chunks[2].payload, now)
                .unwrap(),
            InsertOutcome::Stored
        );
        assert_eq!(
            reasm
                .insert(&chunks[0].header, &chunks[0].payload, now)
                .unwrap(),
            InsertOutcome::Stored
        );
        assert_eq!(reasm.pending_frames(), 1);
        assert_eq!(reasm.missing_chunks(21), vec![1]);
        assert_eq!(reasm.reserved_bytes(), 3000 + 3 * ENTRY_OVERHEAD_BYTES);
        assert_eq!(reasm.stored_bytes(), 632 + 1184);
        assert!(reasm.contains(21));

        let outcome = reasm
            .insert(&chunks[1].header, &chunks[1].payload, now)
            .unwrap();
        assert_eq!(
            outcome,
            InsertOutcome::Complete(ReassembledFrame {
                frame_id: 21,
                lane: ChunkLane::Video,
                bytes: bytes.clone()
            })
        );
        assert!(!reasm.contains(21));
        assert_eq!(reasm.pending_frames(), 0);
        assert_eq!(reasm.reserved_bytes(), 0);
        assert_eq!(reasm.stored_bytes(), 0);
        assert_eq!(reasm.missing_chunks(21), Vec::<u16>::new());
    }

    #[test]
    fn reassemble_via_datagram_roundtrip() {
        let mut reasm = Reassembler::new(ReassemblerConfig::default()).unwrap();
        let bytes = test_frame(5000, 7);
        let chunks = split_frame(22, ChunkLane::File, &bytes, None).unwrap();
        let now = t0();
        let mut done = None;
        for chunk in chunks.iter().rev() {
            let outcome = reasm.insert_datagram(&chunk.encode(), now).unwrap();
            if let InsertOutcome::Complete(frame) = outcome {
                done = Some(frame);
            }
        }
        let frame = done.expect("应完成重组");
        assert_eq!(frame.frame_id, 22);
        assert_eq!(frame.lane, ChunkLane::File);
        assert_eq!(frame.bytes, bytes);
        assert_eq!(reasm.pending_frames(), 0);
    }

    #[test]
    fn duplicate_chunk_while_inflight_is_ignored() {
        let mut reasm = Reassembler::new(ReassemblerConfig::default()).unwrap();
        let bytes = test_frame(2500, 8);
        let chunks = split_frame(23, ChunkLane::Video, &bytes, None).unwrap();
        let now = t0();
        assert_eq!(
            reasm
                .insert(&chunks[0].header, &chunks[0].payload, now)
                .unwrap(),
            InsertOutcome::Stored
        );
        // 同一片再来一次（即便载荷被改）→ Duplicate，不影响已存内容。
        assert_eq!(
            reasm
                .insert(&chunks[0].header, &vec![0xFF; MAX_CHUNK_PAYLOAD], now)
                .unwrap(),
            InsertOutcome::Duplicate
        );
        assert_eq!(reasm.missing_chunks(23), vec![1, 2]);
        assert_eq!(
            reasm
                .insert(&chunks[1].header, &chunks[1].payload, now)
                .unwrap(),
            InsertOutcome::Stored
        );
        assert_eq!(
            reasm
                .insert(&chunks[2].header, &chunks[2].payload, now)
                .unwrap(),
            InsertOutcome::Complete(ReassembledFrame {
                frame_id: 23,
                lane: ChunkLane::Video,
                bytes
            })
        );
        // 已完成后同一片迟到 → Stale（不再重建幽灵条目）。
        assert_eq!(
            reasm
                .insert(&chunks[0].header, &chunks[0].payload, now)
                .unwrap(),
            InsertOutcome::Stale
        );
        assert_eq!(reasm.pending_frames(), 0);
        assert_eq!(reasm.reserved_bytes(), 0);
    }

    #[test]
    fn missing_chunks_only_reports_data_shards() {
        let mut reasm = Reassembler::new(ReassemblerConfig::default()).unwrap();
        let bytes = test_frame(4000, 9); // 4 片
        let chunks = split_frame(24, ChunkLane::Video, &bytes, None).unwrap();
        let now = t0();
        // 未知帧 → 空。
        assert_eq!(reasm.missing_chunks(999), Vec::<u16>::new());
        reasm
            .insert(&chunks[0].header, &chunks[0].payload, now)
            .unwrap();
        reasm
            .insert(&chunks[3].header, &chunks[3].payload, now)
            .unwrap();
        assert_eq!(reasm.missing_chunks(24), vec![1, 2]);
        reasm
            .insert(&chunks[2].header, &chunks[2].payload, now)
            .unwrap();
        assert_eq!(reasm.missing_chunks(24), vec![1]);
    }

    #[test]
    fn evict_expired_removes_stale_frames_only() {
        let config = ReassemblerConfig {
            frame_timeout: ms(100),
            ..ReassemblerConfig::default()
        };
        let mut reasm = Reassembler::new(config).unwrap();
        let a = test_frame(1500, 10);
        let b = test_frame(1500, 11);
        let ca = split_frame(31, ChunkLane::Video, &a, None).unwrap();
        let cb = split_frame(32, ChunkLane::VideoKey, &b, None).unwrap();
        let base = t0();
        reasm.insert(&ca[0].header, &ca[0].payload, base).unwrap();
        let later = base + ms(50);
        reasm.insert(&cb[0].header, &cb[0].payload, later).unwrap();

        // A 还差 1ms 到期：都不淘汰。
        assert_eq!(
            reasm.evict_expired(base + ms(99)),
            Vec::<EvictedFrame>::new()
        );
        assert_eq!(reasm.pending_frames(), 2);
        // A 到期（自首片到达满 100ms），B 未到期。
        let evicted = reasm.evict_expired(base + ms(100));
        assert_eq!(
            evicted,
            vec![EvictedFrame {
                frame_id: 31,
                lane: ChunkLane::Video,
                reason: EvictReason::Timeout
            }]
        );
        assert!(reasm.contains(32));
        assert_eq!(reasm.pending_frames(), 1);
        // 被淘汰帧的迟到分片 → Stale，不重建条目。
        assert_eq!(
            reasm
                .insert(&ca[1].header, &ca[1].payload, base + ms(101))
                .unwrap(),
            InsertOutcome::Stale
        );
        assert!(!reasm.contains(31));
        // B 在 150ms 时也已到期。
        let evicted_b = reasm.evict_expired(later + ms(100));
        assert_eq!(
            evicted_b,
            vec![EvictedFrame {
                frame_id: 32,
                lane: ChunkLane::VideoKey,
                reason: EvictReason::Timeout
            }]
        );
        assert_eq!(reasm.reserved_bytes(), 0);
    }

    #[test]
    fn frame_limit_evicts_oldest_and_reports_it() {
        let config = ReassemblerConfig {
            max_inflight_frames: 2,
            ..ReassemblerConfig::default()
        };
        let mut reasm = Reassembler::new(config).unwrap();
        let now = t0();
        // 三个单片的 100 字节帧（各 1 片，收第一片即完成——要保留在途得用 2 片帧）。
        let mut frames = Vec::new();
        for id in 1..=3u32 {
            let data = test_frame(1500, u8::try_from(id).unwrap());
            let chunks = split_frame(100 + id, ChunkLane::Video, &data, None).unwrap();
            frames.push(chunks);
        }
        reasm
            .insert(&frames[0][0].header, &frames[0][0].payload, now)
            .unwrap();
        reasm
            .insert(&frames[1][0].header, &frames[1][0].payload, now + ms(1))
            .unwrap();
        assert_eq!(reasm.take_evicted(), Vec::<EvictedFrame>::new());
        reasm
            .insert(&frames[2][0].header, &frames[2][0].payload, now + ms(2))
            .unwrap();
        let evicted = reasm.take_evicted();
        assert_eq!(
            evicted,
            vec![EvictedFrame {
                frame_id: 101,
                lane: ChunkLane::Video,
                reason: EvictReason::FrameLimit
            }]
        );
        assert_eq!(
            reasm.take_evicted(),
            Vec::<EvictedFrame>::new(),
            "取走后应清空"
        );
        assert_eq!(reasm.pending_frame_ids(), vec![102, 103]);
        // 被淘汰的 101 的迟到片被忽略。
        assert_eq!(
            reasm
                .insert(&frames[0][1].header, &frames[0][1].payload, now + ms(3))
                .unwrap(),
            InsertOutcome::Stale
        );
        assert_eq!(reasm.pending_frames(), 2);
    }

    #[test]
    fn byte_limit_evicts_oldest_until_fit() {
        // 每帧：frame_len=1500（2 片），reserved = 1500 + 2 * 32 = 1564。
        let config = ReassemblerConfig {
            max_inflight_bytes: 3 * 1564 - 1,
            ..ReassemblerConfig::default()
        };
        let mut reasm = Reassembler::new(config).unwrap();
        let now = t0();
        for id in 1..=2u32 {
            let data = test_frame(1500, u8::try_from(id).unwrap());
            let frames = split_frame(id, ChunkLane::Audio, &data, None).unwrap();
            // 只投首片，帧保持在途。
            reasm
                .insert(&frames[0].header, &frames[0].payload, now)
                .unwrap();
            assert_eq!(reasm.take_evicted(), Vec::<EvictedFrame>::new());
        }
        assert_eq!(reasm.reserved_bytes(), 2 * 1564);
        // 前两帧占 3128；第三帧需 1564 → 4692 > 4691，淘汰最旧的帧 1。
        let data = test_frame(1500, 3);
        let third = split_frame(3, ChunkLane::Audio, &data, None).unwrap();
        reasm
            .insert(&third[0].header, &third[0].payload, now)
            .unwrap();
        assert_eq!(
            reasm.take_evicted(),
            vec![EvictedFrame {
                frame_id: 1,
                lane: ChunkLane::Audio,
                reason: EvictReason::ByteLimit
            }]
        );
        assert_eq!(reasm.pending_frame_ids(), vec![2, 3]);
        assert_eq!(reasm.reserved_bytes(), 2 * 1564);
    }

    #[test]
    fn single_chunk_frame_completes_immediately() {
        // 100 字节单片的帧：插入即完成，帧同时从在途表移除。
        let mut reasm = Reassembler::new(ReassemblerConfig::default()).unwrap();
        let data = test_frame(100, 12);
        let chunks = split_frame(41, ChunkLane::Control, &data, None).unwrap();
        assert_eq!(chunks.len(), 1);
        let outcome = reasm
            .insert(&chunks[0].header, &chunks[0].payload, t0())
            .unwrap();
        assert_eq!(
            outcome,
            InsertOutcome::Complete(ReassembledFrame {
                frame_id: 41,
                lane: ChunkLane::Control,
                bytes: data
            })
        );
        assert_eq!(reasm.pending_frames(), 0);
    }

    #[test]
    fn single_frame_over_budget_is_rejected_without_side_effects() {
        let config = ReassemblerConfig {
            max_inflight_bytes: 50,
            ..ReassemblerConfig::default()
        };
        let mut reasm = Reassembler::new(config).unwrap();
        let data = test_frame(100, 13);
        let chunks = split_frame(42, ChunkLane::Video, &data, None).unwrap();
        assert_eq!(
            reasm.insert(&chunks[0].header, &chunks[0].payload, t0()),
            Err(ChunkError::InflightBudgetTooSmall {
                needed: 100 + ENTRY_OVERHEAD_BYTES,
                limit: 50
            })
        );
        assert_eq!(reasm.pending_frames(), 0);
        assert_eq!(reasm.reserved_bytes(), 0);
        assert_eq!(reasm.take_evicted(), Vec::<EvictedFrame>::new());
    }

    #[test]
    fn invalid_config_is_rejected() {
        let config = ReassemblerConfig {
            max_inflight_frames: 0,
            ..ReassemblerConfig::default()
        };
        assert!(matches!(
            Reassembler::new(config),
            Err(ChunkError::InvalidConfig(_))
        ));
        let config = ReassemblerConfig {
            max_inflight_bytes: 0,
            ..ReassemblerConfig::default()
        };
        assert!(matches!(
            Reassembler::new(config),
            Err(ChunkError::InvalidConfig(_))
        ));
    }

    // ---------------- 畸形输入不 panic、不分配 ----------------

    #[test]
    fn malformed_chunks_are_rejected_structurally() {
        let mut reasm = Reassembler::new(ReassemblerConfig::default()).unwrap();
        let now = t0();

        // chunk_count = 0
        let hdr = plain_header(50, 0, 0, 100);
        assert_eq!(
            reasm.insert(&hdr, &[0u8; 100], now),
            Err(ChunkError::ZeroChunkCount)
        );
        // idx >= count
        let hdr = plain_header(50, 3, 3, 100);
        assert_eq!(
            reasm.insert(&hdr, &[0u8; 100], now),
            Err(ChunkError::IndexOutOfRange { idx: 3, count: 3 })
        );
        // frame_len = 0
        let hdr = plain_header(50, 0, 1, 0);
        assert_eq!(
            reasm.insert(&hdr, &[1u8], now),
            Err(ChunkError::ZeroFrameLen)
        );
        // frame_len 超上限（u32::MAX）
        let hdr = plain_header(50, 0, 1, u32::MAX);
        assert_eq!(
            reasm.insert(&hdr, &[1u8], now),
            Err(ChunkError::FrameTooLarge {
                len: usize::try_from(u32::MAX).unwrap(),
                max: MAX_CHUNKED_FRAME_BYTES
            })
        );
        // 载荷为空
        let hdr = plain_header(50, 0, 1, 10);
        assert_eq!(reasm.insert(&hdr, &[], now), Err(ChunkError::EmptyPayload));
        // 载荷超长（1185 字节）
        let hdr = plain_header(50, 0, 1, 10);
        assert_eq!(
            reasm.insert(&hdr, &vec![0u8; MAX_CHUNK_PAYLOAD + 1], now),
            Err(ChunkError::PayloadTooLong {
                len: MAX_CHUNK_PAYLOAD + 1,
                max: MAX_CHUNK_PAYLOAD
            })
        );
        // 截断的末片（期望 10 字节，实际 9 字节）
        let hdr = plain_header(50, 0, 1, 10);
        assert_eq!(
            reasm.insert(&hdr, &[0u8; 9], now),
            Err(ChunkError::PayloadLengthMismatch {
                chunk_idx: 0,
                expected: 10,
                actual: 9
            })
        );
        // chunk_count 与 frame_len 不相容：3000 字节至少 3 片
        let hdr = plain_header(50, 0, 1, 3000);
        assert_eq!(
            reasm.insert(&hdr, &vec![0u8; MAX_CHUNK_PAYLOAD], now),
            Err(ChunkError::ChunkCountMismatch {
                chunk_count: 1,
                frame_len: 3000
            })
        );
        // chunk_count 与 frame_len 不相容：10 字节帧最多 10 个数据片（不能 5000 片）
        let hdr = plain_header(50, 0, 5000, 10);
        assert_eq!(
            reasm.insert(&hdr, &[0u8; 10], now),
            Err(ChunkError::ChunkCountMismatch {
                chunk_count: 5000,
                frame_len: 10
            })
        );
        // 无 FEC 配置却收到 parity 标记
        let hdr = ChunkHeader::new(50, 0, 2, 20, ChunkLane::Video, FLAG_PARITY);
        assert_eq!(
            reasm.insert(&hdr, &[0u8; 20], now),
            Err(ChunkError::UnexpectedParity { chunk_idx: 0 })
        );
        // 这些非法输入都不应留下在途条目。
        assert_eq!(reasm.pending_frames(), 0);
        assert_eq!(reasm.reserved_bytes(), 0);

        // 乱码 datagram（各种长度都只返回错误）。
        for len in 0..40usize {
            let junk = vec![0xA5u8; len];
            assert!(reasm.insert_datagram(&junk, now).is_err());
        }
        let mut valid_datagram = Chunk {
            header: plain_header(51, 0, 1, 10),
            payload: vec![7u8; 10],
        }
        .encode();
        assert_eq!(
            reasm.insert_datagram(&valid_datagram[..15], now),
            Err(ChunkError::HeaderTooShort(15))
        );
        valid_datagram[12] = 0xEE; // 非法 lane
        assert_eq!(
            reasm.insert_datagram(&valid_datagram, now),
            Err(ChunkError::UnknownLane(0xEE))
        );
    }

    #[test]
    fn inconsistent_frame_metadata_is_rejected() {
        let mut reasm = Reassembler::new(ReassemblerConfig::default()).unwrap();
        let now = t0();
        let data = test_frame(3000, 14);
        let chunks = split_frame(60, ChunkLane::Video, &data, None).unwrap();
        reasm
            .insert(&chunks[0].header, &chunks[0].payload, now)
            .unwrap();

        // 同 frame_id、不同 frame_len。
        let mut altered = chunks[1].header;
        altered.frame_len = 2500;
        assert_eq!(
            reasm.insert(&altered, &chunks[1].payload, now),
            Err(ChunkError::InconsistentFrame { frame_id: 60 })
        );
        // 同 frame_id、不同 lane。
        let mut altered = chunks[1].header;
        altered.lane = ChunkLane::Audio;
        assert_eq!(
            reasm.insert(&altered, &chunks[1].payload, now),
            Err(ChunkError::InconsistentFrame { frame_id: 60 })
        );
        // 同 frame_id、不同 chunk_count（数据片仍按原布局，故先撞元数据校验）。
        let mut altered = chunks[1].header;
        altered.chunk_count = 4;
        assert_eq!(
            reasm.insert(&altered, &chunks[1].payload, now),
            Err(ChunkError::InconsistentFrame { frame_id: 60 })
        );
        // 原条目未受影响。
        assert_eq!(reasm.missing_chunks(60), vec![1, 2]);
    }

    #[test]
    fn fec_config_mismatch_and_parity_flag_mismatch_are_rejected() {
        // 重组器启用 FEC，收到不带 FEC 的帧。
        let config = ReassemblerConfig {
            fec: Some(FecScheme::new(3, 2).unwrap()),
            ..ReassemblerConfig::default()
        };
        let mut reasm = Reassembler::new(config).unwrap();
        let now = t0();
        let plain = split_frame(70, ChunkLane::Video, &test_frame(2500, 15), None).unwrap();
        assert_eq!(
            reasm.insert(&plain[0].header, &plain[0].payload, now),
            Err(ChunkError::FecPlanMismatch {
                chunk_count: 3,
                expected: 5
            })
        );

        // FEC 帧里：数据区又不带标记 / 校验区却带标记。
        let fec_chunks = split_frame(
            71,
            ChunkLane::Video,
            &test_frame(2500, 16),
            Some(FecScheme::new(3, 2).unwrap()),
        )
        .unwrap();
        let mut unflagged_parity = fec_chunks[4].header;
        unflagged_parity.flags = 0;
        assert_eq!(
            reasm.insert(&unflagged_parity, &fec_chunks[4].payload, now),
            Err(ChunkError::ParityFlagMismatch { chunk_idx: 4 })
        );
        let mut flagged_data = fec_chunks[1].header;
        flagged_data.flags = FLAG_PARITY;
        assert_eq!(
            reasm.insert(&flagged_data, &fec_chunks[1].payload, now),
            Err(ChunkError::ParityFlagMismatch { chunk_idx: 1 })
        );
        // FEC 模式下所有片必须等长：把末片尾部去掉一半 → 长度不符。
        let short = &fec_chunks[2].payload[..100];
        assert_eq!(
            reasm.insert(&fec_chunks[2].header, short, now),
            Err(ChunkError::PayloadLengthMismatch {
                chunk_idx: 2,
                expected: MAX_CHUNK_PAYLOAD,
                actual: 100
            })
        );
        assert_eq!(reasm.pending_frames(), 0);
    }

    // ---------------- Reassembler（FEC） ----------------

    #[test]
    fn fec_recovers_single_missing_data_chunk_without_retransmit() {
        let scheme = FecScheme::new(3, 2).unwrap();
        let config = ReassemblerConfig {
            fec: Some(scheme),
            ..ReassemblerConfig::default()
        };
        let mut reasm = Reassembler::new(config).unwrap();
        let bytes = test_frame(2500, 20);
        let chunks = split_frame(80, ChunkLane::Video, &bytes, Some(scheme)).unwrap();
        let now = t0();
        // 丢失数据片 1 与校验片 4；按乱序到达 [0, 3, 2] → 第 3 个到达时已收 3 片 = k，触发本地恢复。
        assert_eq!(
            reasm
                .insert(&chunks[0].header, &chunks[0].payload, now)
                .unwrap(),
            InsertOutcome::Stored
        );
        assert_eq!(
            reasm
                .insert(&chunks[3].header, &chunks[3].payload, now)
                .unwrap(),
            InsertOutcome::Stored
        );
        assert_eq!(reasm.missing_chunks(80), vec![1, 2]);
        let outcome = reasm
            .insert(&chunks[2].header, &chunks[2].payload, now)
            .unwrap();
        assert_eq!(
            outcome,
            InsertOutcome::Recovered(ReassembledFrame {
                frame_id: 80,
                lane: ChunkLane::Video,
                bytes: bytes.clone()
            })
        );
        assert_eq!(reasm.pending_frames(), 0);
        assert_eq!(reasm.reserved_bytes(), 0);
        // 迟到的原数据片 1 → Stale。
        assert_eq!(
            reasm
                .insert(&chunks[1].header, &chunks[1].payload, now)
                .unwrap(),
            InsertOutcome::Stale
        );
    }

    #[test]
    fn fec_recovers_two_missing_data_chunks_from_parity() {
        let scheme = FecScheme::new(3, 2).unwrap();
        let config = ReassemblerConfig {
            fec: Some(scheme),
            ..ReassemblerConfig::default()
        };
        let mut reasm = Reassembler::new(config).unwrap();
        let bytes = test_frame(3000, 21); // 3 片：1184+1184+632（填充到 1184）
        let chunks = split_frame(81, ChunkLane::VideoKey, &bytes, Some(scheme)).unwrap();
        let now = t0();
        // 只收到数据片 1 与两片校验：缺数据片 0、2。
        assert_eq!(
            reasm
                .insert(&chunks[1].header, &chunks[1].payload, now)
                .unwrap(),
            InsertOutcome::Stored
        );
        assert_eq!(reasm.missing_chunks(81), vec![0, 2]);
        assert_eq!(
            reasm
                .insert(&chunks[3].header, &chunks[3].payload, now)
                .unwrap(),
            InsertOutcome::Stored
        );
        let outcome = reasm
            .insert(&chunks[4].header, &chunks[4].payload, now)
            .unwrap();
        assert_eq!(
            outcome,
            InsertOutcome::Recovered(ReassembledFrame {
                frame_id: 81,
                lane: ChunkLane::VideoKey,
                bytes
            })
        );
        assert_eq!(reasm.pending_frames(), 0);
    }

    #[test]
    fn fec_complete_without_loss_ignores_late_parity_chunks() {
        let scheme = FecScheme::new(3, 2).unwrap();
        let config = ReassemblerConfig {
            fec: Some(scheme),
            ..ReassemblerConfig::default()
        };
        let mut reasm = Reassembler::new(config).unwrap();
        let bytes = test_frame(2500, 22);
        let chunks = split_frame(82, ChunkLane::Video, &bytes, Some(scheme)).unwrap();
        let now = t0();
        reasm
            .insert(&chunks[0].header, &chunks[0].payload, now)
            .unwrap();
        reasm
            .insert(&chunks[1].header, &chunks[1].payload, now)
            .unwrap();
        // 数据片收齐即完成（不等校验片）。
        assert_eq!(
            reasm
                .insert(&chunks[2].header, &chunks[2].payload, now)
                .unwrap(),
            InsertOutcome::Complete(ReassembledFrame {
                frame_id: 82,
                lane: ChunkLane::Video,
                bytes
            })
        );
        // 随后到达的校验片与重传片都是 Stale，不会留下幽灵帧。
        for idx in [3usize, 4] {
            assert_eq!(
                reasm
                    .insert(&chunks[idx].header, &chunks[idx].payload, now)
                    .unwrap(),
                InsertOutcome::Stale
            );
        }
        assert_eq!(reasm.pending_frames(), 0);
        assert_eq!(reasm.reserved_bytes(), 0);
    }

    #[test]
    fn fec_single_shard_frame_parity_tail_is_truncated_away() {
        // k=1, m=1：单数据片 7 字节 + 1 校验片；丢数据片，用校验片恢复（系数为 1，校验片即数据）。
        let scheme = FecScheme::new(1, 1).unwrap();
        let config = ReassemblerConfig {
            fec: Some(scheme),
            ..ReassemblerConfig::default()
        };
        let mut reasm = Reassembler::new(config).unwrap();
        let bytes = b"payload".to_vec();
        let chunks = split_frame(83, ChunkLane::Audio, &bytes, Some(scheme)).unwrap();
        assert_eq!(chunks.len(), 2);
        let now = t0();
        let outcome = reasm
            .insert(&chunks[1].header, &chunks[1].payload, now)
            .unwrap();
        assert_eq!(
            outcome,
            InsertOutcome::Recovered(ReassembledFrame {
                frame_id: 83,
                lane: ChunkLane::Audio,
                bytes
            })
        );
    }

    #[test]
    fn fec_frame_with_only_parity_is_still_incomplete() {
        let scheme = FecScheme::new(3, 2).unwrap();
        let config = ReassemblerConfig {
            fec: Some(scheme),
            ..ReassemblerConfig::default()
        };
        let mut reasm = Reassembler::new(config).unwrap();
        let bytes = test_frame(2500, 23);
        let chunks = split_frame(84, ChunkLane::Video, &bytes, Some(scheme)).unwrap();
        let now = t0();
        // 仅 2 片校验（< k=3）不能恢复。
        assert_eq!(
            reasm
                .insert(&chunks[3].header, &chunks[3].payload, now)
                .unwrap(),
            InsertOutcome::Stored
        );
        assert_eq!(
            reasm
                .insert(&chunks[4].header, &chunks[4].payload, now)
                .unwrap(),
            InsertOutcome::Stored
        );
        assert_eq!(reasm.missing_chunks(84), vec![0, 1, 2]);
        assert!(reasm.contains(84));
    }

    // ---------------- 优先级抢占调度 ----------------

    fn frame_chunks(id: u32, lane: ChunkLane, len: usize) -> Vec<Chunk> {
        let data = test_frame(len, u8::try_from(id % 200).unwrap());
        split_frame(id, lane, &data, None).unwrap()
    }

    #[test]
    fn scheduler_drains_control_then_audio_then_videokey_then_video_then_file() {
        let mut sched = ChunkScheduler::unbounded();
        // 入队顺序故意反着来：File, Video, VideoKey, Audio, Control（每帧 2 片）。
        let lanes = [
            ChunkLane::File,
            ChunkLane::Video,
            ChunkLane::VideoKey,
            ChunkLane::Audio,
            ChunkLane::Control,
        ];
        for (i, lane) in lanes.into_iter().enumerate() {
            let id = u32::try_from(i + 1).unwrap();
            sched.enqueue_frame(frame_chunks(id, lane, 1500)).unwrap();
        }
        assert_eq!(sched.pending_frames(), 5);
        assert!(!sched.is_empty());
        let mut order = Vec::new();
        while let Some(chunk) = sched.next_chunk() {
            order.push((chunk.header.lane, chunk.header.chunk_idx));
        }
        assert_eq!(
            order,
            vec![
                (ChunkLane::Control, 0),
                (ChunkLane::Control, 1),
                (ChunkLane::Audio, 0),
                (ChunkLane::Audio, 1),
                (ChunkLane::VideoKey, 0),
                (ChunkLane::VideoKey, 1),
                (ChunkLane::Video, 0),
                (ChunkLane::Video, 1),
                (ChunkLane::File, 0),
                (ChunkLane::File, 1),
            ]
        );
        assert!(sched.is_empty());
        assert_eq!(sched.pending_bytes(), 0);
        assert_eq!(sched.pending_chunks(), 0);
        assert_eq!(sched.pending_frames(), 0);
    }

    #[test]
    fn scheduler_preempts_large_video_frame_at_chunk_granularity() {
        let mut sched = ChunkScheduler::unbounded();
        // 大视频帧：5 片（5000 字节）。
        sched
            .enqueue_frame(frame_chunks(1, ChunkLane::Video, 5000))
            .unwrap();
        assert_eq!(sched.pending_frames(), 1);
        // 先发 2 片。
        assert_eq!(sched.next_chunk().unwrap().header.chunk_idx, 0);
        assert_eq!(sched.next_chunk().unwrap().header.chunk_idx, 1);
        // 音频帧（2 片）插入 → 下一次 next_chunk 立即抢占。
        sched
            .enqueue_frame(frame_chunks(2, ChunkLane::Audio, 1500))
            .unwrap();
        let c = sched.next_chunk().unwrap();
        assert_eq!(
            (c.header.lane, c.header.frame_id, c.header.chunk_idx),
            (ChunkLane::Audio, 2, 0)
        );
        let c = sched.next_chunk().unwrap();
        assert_eq!((c.header.lane, c.header.chunk_idx), (ChunkLane::Audio, 1));
        // 音频发完自动移除，回到被打断的视频帧第 2 片。
        let c = sched.next_chunk().unwrap();
        assert_eq!(
            (c.header.lane, c.header.frame_id, c.header.chunk_idx),
            (ChunkLane::Video, 1, 2)
        );
        // 视频帧发到一半，控制帧（1 片）插入 → 抢占。
        sched
            .enqueue_frame(frame_chunks(3, ChunkLane::Control, 50))
            .unwrap();
        let c = sched.next_chunk().unwrap();
        assert_eq!(
            (c.header.lane, c.header.frame_id, c.header.chunk_idx),
            (ChunkLane::Control, 3, 0)
        );
        // 继续发完视频帧 3、4。
        let c = sched.next_chunk().unwrap();
        assert_eq!((c.header.lane, c.header.chunk_idx), (ChunkLane::Video, 3));
        let c = sched.next_chunk().unwrap();
        assert_eq!((c.header.lane, c.header.chunk_idx), (ChunkLane::Video, 4));
        assert!(sched.next_chunk().is_none());
        assert_eq!(sched.pending_frames(), 0);
        assert_eq!(sched.pending_bytes(), 0);
    }

    #[test]
    fn scheduler_is_fifo_within_same_lane_and_sorted_within_frame() {
        let mut sched = ChunkScheduler::unbounded();
        sched
            .enqueue_frame(frame_chunks(10, ChunkLane::Video, 2500))
            .unwrap();
        sched
            .enqueue_frame(frame_chunks(11, ChunkLane::Video, 1500))
            .unwrap();
        // 同 lane 的走廊视频帧不能插到前一个视频帧中间。
        let mut ids = Vec::new();
        while let Some(chunk) = sched.next_chunk() {
            ids.push((chunk.header.frame_id, chunk.header.chunk_idx));
        }
        assert_eq!(ids, vec![(10, 0), (10, 1), (10, 2), (11, 0), (11, 1)]);

        // 入队时乱序的 chunk 会被按 chunk_idx 排序。
        let mut shuffled = frame_chunks(12, ChunkLane::VideoKey, 2500);
        shuffled.reverse();
        sched.enqueue_frame(shuffled).unwrap();
        let mut order = Vec::new();
        while let Some(chunk) = sched.next_chunk() {
            order.push(chunk.header.chunk_idx);
        }
        assert_eq!(order, vec![0, 1, 2]);
    }

    #[test]
    fn scheduler_pending_bytes_tracks_emission() {
        let mut sched = ChunkScheduler::unbounded();
        // 3000 字节帧：1184 + 1184 + 632。
        sched
            .enqueue_frame(frame_chunks(20, ChunkLane::Video, 3000))
            .unwrap();
        assert_eq!(sched.pending_bytes(), 3000);
        assert_eq!(sched.pending_chunks(), 3);
        assert_eq!(sched.lane_pending_bytes(ChunkLane::Video), 3000);
        assert_eq!(sched.lane_pending_bytes(ChunkLane::Control), 0);
        sched.next_chunk().unwrap();
        assert_eq!(sched.pending_bytes(), 3000 - 1184);
        assert_eq!(sched.pending_chunks(), 2);
        assert_eq!(sched.pending_frames(), 1);
        sched.next_chunk().unwrap();
        assert_eq!(sched.pending_bytes(), 632);
        let last = sched.next_chunk().unwrap();
        assert_eq!(last.payload.len(), 632);
        assert_eq!(sched.pending_bytes(), 0);
        // 最后一片已取出后，帧计数立即归零（即便内部队列条目延迟弹出）。
        assert_eq!(sched.pending_frames(), 0);
        assert!(sched.is_empty());
        assert!(sched.next_chunk().is_none());
    }

    #[test]
    fn scheduler_limits_reject_with_backpressure_per_lane() {
        // 每 lane 上限：4000 字节、1 帧。
        let mut sched = ChunkScheduler::with_limits(SchedulerLimits {
            max_queued_bytes: 4000,
            max_queued_frames: 1,
        });
        sched
            .enqueue_frame(frame_chunks(30, ChunkLane::Video, 2500))
            .unwrap();
        // 同 lane 第二帧：帧数超限（即使字节数够）。
        assert_eq!(
            sched.enqueue_frame(frame_chunks(31, ChunkLane::Video, 100)),
            Err(SchedulerError::FrameLimit { limit: 1 })
        );
        // 其它 lane 不受影响（上限按 lane 独立计）。
        sched
            .enqueue_frame(frame_chunks(32, ChunkLane::Control, 100))
            .unwrap();
        assert_eq!(sched.lane_pending_bytes(ChunkLane::Control), 100);
        // 再进视频帧：该 lane 已排 2500，加上 1600 共 4100 > 4000 → 字节超限被拒（整帧）。
        assert_eq!(
            sched.enqueue_frame(frame_chunks(33, ChunkLane::Video, 1600)),
            Err(SchedulerError::ByteLimit {
                needed: 4100,
                limit: 4000
            })
        );
        // 上面被拒的帧没有污染队列。
        assert_eq!(sched.pending_frames(), 2);
        assert_eq!(sched.lane_pending_bytes(ChunkLane::Video), 2500);
        // 控制帧先出（优先级），视频帧仍在。
        assert_eq!(sched.next_chunk().unwrap().header.lane, ChunkLane::Control);
        let mut emitted_video = 0usize;
        while let Some(chunk) = sched.next_chunk() {
            assert_eq!(chunk.header.lane, ChunkLane::Video);
            emitted_video += 1;
        }
        assert_eq!(emitted_video, 3);
        // 现在视频 lane 空了，可以入队。
        sched
            .enqueue_frame(frame_chunks(34, ChunkLane::Video, 3500))
            .unwrap();
        assert_eq!(sched.lane_pending_bytes(ChunkLane::Video), 3500);
    }

    #[test]
    fn scheduler_rejects_malformed_frame_enqueues() {
        let mut sched = ChunkScheduler::unbounded();
        assert_eq!(
            sched.enqueue_frame(Vec::new()),
            Err(SchedulerError::EmptyFrame)
        );

        // frame_id 不一致。
        let mut mixed = frame_chunks(40, ChunkLane::Video, 2500);
        mixed[1].header.frame_id = 41;
        assert_eq!(
            sched.enqueue_frame(mixed),
            Err(SchedulerError::InconsistentFrame)
        );

        // lane 不一致。
        let mut mixed = frame_chunks(40, ChunkLane::Video, 2500);
        mixed[2].header.lane = ChunkLane::Audio;
        assert_eq!(
            sched.enqueue_frame(mixed),
            Err(SchedulerError::InconsistentFrame)
        );

        // 重复 chunk_idx。
        let mut dup = frame_chunks(40, ChunkLane::Video, 2500);
        dup[2].header.chunk_idx = 1;
        assert_eq!(
            sched.enqueue_frame(dup),
            Err(SchedulerError::DuplicateChunkIndex(1))
        );

        // 空载荷 / 超长载荷。
        let mut empty_payload = frame_chunks(40, ChunkLane::Video, 100);
        empty_payload[0].payload.clear();
        assert_eq!(
            sched.enqueue_frame(empty_payload),
            Err(SchedulerError::InvalidChunk(ChunkError::EmptyPayload))
        );
        let mut huge = frame_chunks(40, ChunkLane::Video, 100);
        huge[0].payload = vec![0u8; MAX_CHUNK_PAYLOAD + 1];
        assert!(matches!(
            sched.enqueue_frame(huge),
            Err(SchedulerError::InvalidChunk(
                ChunkError::PayloadTooLong { .. }
            ))
        ));

        // 全部被拒后调度器为空。
        assert!(sched.is_empty());
        assert_eq!(sched.pending_frames(), 0);
        assert_eq!(sched.pending_bytes(), 0);
    }

    #[test]
    fn scheduler_default_is_unbounded() {
        let mut sched = ChunkScheduler::default();
        for id in 0..100u32 {
            sched
                .enqueue_frame(frame_chunks(id + 1, ChunkLane::File, 100))
                .unwrap();
        }
        assert_eq!(sched.pending_frames(), 100);
        assert_eq!(sched.pending_bytes(), 10_000);
        let mut count = 0;
        while sched.next_chunk().is_some() {
            count += 1;
        }
        assert_eq!(count, 100);
    }

    // ---------------- TokenBucket ----------------

    #[test]
    fn token_bucket_burst_then_paced_by_rate() {
        // 800 kbps = 100_000 B/s；桶深 1200 字节（一片）。
        let mut bucket = TokenBucket::new(800, 1200);
        assert_eq!(bucket.rate_kbps(), 800);
        assert_eq!(bucket.burst_bytes(), 1200);
        assert_eq!(bucket.rate_bytes_per_sec(), 100_000);
        let start = t0();
        // 满桶：首片立即通过。
        assert_eq!(bucket.try_consume(1200, start), None);
        // 桶空：需等 1200 / 100_000 s = 12ms；不扣减。
        assert_eq!(bucket.try_consume(1200, start), Some(ms(12)));
        // 同一时刻再问还是 12ms（未扣减、未推进）。
        assert_eq!(bucket.try_consume(1200, start), Some(ms(12)));
        // 过了 5ms：已攒 500 字节，还差 700 → 7ms。
        assert_eq!(bucket.try_consume(1200, start + ms(5)), Some(ms(7)));
        // 到了 12ms：攒满 1200，放行。
        assert_eq!(bucket.try_consume(1200, start + ms(12)), None);
        // 紧接着下一片又要等 12ms。
        assert_eq!(bucket.try_consume(1200, start + ms(12)), Some(ms(12)));
    }

    #[test]
    fn token_bucket_handles_partial_burst_and_oversized_requests() {
        // 800 kbps = 100_000 B/s；桶深 2400。
        let mut bucket = TokenBucket::new(800, 2400);
        let start = t0();
        assert_eq!(bucket.try_consume(1000, start), None);
        assert_eq!(bucket.try_consume(1000, start), None);
        // 剩 400，要 1000 → 缺 600 → 6ms。
        assert_eq!(bucket.try_consume(1000, start), Some(ms(6)));
        assert_eq!(bucket.try_consume(1000, start + ms(6)), None);

        // 单次请求大于桶深：先攒满也只能放一部分额度，但 try_consume 只需攒够 need（不受桶深限制）。
        let mut bucket = TokenBucket::new(800, 1200);
        let start = t0();
        // 满桶 1200，要 2400 → 缺 1200 → 12ms；12ms 后攒到 2400（超过桶深？桶深 1200 封顶）。
        // 注：令牌上限即桶深 1200，所以 2400 的请求永远攒不够——这里刻意验证封顶行为：
        // 12ms 后 tokens = 1200，仍缺 1200 → 还是 12ms。
        assert_eq!(bucket.try_consume(2400, start), Some(ms(12)));
        assert_eq!(bucket.try_consume(2400, start + ms(12)), Some(ms(12)));
        // 合理用法：按片消费（≤ 桶深）即可正常推进。
        assert_eq!(bucket.try_consume(1200, start + ms(12)), None);
    }

    #[test]
    fn token_bucket_rate_changes_and_zero_rate() {
        let mut bucket = TokenBucket::new(800, 1200);
        let start = t0();
        assert_eq!(bucket.try_consume(1200, start), None);
        assert_eq!(bucket.try_consume(1200, start), Some(ms(12)));
        // 提速到 1600 kbps（200_000 B/s）：6ms 就够一片。
        bucket.set_rate_kbps(1600);
        assert_eq!(bucket.rate_kbps(), 1600);
        assert_eq!(bucket.try_consume(1200, start + ms(6)), None);
        // 降到 0：暂停，额度不足时返回 Duration::MAX。
        bucket.set_rate_kbps(0);
        let wait = bucket.try_consume(1200, start + ms(7));
        assert_eq!(wait, Some(Duration::MAX));
        // 过了很久也不会攒出额度。
        let paused_until = start + Duration::from_secs(3600);
        assert_eq!(bucket.try_consume(1200, paused_until), Some(Duration::MAX));
        // 恢复速率：从暂停期间最后一次尝试起按新速率累计，1ms 攒 100 字节。
        bucket.set_rate_kbps(800);
        let resume = paused_until + ms(1);
        assert_eq!(bucket.try_consume(100, resume), None);
        assert_eq!(bucket.try_consume(100, resume + ms(1)), None);
    }

    #[test]
    fn token_bucket_tolerates_clock_rewind_and_zero_byte_requests() {
        let mut bucket = TokenBucket::new(800, 1200);
        let start = t0();
        assert_eq!(bucket.try_consume(1200, start), None);
        // 时钟回退：不补令牌、不倒扣、不 panic。
        assert_eq!(
            bucket.try_consume(1200, start.checked_sub(ms(50)).unwrap()),
            Some(ms(12))
        );
        // 仍然从 start 时刻起按 12ms 计。
        assert_eq!(bucket.try_consume(1200, start + ms(12)), None);
        // 0 字节请求恒放行。
        assert_eq!(bucket.try_consume(0, start + ms(12)), None);
        // 桶深 0：任何正字节请求都要等（按 1/rate 向上取整）。
        let mut zero_burst = TokenBucket::new(800, 0);
        assert_eq!(
            zero_burst.try_consume(1, start),
            Some(Duration::from_nanos(10_000))
        );
    }

    // ---------------- NackTracker ----------------

    fn nack_config() -> NackConfig {
        NackConfig {
            interval: ms(20),
            min_nack_gap: ms(10),
            max_indices_per_nack: 64,
            max_frames: 64,
        }
    }

    #[test]
    fn nack_tracker_batches_missing_indices_in_order() {
        let mut tracker = NackTracker::new(nack_config());
        let start = t0();
        assert!(tracker.poll_nack(start).is_none());
        tracker.note_missing(7, 5);
        tracker.note_missing(7, 1);
        tracker.note_missing(7, 3);
        // 重复记录幂等。
        tracker.note_missing(7, 3);
        tracker.note_missing(7, 1);
        assert_eq!(tracker.missing_count(7), 3);
        let nack = tracker.poll_nack(start).unwrap();
        assert_eq!(
            nack,
            NackFrame {
                frame_id: 7,
                chunk_indices: vec![1, 3, 5]
            }
        );
    }

    #[test]
    fn nack_tracker_enforces_min_gap_between_nacks() {
        let mut tracker = NackTracker::new(nack_config());
        let start = t0();
        tracker.note_missing(1, 0);
        tracker.note_missing(2, 0);
        assert_eq!(tracker.poll_nack(start).unwrap().frame_id, 1);
        // 10ms 内另一个帧有缺失也不产出（总速率限制）。
        assert!(tracker.poll_nack(start + ms(5)).is_none());
        assert!(tracker.poll_nack(start + ms(9)).is_none());
        // 满 10ms → 产出帧 2。
        let nack = tracker.poll_nack(start + ms(10)).unwrap();
        assert_eq!(nack.frame_id, 2);
        assert_eq!(nack.chunk_indices, vec![0]);
    }

    #[test]
    fn nack_tracker_does_not_repeat_same_missing_within_interval() {
        let mut tracker = NackTracker::new(nack_config());
        let start = t0();
        tracker.note_missing(9, 2);
        tracker.note_missing(9, 4);
        let first = tracker.poll_nack(start).unwrap();
        assert_eq!(first.chunk_indices, vec![2, 4]);
        // 过了总间隔（10ms）但未过单缺失间隔（20ms）：同一缺失不重报。
        assert!(tracker.poll_nack(start + ms(10)).is_none());
        assert!(tracker.poll_nack(start + ms(19)).is_none());
        // 满 20ms → 重新上报同一批。
        let second = tracker.poll_nack(start + ms(20)).unwrap();
        assert_eq!(second.chunk_indices, vec![2, 4]);
        // 中途新增的缺失：下一个可用 poll 就带上，不必等旧缺失的 interval。
        tracker.note_missing(9, 7);
        assert!(tracker.poll_nack(start + ms(25)).is_none(), "总间隔未到");
        let third = tracker.poll_nack(start + ms(30)).unwrap();
        assert_eq!(third.chunk_indices, vec![7]);
    }

    #[test]
    fn nack_tracker_respects_batch_size_and_spreads_batches() {
        let mut config = nack_config();
        config.max_indices_per_nack = 2;
        let mut tracker = NackTracker::new(config);
        let start = t0();
        for idx in [8u16, 1, 5, 3, 2] {
            tracker.note_missing(5, idx);
        }
        // 第 1 拍：从未报过的里挑最小的两个。
        assert_eq!(tracker.poll_nack(start).unwrap().chunk_indices, vec![1, 2]);
        // 第 2 拍（+10ms）：1、2 还在 20ms 重报窗口内，报下一批 3、5。
        assert_eq!(
            tracker.poll_nack(start + ms(10)).unwrap().chunk_indices,
            vec![3, 5]
        );
        // 第 3 拍（+20ms）：8 从未报过最优先，剩下一个名额给最早报过的 1（恰满 20ms）→ 升序 [1, 8]。
        assert_eq!(
            tracker.poll_nack(start + ms(20)).unwrap().chunk_indices,
            vec![1, 8]
        );
        // 第 4 拍（+30ms）：可报候选按上次上报时刻排序为 2（0ms）、3/5（10ms）→ 取 [2, 3]。
        assert_eq!(
            tracker.poll_nack(start + ms(30)).unwrap().chunk_indices,
            vec![2, 3]
        );
        // 第 5 拍（+40ms）：候选 5（10ms）、1/8（20ms）→ 取 [5, 1] → 升序 [1, 5]。
        assert_eq!(
            tracker.poll_nack(start + ms(40)).unwrap().chunk_indices,
            vec![1, 5]
        );
    }

    #[test]
    fn nack_tracker_clears_on_received_and_on_complete() {
        let mut tracker = NackTracker::new(nack_config());
        let start = t0();
        tracker.note_missing_chunks(3, &[0, 1, 2, 3]);
        assert_eq!(tracker.missing_count(3), 4);
        // 重传到达：移除该下标。
        tracker.note_received(3, 1);
        tracker.note_received(3, 3);
        assert_eq!(tracker.missing_count(3), 2);
        let nack = tracker.poll_nack(start).unwrap();
        assert_eq!(nack.chunk_indices, vec![0, 2]);
        // 帧完成：整帧清除，之后不再上报。
        tracker.on_frame_complete(3);
        assert_eq!(tracker.missing_count(3), 0);
        assert_eq!(tracker.tracked_frames(), 0);
        assert!(tracker.poll_nack(start + ms(50)).is_none());
        // 收到未知帧/已清除帧的 note_received 是安全的 no-op。
        tracker.note_received(3, 0);
        tracker.note_received(999, 0);
        assert_eq!(tracker.tracked_frames(), 0);
        // 全部缺失都收到后帧记录自动清掉。
        tracker.note_missing(4, 0);
        assert_eq!(tracker.tracked_frames(), 1);
        tracker.note_received(4, 0);
        assert_eq!(tracker.tracked_frames(), 0);
    }

    #[test]
    fn nack_tracker_evicts_oldest_frame_beyond_max_frames() {
        let mut config = nack_config();
        config.max_frames = 2;
        let mut tracker = NackTracker::new(config);
        let start = t0();
        tracker.note_missing(10, 0);
        tracker.note_missing(11, 0);
        tracker.note_missing(12, 0); // 淘汰最旧的 10
        assert_eq!(tracker.tracked_frames(), 2);
        assert_eq!(tracker.missing_count(10), 0);
        assert_eq!(tracker.missing_count(11), 1);
        assert_eq!(tracker.missing_count(12), 1);
        let nack = tracker.poll_nack(start).unwrap();
        assert_eq!(nack.frame_id, 11);
    }

    #[test]
    fn nack_tracker_zero_config_is_clamped_and_clear_resets_gap() {
        let tracker_cfg = NackConfig {
            interval: ms(20),
            min_nack_gap: ms(10),
            max_indices_per_nack: 0,
            max_frames: 0,
        };
        let mut tracker = NackTracker::new(tracker_cfg);
        assert_eq!(tracker.config().max_indices_per_nack, 1);
        assert_eq!(tracker.config().max_frames, 1);
        let start = t0();
        tracker.note_missing(1, 0);
        tracker.note_missing(1, 1);
        tracker.note_missing(2, 0); // max_frames=1 淘汰帧 1
        assert_eq!(tracker.missing_count(1), 0);
        let nack = tracker.poll_nack(start).unwrap();
        assert_eq!(nack.frame_id, 2);
        // clear 重置总间隔，可立即再报。
        tracker.note_missing(2, 5);
        assert!(tracker.poll_nack(start + ms(1)).is_none());
        tracker.clear();
        assert_eq!(tracker.tracked_frames(), 0);
        tracker.note_missing(3, 0);
        assert_eq!(tracker.poll_nack(start + ms(1)).unwrap().frame_id, 3);
    }

    #[test]
    fn nack_tracker_selects_lowest_frame_id_first() {
        let mut tracker = NackTracker::new(nack_config());
        let start = t0();
        tracker.note_missing(20, 0);
        tracker.note_missing(5, 1);
        let nack = tracker.poll_nack(start).unwrap();
        assert_eq!(nack.frame_id, 5);
        assert_eq!(nack.chunk_indices, vec![1]);
    }

    // ---------------- RetransmitSet ----------------

    #[test]
    fn retransmit_set_dedups_filters_and_rate_limits() {
        // 4000 字节 → 4 片（下标 0..=3）。
        let chunks = split_frame(50, ChunkLane::Video, &test_frame(4000, 30), None).unwrap();
        // 构造一个含重复、越界、未知帧的 NACK。
        let nack = NackFrame {
            frame_id: 50,
            chunk_indices: vec![3, 1, 3, 9, 1, 0],
        };
        let mut set = RetransmitSet::new(ms(30));
        assert_eq!(set.min_interval(), ms(30));
        let start = t0();
        let first = set.select_indices(&nack, &chunks, start);
        assert_eq!(first, vec![0, 1, 3], "去重、升序、跳过不存在的 9");
        // 限频窗口内同一 NACK 不再重发。
        assert_eq!(
            set.select_indices(&nack, &chunks, start + ms(10)),
            Vec::<u16>::new()
        );
        assert_eq!(
            set.select_indices(&nack, &chunks, start + ms(29)),
            Vec::<u16>::new()
        );
        // 满窗口后可重发（只重发未超窗的；这里全部同时到期）。
        assert_eq!(
            set.select_indices(&nack, &chunks, start + ms(30)),
            vec![0, 1, 3]
        );
        // 不同帧的 NACK 各自独立限频；该帧的 chunk 不存在时全部跳过。
        let other = NackFrame {
            frame_id: 51,
            chunk_indices: vec![0, 1],
        };
        assert_eq!(
            set.select_indices(&other, &chunks, start + ms(30)),
            Vec::<u16>::new()
        );
        // 部分到期的混合情况：40ms 时 0/1/3 在 30ms 时刻重发过（只过 10ms），下标 2 从未重发。
        let mixed = NackFrame {
            frame_id: 50,
            chunk_indices: vec![0, 2],
        };
        assert_eq!(set.select_indices(&mixed, &chunks, start + ms(40)), vec![2]);
        // 60ms 时下标 0 距上次重发（30ms）满 30ms，放行。
        assert_eq!(set.select_indices(&mixed, &chunks, start + ms(60)), vec![0]);
    }

    #[test]
    fn retransmit_set_returns_cloned_chunks_ready_to_enqueue() {
        let chunks = split_frame(60, ChunkLane::Video, &test_frame(3000, 31), None).unwrap();
        let nack = NackFrame {
            frame_id: 60,
            chunk_indices: vec![2, 0, 2],
        };
        let mut set = RetransmitSet::new(ms(20));
        let start = t0();
        let selected = set.select_chunks(&nack, &chunks, start);
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].header.chunk_idx, 0);
        assert_eq!(selected[1].header.chunk_idx, 2);
        assert_eq!(selected[0].payload, chunks[0].payload);
        assert_eq!(selected[1].payload, chunks[2].payload);
        // 可以原样喂回调度器。
        let mut sched = ChunkScheduler::unbounded();
        sched.enqueue_frame(selected).unwrap();
        assert_eq!(sched.pending_chunks(), 2);
        // 窗口内再次请求为空。
        assert_eq!(
            set.select_chunks(&nack, &chunks, start + ms(5)),
            Vec::<Chunk>::new()
        );
    }

    #[test]
    fn nack_and_retransmit_end_to_end_flow() {
        // 简化闭环：接收端缺片 → poll_nack → 发送端重发 → 接收端补齐并完成。
        let bytes = test_frame(2000, 32);
        let chunks = split_frame(77, ChunkLane::Video, &bytes, None).unwrap();
        assert_eq!(chunks.len(), 2); // data 0,1

        let mut reasm = Reassembler::new(ReassemblerConfig::default()).unwrap();
        let mut tracker = NackTracker::new(nack_config());
        let mut sender = RetransmitSet::new(ms(20));
        let start = t0();
        // 只收到数据片 0，数据片 1 丢失。
        reasm
            .insert(&chunks[0].header, &chunks[0].payload, start)
            .unwrap();
        for idx in reasm.missing_chunks(77) {
            tracker.note_missing(77, idx);
        }
        assert_eq!(tracker.missing_count(77), 1);
        let nack = tracker.poll_nack(start).unwrap();
        assert_eq!(
            nack,
            NackFrame {
                frame_id: 77,
                chunk_indices: vec![1]
            }
        );
        let resend = sender.select_chunks(&nack, &chunks, start);
        assert_eq!(resend.len(), 1);
        let outcome = reasm
            .insert(&resend[0].header, &resend[0].payload, start + ms(20))
            .unwrap();
        tracker.on_frame_complete(77);
        assert_eq!(
            outcome,
            InsertOutcome::Complete(ReassembledFrame {
                frame_id: 77,
                lane: ChunkLane::Video,
                bytes
            })
        );
        assert_eq!(tracker.tracked_frames(), 0);
    }
}
