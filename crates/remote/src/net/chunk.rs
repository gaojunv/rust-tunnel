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
mod tests;
