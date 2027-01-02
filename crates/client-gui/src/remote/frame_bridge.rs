//! 帧桥协议（方案 B1 第 2 阶段）：主进程引擎 → 会话窗口子进程的**共享内存帧槽**线格式与
//! 三缓冲索引协商。本文件只有纯字节布局与纯状态机，不碰任何 OS 原语——共享内存映射、命名
//! 事件/管道唤醒在后续阶段接入（见 `.workbuddy/design/session-window-process-split.md`）。
//!
//! # 为什么是「共享内存 + 三缓冲」而不是管道
//!
//! 4K NV12 一帧约 12.4 MB（`3840*2160*3/2`），60 fps 即 740 MB/s：走命名管道/本地 socket
//! 要多两次内核态拷贝且吞吐吃紧；共享内存只付一次 memcpy（生产方写槽）且子进程可零拷贝
//! 读自己持有的槽。补丁帧（脏矩形）只有几十 KB～几 MB，同样走槽。
//!
//! # 内存布局（单会话窗口进程一份区域）
//!
//! ```text
//! offset 0                     区域头 RegionHeader（固定 64 字节，见 [`REGION_HEADER_LEN`]）
//! offset 64                    slot 0 ｜ 64 字节槽头 SlotHeader + payload_capacity 字节负载 + 对齐填充
//! offset 64 + stride           slot 1
//! offset 64 + 2*stride         slot 2
//! ```
//!
//! 区域总长 = `REGION_HEADER_LEN + SLOT_COUNT * slot_stride`（[`RegionLayout::plan`] 唯一算出，
//! 写端建区与读端校验都用它）。所有多字节整数一律**小端**，逐字段写字节数组——不 transmute
//! 结构体，跨编译器/跨架构（Windows x64 ↔ macOS arm64）位级稳定，也便于内存转储人工辨认魔数。
//!
//! 区域头里偏移 `36..40`（[`MIDDLE_WORD_OFFSET`]）的 4 个保留字节用作**跨进程三缓冲交换位**
//! （一个 `AtomicU32`，编码见 [`encode_middle`]）。生产方静态写出的区域头该处为 0（
//! [`MIDDLE_EMPTY`]）；运行期双方只用原子指令读写这 4 字节，[`RegionHeader::encode`] /
//! [`RegionHeader::decode`] 不碰保留字节，因此读写它不会破坏区域头校验。
//!
//! # 三缓冲索引协商（[`TripleBuffer`]）
//!
//! 3 个槽里：一个归**生产方**（写当前帧）、一个归**消费方**（正在上屏的帧）、一个挂在**交换位**
//! `middle` 上待取。生产方写完 `publish` 把写槽与 `middle` 交换；消费方 `acquire` 把 `middle`
//! 与自己的持有槽交换，交换前后不等即「有新帧」。不变量：三者始终是 3 个互不相同的槽，因此
//! 生产方永远不会覆盖消费方正持有的槽（无撕裂），消费方 `acquire` 拿到的永远是**最近一次**
//! `publish` 的完整槽（不会读到只写了一半的帧）。
//!
//! 共享内存里只有 `middle` 是原子字（`AtomicU32`，编码见 [`encode_middle`]：低 31 位 =
//! `slot + 1`，最高位 = 新鲜标志 [`MIDDLE_FRESH_BIT`]）；生产方/消费方的持有槽是各自进程里的
//! 私有变量。本模块的 [`TripleBuffer`] 是同一状态机的纯内存模型：字段全是普通 `u8`/`u32`，
//! 测试直接驱动它验证交换语义与不变量，第 3 阶段接入共享内存时把 `middle` 换成原子字即可，
//! 行为逐条对应。
//!
//! # 槽头字段（[`SlotHeader`]，固定 64 字节）
//!
//! | 偏移 | 长度 | 字段 | 说明 |
//! |---|---|---|---|
//! | 0 | 8 | 魔数 | [`SLOT_MAGIC`] |
//! | 8 | 1 | `kind` | [`FrameKind`]：NV12 全帧 / RGBA 全帧 / NV12 补丁 |
//! | 9 | 3 | 保留 | 必须为 0 |
//! | 12 | 4 | `display` | 来源显示器编号 |
//! | 16 | 4 | `width` | 帧宽（编码尺寸） |
//! | 20 | 4 | `height` | 帧高 |
//! | 24 | 8 | `seq` | 帧序号（对端递增，同 `DecodedFrame::seq`） |
//! | 32 | 8 | `capture_ts_us` | 采集完成时刻（被控端单调时钟 µs，0 = 未知） |
//! | 40 | 16 | `rect` | `(x, y, width, height)`：补丁目标矩形；全帧恒 `(0,0,width,height)` |
//! | 56 | 4 | `payload_len` | 负载字节数（按 kind 与几何**唯一确定**，必须相等） |
//! | 60 | 4 | 保留 | 必须为 0 |
//!
//! 负载紧跟在槽头后（偏移 64）：NV12 全帧/补丁 = Y 平面（`rw*rh`）‖ UV 平面（`rw*rh/2`）；
//! RGBA 全帧 = `w*h*4`。补丁的紧包布局与 `ScreenPatch::nv12` / `DecodedNv12::apply_patch`
//! 完全一致（矩形坐标、宽高全为偶数）。

use std::sync::atomic::{AtomicU32, Ordering};

/// 共享内存区头魔数（8 字节 ASCII，内存转储里可直接辨认）。
pub const REGION_MAGIC: [u8; 8] = *b"RTFRMBRG";
/// 槽头魔数。
pub const SLOT_MAGIC: [u8; 8] = *b"RTFRMSLT";
/// 线格式版本。布局任何不兼容改动都必须抬版（读端见到未知版本整区拒用，不猜）。
pub const PROTO_VERSION: u16 = 1;
/// 区域头固定长度（字节）。
pub const REGION_HEADER_LEN: usize = 64;
/// 槽头固定长度（字节）；负载从槽偏移 64 开始，天然 64 字节对齐。
pub const SLOT_HEADER_LEN: usize = 64;
/// 槽数量：三缓冲恰好 3 个（见模块文档）。
pub const SLOT_COUNT: u16 = 3;
/// 槽步长对齐粒度（字节）：缓存行友好，也保证负载首地址至少 64 字节对齐。
pub const ALIGN: usize = 64;
/// 单边最大像素尺寸（8192×8192 上限够覆盖 8K 桌面）。
pub const MAX_DIMENSION: u32 = 8192;
/// 单个槽负载上限（128 MiB）：8K RGBA 约 265 MB 放不下是有意的——超限走别的通道/降分辨率，
/// 不在共享内存里留超大槽。
pub const MAX_PAYLOAD_BYTES: u32 = 128 * 1024 * 1024;
/// 区域头 `flags` 位：生产方支持 NV12 补丁帧（脏矩形增量）。
pub const FLAG_NV12_PATCH: u32 = 1;

// ── 区域头字段偏移 ──────────────────────────────────────────────────
const REGION_OFF_MAGIC: usize = 0;
const REGION_OFF_VERSION: usize = 8;
const REGION_OFF_HEADER_LEN: usize = 10;
const REGION_OFF_SLOT_COUNT: usize = 12;
const REGION_OFF_SLOT_HEADER_LEN: usize = 14;
const REGION_OFF_SLOT_STRIDE: usize = 16;
const REGION_OFF_PAYLOAD_CAP: usize = 20;
const REGION_OFF_TOTAL_LEN: usize = 24;
const REGION_OFF_FLAGS: usize = 32;

// ── 槽头字段偏移 ────────────────────────────────────────────────────
const SLOT_OFF_MAGIC: usize = 0;
const SLOT_OFF_KIND: usize = 8;
const SLOT_OFF_DISPLAY: usize = 12;
const SLOT_OFF_WIDTH: usize = 16;
const SLOT_OFF_HEIGHT: usize = 20;
const SLOT_OFF_SEQ: usize = 24;
const SLOT_OFF_CAPTURE_TS: usize = 32;
const SLOT_OFF_RECT_X: usize = 40;
const SLOT_OFF_RECT_Y: usize = 44;
const SLOT_OFF_RECT_W: usize = 48;
const SLOT_OFF_RECT_H: usize = 52;
const SLOT_OFF_PAYLOAD_LEN: usize = 56;

/// 帧槽协议错误。全部是「对端给的字节不可信」时的确定性拒绝，不 panic。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeError {
    /// 缓冲区比某个固定结构还短。
    TooShort {
        /// 至少需要的字节数。
        need: usize,
        /// 实际拿到的字节数。
        got: usize,
    },
    /// 魔数不对（不是本协议的区域/槽，或内存被踩了）。
    BadMagic {
        /// 期望的魔数（区域头或槽头）。
        expected: &'static str,
    },
    /// 线格式版本不受支持。
    UnsupportedVersion(u16),
    /// 某字段非法（原因见字符串）。
    Invalid(&'static str),
    /// 负载超过槽容量。
    PayloadTooLarge {
        /// 槽头声明的负载长度。
        got: usize,
        /// 槽实际可用的负载容量。
        capacity: usize,
    },
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooShort { need, got } => {
                write!(f, "帧桥缓冲区过短（需要 {need} 字节，实际 {got} 字节）")
            }
            Self::BadMagic { expected } => write!(f, "帧桥魔数不匹配（期望 {expected}）"),
            Self::UnsupportedVersion(v) => write!(f, "帧桥版本不受支持：{v}"),
            Self::Invalid(why) => write!(f, "帧桥字段非法：{why}"),
            Self::PayloadTooLarge { got, capacity } => {
                write!(f, "帧负载超过槽容量（{got} > {capacity} 字节）")
            }
        }
    }
}

impl std::error::Error for BridgeError {}

// ── 小端读写辅助 ────────────────────────────────────────────────────

fn put_u16(out: &mut [u8], off: usize, value: u16) {
    out[off..off + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(out: &mut [u8], off: usize, value: u32) {
    out[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut [u8], off: usize, value: u64) {
    out[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

fn get_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn get_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn get_u64(buf: &[u8], off: usize) -> u64 {
    let mut bytes = [0_u8; 8];
    bytes.copy_from_slice(&buf[off..off + 8]);
    u64::from_le_bytes(bytes)
}

/// 向上对齐到 `align`（2 的幂）；溢出返回 `None`。
fn align_up(value: usize, align: usize) -> Option<usize> {
    debug_assert!(align.is_power_of_two());
    value
        .checked_add(align - 1)
        .map(|rounded| rounded & !(align - 1))
}

// ── 区域布局 ────────────────────────────────────────────────────────

/// 共享内存区的几何：由 `(slot_count, payload_capacity)` 唯一推出，写端建区与读端校验共用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionLayout {
    /// 单个槽的步长（槽头 64 + 负载容量，向上对齐到 [`ALIGN`]）。
    pub slot_stride: usize,
    /// 单槽可用负载字节数（不含槽头与对齐填充）。
    pub payload_capacity: usize,
    /// 整个区域的字节数（= 区域头 + 3 × 步长）。
    pub total_len: usize,
}

impl RegionLayout {
    /// 计算并校验布局：槽数必须恰为 [`SLOT_COUNT`]（3），容量 ∈ `1..=`[`MAX_PAYLOAD_BYTES`]。
    ///
    /// # Errors
    /// 槽数不是 3、容量为 0 或超上限、或步长/总长在目标平台上表示不下时返回 [`BridgeError`]。
    pub fn plan(slot_count: u16, payload_capacity: u32) -> Result<Self, BridgeError> {
        if slot_count != SLOT_COUNT {
            return Err(BridgeError::Invalid("slot_count 必须为 3（三缓冲）"));
        }
        if payload_capacity == 0 || payload_capacity > MAX_PAYLOAD_BYTES {
            return Err(BridgeError::Invalid("payload_capacity 超出允许范围"));
        }
        let capacity = usize::try_from(payload_capacity)
            .map_err(|_| BridgeError::Invalid("payload_capacity 表示不下"))?;
        let need = SLOT_HEADER_LEN
            .checked_add(capacity)
            .ok_or(BridgeError::Invalid("slot_stride 溢出"))?;
        let stride = align_up(need, ALIGN).ok_or(BridgeError::Invalid("slot_stride 溢出"))?;
        let slots = usize::from(slot_count);
        let total_len = REGION_HEADER_LEN
            .checked_add(
                stride
                    .checked_mul(slots)
                    .ok_or(BridgeError::Invalid("区域总长溢出"))?,
            )
            .ok_or(BridgeError::Invalid("区域总长溢出"))?;
        // 步长要写进 u32 字段（偏移 16）；容量上限 128 MiB 时这里必然成立。
        u32::try_from(stride).map_err(|_| BridgeError::Invalid("slot_stride 超出 u32"))?;
        Ok(Self {
            slot_stride: stride,
            payload_capacity: capacity,
            total_len,
        })
    }

    /// 槽 `slot` 在区域内的起始偏移；`slot >= 3` 返回 `None`。
    #[must_use]
    pub fn slot_offset(&self, slot: u8) -> Option<usize> {
        if u16::from(slot) >= SLOT_COUNT {
            return None;
        }
        Some(REGION_HEADER_LEN + usize::from(slot) * self.slot_stride)
    }
}

/// 区域头（区域开头固定 64 字节）。读端先解它、校验通过后才知道各槽在哪。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionHeader {
    /// 线格式版本（恒 [`PROTO_VERSION`]）。
    pub version: u16,
    /// 槽数（恒 [`SLOT_COUNT`]）。
    pub slot_count: u16,
    /// 槽步长（与 [`RegionLayout::slot_stride`] 一致）。
    pub slot_stride: u32,
    /// 单槽负载容量。
    pub payload_capacity: u32,
    /// 区域总字节数（与 [`RegionLayout::total_len`] 一致）。
    pub total_len: u64,
    /// 能力位（见 [`FLAG_NV12_PATCH`]）。
    pub flags: u32,
}

impl RegionHeader {
    /// 按布局构造区域头（版本与槽数取协议常量）。
    #[must_use]
    pub fn new(layout: &RegionLayout, flags: u32) -> Self {
        Self {
            version: PROTO_VERSION,
            slot_count: SLOT_COUNT,
            slot_stride: u32::try_from(layout.slot_stride).unwrap_or(u32::MAX),
            payload_capacity: u32::try_from(layout.payload_capacity).unwrap_or(u32::MAX),
            total_len: layout.total_len as u64,
            flags,
        }
    }

    /// 编码成固定 64 字节；保留字节一律写 0。
    #[must_use]
    pub fn encode(&self) -> [u8; REGION_HEADER_LEN] {
        let mut out = [0_u8; REGION_HEADER_LEN];
        out[REGION_OFF_MAGIC..REGION_OFF_MAGIC + 8].copy_from_slice(&REGION_MAGIC);
        put_u16(&mut out, REGION_OFF_VERSION, self.version);
        put_u16(
            &mut out,
            REGION_OFF_HEADER_LEN,
            u16::try_from(REGION_HEADER_LEN).unwrap_or(0),
        );
        put_u16(&mut out, REGION_OFF_SLOT_COUNT, self.slot_count);
        put_u16(
            &mut out,
            REGION_OFF_SLOT_HEADER_LEN,
            u16::try_from(SLOT_HEADER_LEN).unwrap_or(0),
        );
        put_u32(&mut out, REGION_OFF_SLOT_STRIDE, self.slot_stride);
        put_u32(&mut out, REGION_OFF_PAYLOAD_CAP, self.payload_capacity);
        put_u64(&mut out, REGION_OFF_TOTAL_LEN, self.total_len);
        put_u32(&mut out, REGION_OFF_FLAGS, self.flags);
        out
    }

    /// 校验字段自洽（不信任对端字节，所有约束逐一核对）。
    ///
    /// # Errors
    /// 版本未知、槽数/槽头长/步长/总长不一致、容量越界或出现未知 flags 位时返回 [`BridgeError`]。
    pub fn validate(&self) -> Result<(), BridgeError> {
        if self.version != PROTO_VERSION {
            return Err(BridgeError::UnsupportedVersion(self.version));
        }
        let layout = RegionLayout::plan(self.slot_count, self.payload_capacity)?;
        let stride = u32::try_from(layout.slot_stride)
            .map_err(|_| BridgeError::Invalid("slot_stride 超出 u32"))?;
        if self.slot_stride != stride {
            return Err(BridgeError::Invalid("slot_stride 与容量不匹配"));
        }
        if self.total_len != layout.total_len as u64 {
            return Err(BridgeError::Invalid("total_len 与槽数/步长不匹配"));
        }
        if self.flags & !FLAG_NV12_PATCH != 0 {
            return Err(BridgeError::Invalid("出现未知的能力位"));
        }
        Ok(())
    }

    /// 解码并校验区域头。
    ///
    /// # Errors
    /// 缓冲区不足 64 字节、魔数不对、头部长度字段不是 64 或 [`Self::validate`] 失败时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, BridgeError> {
        if bytes.len() < REGION_HEADER_LEN {
            return Err(BridgeError::TooShort {
                need: REGION_HEADER_LEN,
                got: bytes.len(),
            });
        }
        if bytes[REGION_OFF_MAGIC..REGION_OFF_MAGIC + 8] != REGION_MAGIC {
            return Err(BridgeError::BadMagic {
                expected: "RTFRMBRG",
            });
        }
        if usize::from(get_u16(bytes, REGION_OFF_HEADER_LEN)) != REGION_HEADER_LEN
            || usize::from(get_u16(bytes, REGION_OFF_SLOT_HEADER_LEN)) != SLOT_HEADER_LEN
        {
            return Err(BridgeError::Invalid("头部长度字段不是 64"));
        }
        let header = Self {
            version: get_u16(bytes, REGION_OFF_VERSION),
            slot_count: get_u16(bytes, REGION_OFF_SLOT_COUNT),
            slot_stride: get_u32(bytes, REGION_OFF_SLOT_STRIDE),
            payload_capacity: get_u32(bytes, REGION_OFF_PAYLOAD_CAP),
            total_len: get_u64(bytes, REGION_OFF_TOTAL_LEN),
            flags: get_u32(bytes, REGION_OFF_FLAGS),
        };
        header.validate()?;
        Ok(header)
    }
}

// ── 槽头与帧种类 ────────────────────────────────────────────────────

/// 槽里的帧种类（线格式判别值见 [`Self::code`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    /// NV12 全帧：`w*h` 的 Y 平面 + `w*h/2` 的 UV 平面（对应 `DecodedFrame.nv12`）。
    Nv12Full,
    /// RGBA8 全帧：`w*h*4`（对应 `DecodedFrame.rgba`，VP9 数据面）。
    Rgba8Full,
    /// NV12 脏矩形补丁：目标矩形紧包 NV12（对应 `ScreenPatch`，应用在上一全帧之上）。
    Nv12Patch,
}

impl FrameKind {
    /// 线格式判别字节。
    #[must_use]
    pub fn code(self) -> u8 {
        match self {
            Self::Nv12Full => 1,
            Self::Rgba8Full => 2,
            Self::Nv12Patch => 3,
        }
    }

    /// 由判别字节还原；未知值返回 `None`。
    #[must_use]
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Nv12Full),
            2 => Some(Self::Rgba8Full),
            3 => Some(Self::Nv12Patch),
            _ => None,
        }
    }
}

/// 槽头（[`SlotHeader`] 的线格式镜像）：一帧的全部元数据，固定 64 字节。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotHeader {
    /// 帧种类。
    pub kind: FrameKind,
    /// 来源显示器编号。
    pub display: u32,
    /// 帧宽（编码尺寸，像素）。
    pub width: u32,
    /// 帧高（编码尺寸，像素）。
    pub height: u32,
    /// 帧序号（对端递增）。
    pub seq: u64,
    /// 采集完成时刻（被控端单调时钟 µs；0 = 未知）。
    pub capture_ts_us: u64,
    /// 目标矩形左上角 X（全帧恒 0）。
    pub rect_x: u32,
    /// 目标矩形左上角 Y（全帧恒 0）。
    pub rect_y: u32,
    /// 目标矩形宽（全帧恒等于帧宽）。
    pub rect_width: u32,
    /// 目标矩形高（全帧恒等于帧高）。
    pub rect_height: u32,
    /// 负载字节数（必须等于 [`Self::plane_lens`] 之和）。
    pub payload_len: u32,
}

impl SlotHeader {
    /// 构造一帧 NV12 全帧槽头（宽高必须为偶数且不超过 [`MAX_DIMENSION`]）。
    ///
    /// # Errors
    /// 尺寸为 0、奇数、超过上限，或负载长度超出 [`MAX_PAYLOAD_BYTES`] 时返回错误。
    pub fn nv12_full(
        display: u32,
        width: u32,
        height: u32,
        seq: u64,
        capture_ts_us: u64,
    ) -> Result<Self, BridgeError> {
        let header = Self {
            kind: FrameKind::Nv12Full,
            display,
            width,
            height,
            seq,
            capture_ts_us,
            rect_x: 0,
            rect_y: 0,
            rect_width: width,
            rect_height: height,
            payload_len: 0,
        };
        header.with_computed_len()
    }

    /// 构造一帧 RGBA8 全帧槽头（宽高非零且不超过 [`MAX_DIMENSION`]）。
    ///
    /// # Errors
    /// 尺寸为 0、超过上限，或负载长度超出 [`MAX_PAYLOAD_BYTES`] 时返回错误。
    pub fn rgba_full(
        display: u32,
        width: u32,
        height: u32,
        seq: u64,
        capture_ts_us: u64,
    ) -> Result<Self, BridgeError> {
        let header = Self {
            kind: FrameKind::Rgba8Full,
            display,
            width,
            height,
            seq,
            capture_ts_us,
            rect_x: 0,
            rect_y: 0,
            rect_width: width,
            rect_height: height,
            payload_len: 0,
        };
        header.with_computed_len()
    }

    /// 构造一帧 NV12 补丁槽头：帧几何 `(width, height)` + 目标矩形 `(x, y, rw, rh)`。
    ///
    /// # Errors
    /// 帧或矩形几何非法（非偶数、为零、越界、超上限）时返回错误。
    pub fn nv12_patch(
        display: u32,
        width: u32,
        height: u32,
        rect: (u32, u32, u32, u32),
        seq: u64,
        capture_ts_us: u64,
    ) -> Result<Self, BridgeError> {
        let header = Self {
            kind: FrameKind::Nv12Patch,
            display,
            width,
            height,
            seq,
            capture_ts_us,
            rect_x: rect.0,
            rect_y: rect.1,
            rect_width: rect.2,
            rect_height: rect.3,
            payload_len: 0,
        };
        header.with_computed_len()
    }

    /// 校验几何与负载长度后把 `payload_len` 填好。
    fn with_computed_len(mut self) -> Result<Self, BridgeError> {
        let (plane0, plane1) = self.plane_lens()?;
        let total = plane0
            .checked_add(plane1)
            .and_then(|sum| u32::try_from(sum).ok())
            .ok_or(BridgeError::Invalid("负载长度溢出 u32"))?;
        if total > MAX_PAYLOAD_BYTES {
            return Err(BridgeError::PayloadTooLarge {
                got: total as usize,
                capacity: MAX_PAYLOAD_BYTES as usize,
            });
        }
        self.payload_len = total;
        Ok(self)
    }

    /// 两段负载 `(首段, 次段)` 的字节数：NV12 为 `(Y, UV)`；RGBA 为 `(像素, 0)`。
    ///
    /// 这里同时承担几何合法性校验（偶数宽高、矩形在帧内、像素总数不超上限）。
    ///
    /// # Errors
    /// 几何非法时返回 [`BridgeError::Invalid`]。
    pub fn plane_lens(&self) -> Result<(usize, usize), BridgeError> {
        check_frame_dims(self.width, self.height)?;
        let (w, h) = match self.kind {
            FrameKind::Nv12Full | FrameKind::Rgba8Full => {
                if self.rect_x != 0
                    || self.rect_y != 0
                    || self.rect_width != self.width
                    || self.rect_height != self.height
                {
                    return Err(BridgeError::Invalid(
                        "全帧的 rect 必须为 (0,0,width,height)",
                    ));
                }
                (self.width, self.height)
            }
            FrameKind::Nv12Patch => {
                let (x, y, rw, rh) = (self.rect_x, self.rect_y, self.rect_width, self.rect_height);
                if rw == 0 || rh == 0 || x % 2 != 0 || y % 2 != 0 || rw % 2 != 0 || rh % 2 != 0 {
                    return Err(BridgeError::Invalid("补丁矩形必须非零且坐标/宽高全为偶数"));
                }
                if x.checked_add(rw).is_none_or(|right| right > self.width)
                    || y.checked_add(rh).is_none_or(|bottom| bottom > self.height)
                {
                    return Err(BridgeError::Invalid("补丁矩形超出帧范围"));
                }
                (rw, rh)
            }
        };
        let pixels = w
            .checked_mul(h)
            .ok_or(BridgeError::Invalid("像素总数溢出 u32"))?;
        let pixels =
            usize::try_from(pixels).map_err(|_| BridgeError::Invalid("像素总数表示不下"))?;
        match self.kind {
            FrameKind::Nv12Full | FrameKind::Nv12Patch => {
                // w、h 均为偶数 → w*h 能被 4 整除，UV 平面 = pixels/2。
                Ok((pixels, pixels / 2))
            }
            FrameKind::Rgba8Full => pixels
                .checked_mul(4)
                .map(|bytes| (bytes, 0))
                .ok_or(BridgeError::Invalid("RGBA 负载长度溢出")),
        }
    }

    /// 校验全部字段（几何、负载长度自洽）。
    ///
    /// # Errors
    /// 几何非法或 `payload_len` 与几何不符时返回 [`BridgeError`]。
    pub fn validate(&self) -> Result<(), BridgeError> {
        let (plane0, plane1) = self.plane_lens()?;
        let expected = plane0 + plane1;
        if usize::try_from(self.payload_len).ok() != Some(expected) {
            return Err(BridgeError::Invalid("payload_len 与帧几何不符"));
        }
        Ok(())
    }

    /// 编码成固定 64 字节槽头；保留字节写 0。
    #[must_use]
    pub fn encode(&self) -> [u8; SLOT_HEADER_LEN] {
        let mut out = [0_u8; SLOT_HEADER_LEN];
        out[SLOT_OFF_MAGIC..SLOT_OFF_MAGIC + 8].copy_from_slice(&SLOT_MAGIC);
        out[SLOT_OFF_KIND] = self.kind.code();
        put_u32(&mut out, SLOT_OFF_DISPLAY, self.display);
        put_u32(&mut out, SLOT_OFF_WIDTH, self.width);
        put_u32(&mut out, SLOT_OFF_HEIGHT, self.height);
        put_u64(&mut out, SLOT_OFF_SEQ, self.seq);
        put_u64(&mut out, SLOT_OFF_CAPTURE_TS, self.capture_ts_us);
        put_u32(&mut out, SLOT_OFF_RECT_X, self.rect_x);
        put_u32(&mut out, SLOT_OFF_RECT_Y, self.rect_y);
        put_u32(&mut out, SLOT_OFF_RECT_W, self.rect_width);
        put_u32(&mut out, SLOT_OFF_RECT_H, self.rect_height);
        put_u32(&mut out, SLOT_OFF_PAYLOAD_LEN, self.payload_len);
        out
    }

    /// 解码槽头（校验魔数、种类、保留字节、几何与负载长度）。
    ///
    /// # Errors
    /// 缓冲区不足 64 字节、魔数/种类/保留字节不对、或 [`Self::validate`] 失败时返回错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, BridgeError> {
        if bytes.len() < SLOT_HEADER_LEN {
            return Err(BridgeError::TooShort {
                need: SLOT_HEADER_LEN,
                got: bytes.len(),
            });
        }
        if bytes[SLOT_OFF_MAGIC..SLOT_OFF_MAGIC + 8] != SLOT_MAGIC {
            return Err(BridgeError::BadMagic {
                expected: "RTFRMSLT",
            });
        }
        let kind = FrameKind::from_code(bytes[SLOT_OFF_KIND])
            .ok_or(BridgeError::Invalid("未知的帧种类"))?;
        // 保留字节（9..12 与 60..64）必须为 0：将来扩展字段时不至于把旧读端读坏。
        if bytes[9] != 0
            || bytes[10] != 0
            || bytes[11] != 0
            || bytes[60] != 0
            || bytes[61] != 0
            || bytes[62] != 0
            || bytes[63] != 0
        {
            return Err(BridgeError::Invalid("槽头保留字节必须为 0"));
        }
        let header = Self {
            kind,
            display: get_u32(bytes, SLOT_OFF_DISPLAY),
            width: get_u32(bytes, SLOT_OFF_WIDTH),
            height: get_u32(bytes, SLOT_OFF_HEIGHT),
            seq: get_u64(bytes, SLOT_OFF_SEQ),
            capture_ts_us: get_u64(bytes, SLOT_OFF_CAPTURE_TS),
            rect_x: get_u32(bytes, SLOT_OFF_RECT_X),
            rect_y: get_u32(bytes, SLOT_OFF_RECT_Y),
            rect_width: get_u32(bytes, SLOT_OFF_RECT_W),
            rect_height: get_u32(bytes, SLOT_OFF_RECT_H),
            payload_len: get_u32(bytes, SLOT_OFF_PAYLOAD_LEN),
        };
        header.validate()?;
        Ok(header)
    }
}

/// 帧尺寸校验：非零、双数上限、偶数宽、偶数高（NV12 4:2:0 的硬约束；RGBA 一并按偶数要求，
/// 与远端解码输出对齐，不做额外例外）。
fn check_frame_dims(width: u32, height: u32) -> Result<(), BridgeError> {
    if width == 0 || height == 0 {
        return Err(BridgeError::Invalid("帧尺寸不能为 0"));
    }
    if width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(BridgeError::Invalid("帧尺寸超过 MAX_DIMENSION"));
    }
    if width % 2 != 0 || height % 2 != 0 {
        return Err(BridgeError::Invalid("帧宽高必须为偶数"));
    }
    Ok(())
}

// ── 槽读写 ──────────────────────────────────────────────────────────

/// 把一帧写进槽缓冲（`slot` 前 64 字节写槽头，之后按 `(plane0, plane1)` 写负载）。
///
/// `slot` 的长度即槽步长；剩余的对齐填充不动。先完整校验再写，校验失败时槽内容不被改动。
///
/// # Errors
/// 槽缓冲不足 64 字节、槽头非法、平面长度与槽头不符、或负载超过槽容量时返回错误。
pub fn write_slot(
    slot: &mut [u8],
    header: &SlotHeader,
    plane0: &[u8],
    plane1: &[u8],
) -> Result<(), BridgeError> {
    if slot.len() < SLOT_HEADER_LEN {
        return Err(BridgeError::TooShort {
            need: SLOT_HEADER_LEN,
            got: slot.len(),
        });
    }
    let (want0, want1) = header.plane_lens()?;
    header.validate()?;
    if plane0.len() != want0 {
        return Err(BridgeError::Invalid("首段负载长度与槽头不符"));
    }
    if plane1.len() != want1 {
        return Err(BridgeError::Invalid("次段负载长度与槽头不符"));
    }
    let total = want0 + want1;
    let capacity = slot.len() - SLOT_HEADER_LEN;
    if total > capacity {
        return Err(BridgeError::PayloadTooLarge {
            got: total,
            capacity,
        });
    }
    slot[..SLOT_HEADER_LEN].copy_from_slice(&header.encode());
    slot[SLOT_HEADER_LEN..SLOT_HEADER_LEN + want0].copy_from_slice(plane0);
    slot[SLOT_HEADER_LEN + want0..SLOT_HEADER_LEN + total].copy_from_slice(plane1);
    Ok(())
}

/// 从槽缓冲读出一帧：返回 `(槽头, 首段负载, 次段负载)`，两段都是指向槽内的借用切片。
///
/// # Errors
/// 槽缓冲不足、槽头非法、或声明的负载超过槽容量时返回错误。
pub fn read_slot(slot: &[u8]) -> Result<(SlotHeader, &[u8], &[u8]), BridgeError> {
    if slot.len() < SLOT_HEADER_LEN {
        return Err(BridgeError::TooShort {
            need: SLOT_HEADER_LEN,
            got: slot.len(),
        });
    }
    let header = SlotHeader::decode(&slot[..SLOT_HEADER_LEN])?;
    let (want0, want1) = header.plane_lens()?;
    let total = usize::try_from(header.payload_len)
        .map_err(|_| BridgeError::Invalid("payload_len 表示不下"))?;
    let capacity = slot.len() - SLOT_HEADER_LEN;
    if total > capacity {
        return Err(BridgeError::PayloadTooLarge {
            got: total,
            capacity,
        });
    }
    let payload = &slot[SLOT_HEADER_LEN..SLOT_HEADER_LEN + total];
    let (plane0, plane1) = payload.split_at(want0);
    debug_assert_eq!(plane1.len(), want1);
    Ok((header, plane0, plane1))
}

// ── 三缓冲索引机 ────────────────────────────────────────────────────

/// `middle` 原子字的空值编码（还没有任何发布 / 归还记录）。
pub const MIDDLE_EMPTY: u32 = 0;

/// `middle` 原子字的「新鲜」标志位（最高位）：置位 = 交换位上挂着一帧**尚未被消费方取走**
/// 的新帧；清零 = 槽只是消费方刚归还的旧槽（给生产方下一轮写，不算新帧）。
///
/// 为什么要这一位：交换位总是存着一个槽（发布时挂生产方写好的，取帧时换成消费方归还的），
/// 单看槽号分不清「挂着的是新帧」还是「挂着的是归还的旧槽」——不设位就会把归还槽当新帧
/// 反复取出来（画面来回跳）。
pub const MIDDLE_FRESH_BIT: u32 = 1 << 31;

/// 区域头里跨进程三缓冲交换位（`middle` 原子字）的字节偏移：区域头 `36..40` 的保留字节。
/// 必须 4 字节对齐（`36 % 4 == 0`）。
pub const MIDDLE_WORD_OFFSET: usize = 36;

/// 初始布局约定的常量：生产方先写槽 0、消费方先持槽 1、槽 2 空置待首次 `publish` 加入轮转。
/// 双方（进程）必须用同一套初值，否则三槽互斥不变量不成立。
pub const INITIAL_CONSUMER_SLOT: u8 = 1;

/// 把槽索引编成共享内存 `middle` 原子的字：低 31 位 = `slot + 1`（0 = 无槽），最高位 = 新鲜标志。
///
/// `slot` 越界一律按「无槽」处理（脏数据不会让读端越界读槽）；`fresh` 只有真的有槽时才置位。
#[must_use]
pub fn encode_middle(slot: Option<u8>, fresh: bool) -> u32 {
    let slot_bits = slot
        .filter(|s| u16::from(*s) < SLOT_COUNT)
        .map_or(0, |s| u32::from(s) + 1);
    let fresh_bit = if fresh && slot_bits != 0 {
        MIDDLE_FRESH_BIT
    } else {
        0
    };
    fresh_bit | slot_bits
}

/// 由 `middle` 原子字还原槽索引（忽略新鲜标志）；无槽或越界字返回 `None`（对端脏数据不 panic）。
#[must_use]
pub fn decode_middle_slot(word: u32) -> Option<u8> {
    let slot_bits = word & !MIDDLE_FRESH_BIT;
    if slot_bits == 0 || slot_bits > u32::from(SLOT_COUNT) {
        return None;
    }
    u8::try_from(slot_bits - 1).ok()
}

/// `middle` 原子字是否带新鲜标志（且槽位合法）。
#[must_use]
pub fn middle_is_fresh(word: u32) -> bool {
    word & MIDDLE_FRESH_BIT != 0 && decode_middle_slot(word).is_some()
}

/// 三缓冲索引协商的纯内存模型（共享内存里只有 `middle` 是原子字，见模块文档）。
///
/// 生产方与消费方各自持有私有槽位（`producer` / `consumer`），共享的只有 `middle` 字：
///
/// - 生产方 `publish`：把写好的槽**带新鲜标志**写进 `middle`，把 `middle` 原值里的槽（上一帧
///   未取走的，或消费方归还的旧槽）作为下一个写槽——即一次 `exchange`，未取走的旧帧直接丢弃
///   （最新帧胜出）。
/// - 消费方 `acquire`：仅当 `middle` 带新鲜标志时，把 `middle` 换成「自己旧槽（不带标志）」并
///   接手新槽——共享内存实现里这是一次「读到带标志就 `compare_exchange`」的循环，并发下可能
///   取到更新的帧，但绝不会取到半成品，也不会把归还槽当新帧。
///
/// 单线程模型逐次调用 `publish`/`acquire` 即模拟两进程的任意交错。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TripleBuffer {
    /// 生产方当前可写槽（私有）。
    producer: u8,
    /// 消费方当前持有/上屏的槽（私有）。
    consumer: u8,
    /// 共享交换位字（编码见 [`encode_middle`]）。
    middle: u32,
}

impl TripleBuffer {
    /// 初始状态：生产方写槽 0、消费方持槽 1、槽 2 空置待首次 `publish` 后加入轮转；
    /// 交换位为空字（尚无新帧，也没有归还槽）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            producer: 0,
            consumer: INITIAL_CONSUMER_SLOT,
            middle: MIDDLE_EMPTY,
        }
    }

    /// 生产方当前应写入的槽索引。
    #[must_use]
    pub fn producer_slot(&self) -> u8 {
        self.producer
    }

    /// 消费方当前持有的槽索引（上屏读它）。
    #[must_use]
    pub fn consumer_slot(&self) -> u8 {
        self.consumer
    }

    /// 交换位上的槽索引（不论是否新帧）；空字返回 `None`。
    #[must_use]
    pub fn middle_slot(&self) -> Option<u8> {
        decode_middle_slot(self.middle)
    }

    /// 交换位上是否挂着一帧未取走的新帧。
    #[must_use]
    pub fn has_fresh_frame(&self) -> bool {
        middle_is_fresh(self.middle)
    }

    /// 交换位对应的共享原子字（共享内存实现直接读写它）。
    #[must_use]
    pub fn middle_word(&self) -> u32 {
        self.middle
    }

    /// 生产方写完一帧后调用：把写槽带新鲜标志挂上交换位，把交换位原值里的槽（上一帧或消费方
    /// 归还的槽）收作下一个写槽并返回它。
    ///
    /// 返回的槽保证不是消费方当前持有的槽、也不是刚挂上交换位的槽。
    pub fn publish(&mut self) -> u8 {
        let written = self.producer;
        let prev = self.middle;
        self.middle = encode_middle(Some(written), true);
        self.producer =
            decode_middle_slot(prev).unwrap_or_else(|| Self::free_slot(written, self.consumer));
        self.producer
    }

    /// 消费方取最新一帧：交换位带新鲜标志时接手它并返回 `Some(新持有槽)`；否则返回 `None`
    /// 且持有槽不变（可继续重画上一帧）。
    ///
    /// 交换是「交换」而非「取走」：原持有槽写回交换位（**不带**新鲜标志），给生产方下一轮用。
    pub fn acquire(&mut self) -> Option<u8> {
        if !middle_is_fresh(self.middle) {
            return None;
        }
        let fresh = decode_middle_slot(self.middle)?;
        let old_front = self.consumer;
        self.middle = encode_middle(Some(old_front), false);
        self.consumer = fresh;
        Some(fresh)
    }

    /// 首次 `publish`（交换位还空着）时生产方的下一个写槽：3 个槽里既不是刚写好的也不是消费方
    /// 持有的那个。
    fn free_slot(written: u8, consumer: u8) -> u8 {
        (0..u8::try_from(SLOT_COUNT).unwrap_or(3))
            .find(|slot| *slot != written && *slot != consumer)
            .unwrap_or(2)
    }
}

impl Default for TripleBuffer {
    fn default() -> Self {
        Self::new()
    }
}

// ── 跨进程（共享内存）用的原子索引机 ────────────────────────────────

/// 生产方（主进程引擎线程）的三缓冲写端：只持有自己私有的写槽索引；交换位是共享内存里的
/// `AtomicU32` 指针（偏移 [`MIDDLE_WORD_OFFSET`]），双方用原子指令交换。
///
/// 与 [`TripleBuffer::publish`] 同一语义：写完 [`Self::slot`] 指向的槽后调 [`Self::publish`]，
/// 把该槽带新鲜标志交换进 `middle`，拿回下一个写槽。首次发布时 `middle` 为空，下一个写槽取
/// 「既不是刚写槽也不是初始消费槽（[`INITIAL_CONSUMER_SLOT`]）」的第三槽。
#[derive(Debug, Clone)]
pub struct RingProducer {
    /// 当前可写槽。
    producer: u8,
}

impl RingProducer {
    /// 初始状态：可写槽 0（消费方持 [`INITIAL_CONSUMER_SLOT`]）。
    #[must_use]
    pub fn new() -> Self {
        Self { producer: 0 }
    }

    /// 当前应写入的槽索引。
    #[must_use]
    pub fn slot(&self) -> u8 {
        self.producer
    }

    /// 发布当前槽并返回下一个可写槽（`middle` 用 `swap` 一次原子交换，带 `AcqRel`：
    /// 之前的负载写入对拿到该槽的消费方可见）。
    pub fn publish(&mut self, middle: &AtomicU32) -> u8 {
        let written = self.producer;
        let prev = middle.swap(encode_middle(Some(written), true), Ordering::AcqRel);
        self.producer = decode_middle_slot(prev).unwrap_or_else(|| {
            (0..u8::try_from(SLOT_COUNT).unwrap_or(3))
                .find(|slot| *slot != written && *slot != INITIAL_CONSUMER_SLOT)
                .unwrap_or(2)
        });
        self.producer
    }
}

impl Default for RingProducer {
    fn default() -> Self {
        Self::new()
    }
}

/// 消费方（会话窗口子进程 UI 线程）的三缓冲读端：只持有自己私有的持有槽索引；交换位是
/// 同一个共享 `AtomicU32`。
///
/// [`Self::acquire`] 按「读字 → 新鲜标志在 → CAS 换回自己的旧槽」循环取帧：并发下生产方
/// 又发布了更新的帧时 CAS 失败重读（照样拿到最新完整帧），绝不返回半成品，也不会把归还槽
/// 当新帧。
#[derive(Debug, Clone)]
pub struct RingConsumer {
    /// 当前持有（正在读/上屏）的槽。
    consumer: u8,
}

impl RingConsumer {
    /// 初始状态：持有槽 [`INITIAL_CONSUMER_SLOT`]（与 [`RingProducer::new`] 约定配套）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            consumer: INITIAL_CONSUMER_SLOT,
        }
    }

    /// 当前持有/上屏的槽索引。
    #[must_use]
    pub fn slot(&self) -> u8 {
        self.consumer
    }

    /// 尝试接手一帧新帧：有新鲜帧时返回 `Some(新持有槽)`（旧持有槽归还给交换位）；
    /// 没有新帧返回 `None`，持有槽不变。
    pub fn acquire(&mut self, middle: &AtomicU32) -> Option<u8> {
        loop {
            let word = middle.load(Ordering::Acquire);
            if !middle_is_fresh(word) {
                return None;
            }
            let fresh = decode_middle_slot(word)?;
            let ours = encode_middle(Some(self.consumer), false);
            if middle
                .compare_exchange(word, ours, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.consumer = fresh;
                return Some(fresh);
            }
        }
    }
}

impl Default for RingConsumer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个容量够放 128×128 RGBA 的测试布局（步长对齐 64）。
    fn layout() -> RegionLayout {
        RegionLayout::plan(SLOT_COUNT, 128 * 128 * 4).expect("测试布局合法")
    }

    /// 按布局造一块内存区域（清零），写入区域头。
    fn region_buffer() -> (RegionLayout, Vec<u8>) {
        let layout = layout();
        let mut buf = vec![0_u8; layout.total_len];
        let header = RegionHeader::new(&layout, FLAG_NV12_PATCH).encode();
        buf[..REGION_HEADER_LEN].copy_from_slice(&header);
        (layout, buf)
    }

    #[test]
    fn region_plan_aligns_stride_and_total() {
        let layout = RegionLayout::plan(SLOT_COUNT, 1000).expect("合法容量");
        // 64 头 + 1000 = 1064 → 向上对齐 64 = 1088。
        assert_eq!(layout.slot_stride, 1088);
        assert_eq!(layout.payload_capacity, 1000);
        assert_eq!(layout.total_len, REGION_HEADER_LEN + 3 * 1088);
        assert_eq!(layout.slot_offset(0), Some(REGION_HEADER_LEN));
        assert_eq!(layout.slot_offset(1), Some(REGION_HEADER_LEN + 1088));
        assert_eq!(layout.slot_offset(2), Some(REGION_HEADER_LEN + 2 * 1088));
        assert_eq!(layout.slot_offset(3), None, "第 4 个槽不存在");
        // 步长与容量都对齐：步长是 64 的倍数，容量恰为 64+capacity 向上取整。
        assert_eq!(layout.slot_stride % ALIGN, 0);
    }

    #[test]
    fn region_plan_rejects_bad_inputs() {
        assert!(matches!(
            RegionLayout::plan(2, 1024),
            Err(BridgeError::Invalid(_))
        ));
        assert!(matches!(
            RegionLayout::plan(4, 1024),
            Err(BridgeError::Invalid(_))
        ));
        assert!(matches!(
            RegionLayout::plan(SLOT_COUNT, 0),
            Err(BridgeError::Invalid(_))
        ));
        assert!(matches!(
            RegionLayout::plan(SLOT_COUNT, MAX_PAYLOAD_BYTES + 1),
            Err(BridgeError::Invalid(_))
        ));
        assert!(RegionLayout::plan(SLOT_COUNT, MAX_PAYLOAD_BYTES).is_ok());
    }

    #[test]
    fn region_header_roundtrip_and_rejects_corruption() {
        let layout = layout();
        let header = RegionHeader::new(&layout, FLAG_NV12_PATCH);
        let encoded = header.encode();
        assert_eq!(RegionHeader::decode(&encoded), Ok(header));

        // 魔数被踩。
        let mut bad = encoded;
        bad[0] ^= 0xFF;
        assert_eq!(
            RegionHeader::decode(&bad),
            Err(BridgeError::BadMagic {
                expected: "RTFRMBRG"
            })
        );
        // 版本未知：整区拒用而不是猜。
        let mut bad = encoded;
        put_u16(&mut bad, REGION_OFF_VERSION, PROTO_VERSION + 1);
        assert_eq!(
            RegionHeader::decode(&bad),
            Err(BridgeError::UnsupportedVersion(PROTO_VERSION + 1))
        );
        // 步长与容量不匹配。
        let mut bad = encoded;
        put_u32(
            &mut bad,
            REGION_OFF_SLOT_STRIDE,
            layout.slot_stride as u32 - ALIGN as u32,
        );
        assert!(matches!(
            RegionHeader::decode(&bad),
            Err(BridgeError::Invalid(_))
        ));
        // 总长与布局不符。
        let mut bad = encoded;
        put_u64(&mut bad, REGION_OFF_TOTAL_LEN, layout.total_len as u64 + 64);
        assert!(matches!(
            RegionHeader::decode(&bad),
            Err(BridgeError::Invalid(_))
        ));
        // 未知能力位。
        let mut bad = encoded;
        put_u32(&mut bad, REGION_OFF_FLAGS, 0x8000_0000);
        assert!(matches!(
            RegionHeader::decode(&bad),
            Err(BridgeError::Invalid(_))
        ));
        // 太短。
        assert_eq!(
            RegionHeader::decode(&encoded[..REGION_HEADER_LEN - 1]),
            Err(BridgeError::TooShort {
                need: REGION_HEADER_LEN,
                got: REGION_HEADER_LEN - 1
            })
        );
    }

    #[test]
    fn slot_header_roundtrips_each_kind() {
        let nv12 = SlotHeader::nv12_full(2, 1920, 1080, 77, 123_456).expect("1080p NV12");
        assert_eq!(nv12.payload_len as usize, 1920 * 1080 * 3 / 2);
        assert_eq!(SlotHeader::decode(&nv12.encode()), Ok(nv12));

        let rgba = SlotHeader::rgba_full(0, 640, 480, 5, 0).expect("480p RGBA");
        assert_eq!(rgba.payload_len as usize, 640 * 480 * 4);
        assert_eq!(SlotHeader::decode(&rgba.encode()), Ok(rgba));

        let patch = SlotHeader::nv12_patch(1, 1920, 1080, (64, 128, 320, 64), 78, 123_500)
            .expect("合法补丁");
        assert_eq!(patch.payload_len as usize, 320 * 64 * 3 / 2);
        assert_eq!(SlotHeader::decode(&patch.encode()), Ok(patch));
    }

    #[test]
    fn slot_header_rejects_bad_geometry() {
        // 零尺寸 / 奇数 / 超上限。
        assert!(SlotHeader::nv12_full(0, 0, 1080, 0, 0).is_err());
        assert!(SlotHeader::nv12_full(0, 1919, 1080, 0, 0).is_err());
        assert!(SlotHeader::nv12_full(0, MAX_DIMENSION + 2, 16, 0, 0).is_err());
        // 负载超上限：8192×8192 RGBA = 256 MiB > 128 MiB。
        assert!(matches!(
            SlotHeader::rgba_full(0, 8192, 8192, 0, 0),
            Err(BridgeError::PayloadTooLarge { .. })
        ));
        // 补丁：零宽、奇数坐标、越界（含右/下边界溢出）。
        assert!(SlotHeader::nv12_patch(0, 640, 480, (0, 0, 0, 16), 0, 0).is_err());
        assert!(SlotHeader::nv12_patch(0, 640, 480, (1, 0, 16, 16), 0, 0).is_err());
        assert!(SlotHeader::nv12_patch(0, 640, 480, (0, 0, 16, 17), 0, 0).is_err());
        assert!(SlotHeader::nv12_patch(0, 640, 480, (630, 0, 16, 16), 0, 0).is_err());
        assert!(SlotHeader::nv12_patch(0, 640, 480, (0, 470, 16, 16), 0, 0).is_err());
        assert!(SlotHeader::nv12_patch(0, 640, 480, (0, 0, u32::MAX, 16), 0, 0).is_err());
        // 全帧矩形不是 (0,0,w,h)。
        let mut forged = SlotHeader::nv12_full(0, 64, 48, 0, 0).expect("合法");
        forged.payload_len = (64 * 48 * 3 / 2) as u32;
        let mut raw = forged.encode();
        put_u32(&mut raw, SLOT_OFF_RECT_W, 32);
        assert!(matches!(
            SlotHeader::decode(&raw),
            Err(BridgeError::Invalid(_))
        ));
        // payload_len 与几何不符。
        let mut raw = forged.encode();
        put_u32(&mut raw, SLOT_OFF_PAYLOAD_LEN, forged.payload_len - 1);
        assert!(matches!(
            SlotHeader::decode(&raw),
            Err(BridgeError::Invalid(_))
        ));
        // 未知种类 / 非零保留字节 / 错误魔数。
        let mut raw = forged.encode();
        raw[SLOT_OFF_KIND] = 9;
        assert!(matches!(
            SlotHeader::decode(&raw),
            Err(BridgeError::Invalid(_))
        ));
        let mut raw = forged.encode();
        raw[9] = 1;
        assert!(matches!(
            SlotHeader::decode(&raw),
            Err(BridgeError::Invalid(_))
        ));
        let mut raw = forged.encode();
        raw[60] = 1;
        assert!(matches!(
            SlotHeader::decode(&raw),
            Err(BridgeError::Invalid(_))
        ));
        let mut raw = forged.encode();
        raw[0] = b'X';
        assert_eq!(
            SlotHeader::decode(&raw),
            Err(BridgeError::BadMagic {
                expected: "RTFRMSLT"
            })
        );
    }

    #[test]
    fn write_and_read_slot_roundtrip_nv12() {
        let (layout, mut buf) = region_buffer();
        let offset = layout.slot_offset(1).expect("槽 1");
        let slot = &mut buf[offset..offset + layout.slot_stride];

        let header = SlotHeader::nv12_full(0, 64, 48, 9, 4_000).expect("合法");
        let y: Vec<u8> = (0..64 * 48_u32).map(|i| (i % 251) as u8).collect();
        let uv: Vec<u8> = (0..64 * 24_u32).map(|i| (i % 241) as u8).collect();
        write_slot(slot, &header, &y, &uv).expect("写入成功");

        // 槽头字节与单独编码一致；负载紧跟其后。
        assert_eq!(&slot[..SLOT_HEADER_LEN], header.encode().as_slice());
        let (got_header, got_y, got_uv) = read_slot(slot).expect("读出成功");
        assert_eq!(got_header, header);
        assert_eq!(got_y, y.as_slice());
        assert_eq!(got_uv, uv.as_slice());
    }

    #[test]
    fn write_and_read_slot_roundtrip_rgba_and_patch() {
        let layout = layout();
        let mut slot = vec![0_u8; layout.slot_stride];

        // RGBA 全帧：次段恒空。
        let header = SlotHeader::rgba_full(3, 32, 24, 1, 0).expect("合法");
        let pixels: Vec<u8> = (0..32 * 24 * 4_u32).map(|i| (i % 253) as u8).collect();
        write_slot(&mut slot, &header, &pixels, &[]).expect("写入成功");
        let (got, plane0, plane1) = read_slot(&slot).expect("读出成功");
        assert_eq!(got, header);
        assert_eq!(plane0, pixels.as_slice());
        assert!(plane1.is_empty());

        // NV12 补丁：紧包 Y‖UV，长度 = rw*rh*3/2。
        let patch = SlotHeader::nv12_patch(0, 64, 48, (16, 8, 32, 16), 2, 999).expect("合法");
        let y: Vec<u8> = vec![0x11; 32 * 16];
        let uv: Vec<u8> = vec![0x22; 32 * 8];
        write_slot(&mut slot, &patch, &y, &uv).expect("写入成功");
        let (got, plane0, plane1) = read_slot(&slot).expect("读出成功");
        assert_eq!(got, patch);
        assert_eq!(plane0.len(), 32 * 16);
        assert_eq!(plane1.len(), 32 * 8);
        assert!(plane0.iter().all(|b| *b == 0x11));
        assert!(plane1.iter().all(|b| *b == 0x22));
    }

    #[test]
    fn write_slot_rejects_mismatched_or_oversized_payload_without_touching_slot() {
        let layout = layout();
        let mut slot = vec![0xA5_u8; layout.slot_stride];
        let before = slot.clone();

        // 平面长度不符。
        let header = SlotHeader::nv12_full(0, 64, 48, 0, 0).expect("合法");
        let y = vec![0_u8; 64 * 48];
        let err = write_slot(&mut slot, &header, &y, &[]).expect_err("UV 缺失应拒绝");
        assert!(matches!(err, BridgeError::Invalid(_)));
        assert_eq!(slot, before, "校验失败不得改动槽内容");

        // 槽容量不够（用 8×8 RGBA 的帧头配一个只有 64+16 字节的槽）。
        let mut tiny = vec![0xA5_u8; SLOT_HEADER_LEN + 16];
        let tiny_before = tiny.clone();
        let rgba = SlotHeader::rgba_full(0, 8, 8, 0, 0).expect("合法");
        let pixels = vec![0_u8; 8 * 8 * 4];
        let err = write_slot(&mut tiny, &rgba, &pixels, &[]).expect_err("超容量应拒绝");
        assert!(matches!(
            err,
            BridgeError::PayloadTooLarge {
                got: 256,
                capacity: 16
            }
        ));
        assert_eq!(tiny, tiny_before);

        // 槽容量比帧负载小：槽头合法，但 64×48 NV12 的 4608 字节塞不进 16 字节的槽。
        let mut small_slot = vec![0_u8; SLOT_HEADER_LEN + 16];
        small_slot[..SLOT_HEADER_LEN].copy_from_slice(&header.encode());
        assert!(matches!(
            read_slot(&small_slot),
            Err(BridgeError::PayloadTooLarge {
                got: 4608,
                capacity: 16
            })
        ));
        // 被篡改的槽头（payload_len 与几何不符）：槽头校验直接挡住，不需要等容量检查。
        let forged = SlotHeader::nv12_full(0, 64, 48, 0, 0).expect("合法");
        let mut raw = forged.encode();
        put_u32(&mut raw, SLOT_OFF_PAYLOAD_LEN, 100_000);
        let mut slot = vec![0_u8; layout.slot_stride];
        slot[..SLOT_HEADER_LEN].copy_from_slice(&raw);
        assert!(matches!(read_slot(&slot), Err(BridgeError::Invalid(_))));
        // 过短的槽缓冲。
        let (layout2, buf) = region_buffer();
        let offset = layout2.slot_offset(0).expect("槽 0");
        assert!(matches!(
            read_slot(&buf[offset..offset + SLOT_HEADER_LEN - 1]),
            Err(BridgeError::TooShort { .. })
        ));
    }

    #[test]
    fn triple_buffer_starts_empty_and_acquire_is_noop_until_publish() {
        let mut tb = TripleBuffer::new();
        assert_eq!(tb.producer_slot(), 0);
        assert_eq!(tb.consumer_slot(), 1);
        assert_eq!(tb.middle_slot(), None);
        assert!(!tb.has_fresh_frame());
        assert_eq!(tb.middle_word(), MIDDLE_EMPTY);
        assert_eq!(tb.acquire(), None, "尚未发布任何帧");
        assert_eq!(tb.consumer_slot(), 1, "空取不改变持有槽");
        assert_eq!(tb.middle_word(), MIDDLE_EMPTY, "空取也不改写交换位");
        assert_eq!(tb.acquire(), None);
    }

    #[test]
    fn triple_buffer_publish_then_acquire_hands_over_latest() {
        let mut tb = TripleBuffer::new();
        // 第一帧：写槽 0 → 发布后带新鲜标志挂到交换位，生产方拿剩下的槽 2。
        assert_eq!(tb.producer_slot(), 0);
        assert_eq!(tb.publish(), 2);
        assert_eq!(tb.middle_slot(), Some(0));
        assert!(tb.has_fresh_frame());
        assert_eq!(tb.middle_word(), encode_middle(Some(0), true));
        // 消费方取到 0；原持有槽 1 归还到交换位（不带新鲜标志，不算新帧）。
        assert_eq!(tb.acquire(), Some(0));
        assert_eq!(tb.consumer_slot(), 0);
        assert_eq!(tb.middle_slot(), Some(1));
        assert!(!tb.has_fresh_frame());
        assert_eq!(tb.middle_word(), encode_middle(Some(1), false));
        assert_eq!(tb.acquire(), None, "归还槽不是新帧");
        // 生产方写槽 2 → 发布（拿到归还的槽 1）→ 消费方取到 2。
        assert_eq!(tb.producer_slot(), 2);
        assert_eq!(tb.publish(), 1);
        assert_eq!(tb.middle_slot(), Some(2));
        assert_eq!(tb.acquire(), Some(2));
        assert!(tb.acquire().is_none());
        // 再一轮：生产方写槽 1 → 发布 → 消费方取到 1。
        assert_eq!(tb.producer_slot(), 1);
        tb.publish();
        assert_eq!(tb.acquire(), Some(1));
    }

    #[test]
    fn triple_buffer_latest_wins_when_consumer_is_slow() {
        let mut tb = TripleBuffer::new();
        // 连续发布 3 帧，消费方一次都不取：交换位只留最后一帧，被顶掉的旧帧直接丢弃。
        let mut last_written = None;
        for _ in 0..3 {
            last_written = Some(tb.producer_slot());
            tb.publish();
        }
        assert_eq!(tb.acquire(), last_written, "直接看到最新发布的槽");
        assert_eq!(tb.acquire(), None, "被顶掉的旧帧不能被再次取出");
    }

    #[test]
    fn triple_buffer_slots_never_alias_under_interleaved_access() {
        // 模拟 120 帧交错访问：生产方每次写一个新帧，消费方按不规律节奏取；断言
        // ① 三个角色始终占用互不相同的槽；② 消费方取到的帧序号严格递增（取到的总是比上一帧新）。
        let mut tb = TripleBuffer::new();
        let mut slot_seq = [0_u32; 3];
        let mut last_taken_seq = 0_u32;
        let mut taken_any = false;
        // 确定性的「不规律」节奏：每轮消费方是否取，取决于帧号模几（覆盖连取/连不取/交替）。
        for frame in 1..=120_u32 {
            // 生产方写自己的槽并发布（同一槽里后写的帧序号更大）。
            let write_slot = tb.producer_slot();
            slot_seq[usize::from(write_slot)] = frame;
            tb.publish();
            // 三槽互斥不变量：生产写槽、消费持有槽、交换位槽三者两两不同。
            let (p, c) = (tb.producer_slot(), tb.consumer_slot());
            let m = tb.middle_slot().expect("发布后交换位必有槽");
            assert_ne!(p, c);
            assert_ne!(p, m);
            assert_ne!(c, m);
            assert!(tb.has_fresh_frame(), "刚发布完交换位必是新帧");
            // 消费方按节奏取帧。
            if frame % 3 != 0 || frame == 1 {
                if let Some(slot) = tb.acquire() {
                    let seq = slot_seq[usize::from(slot)];
                    assert!(
                        seq > last_taken_seq,
                        "消费方取到的必须是比上一帧更新的帧（{seq} > {last_taken_seq}）"
                    );
                    last_taken_seq = seq;
                    taken_any = true;
                }
            }
        }
        assert!(taken_any);
        // 收尾：把最后发布的帧取走，必须是最后写进去的序号。
        let Some(slot) = tb.acquire() else {
            panic!("收尾应还能取到最后一帧");
        };
        assert_eq!(slot_seq[usize::from(slot)], 120);
        assert_eq!(tb.acquire(), None);
    }

    #[test]
    fn middle_word_roundtrip_and_garbage_is_empty() {
        for slot in 0..SLOT_COUNT as u8 {
            assert_eq!(
                decode_middle_slot(encode_middle(Some(slot), true)),
                Some(slot)
            );
            assert!(middle_is_fresh(encode_middle(Some(slot), true)));
            assert_eq!(
                decode_middle_slot(encode_middle(Some(slot), false)),
                Some(slot)
            );
            assert!(!middle_is_fresh(encode_middle(Some(slot), false)));
        }
        assert_eq!(
            encode_middle(None, true),
            MIDDLE_EMPTY,
            "无槽时不能置新鲜位"
        );
        assert_eq!(encode_middle(Some(3), true), MIDDLE_EMPTY, "越界槽按空处理");
        assert_eq!(decode_middle_slot(MIDDLE_EMPTY), None);
        assert_eq!(decode_middle_slot(4), None, "越界原子字视为没有槽");
        assert_eq!(decode_middle_slot(u32::MAX), None);
        assert!(!middle_is_fresh(MIDDLE_EMPTY));
        assert!(!middle_is_fresh(4), "越界字即便带标志也不算新帧");
    }

    #[test]
    fn end_to_end_frames_roundtrip_through_region_slots() {
        // 用三缓冲索引机驱动同一块按布局建好的「共享内存」，生产方写、消费方读，验证
        // 槽偏移、槽头、负载三者衔接正确（第 3 阶段的映射层只需把这块内存换成真共享内存）。
        let (layout, mut region) = region_buffer();
        let mut tb = TripleBuffer::new();
        let header0 = SlotHeader::nv12_full(0, 64, 48, 1, 1000).expect("合法");
        let y0 = vec![0x10_u8; 64 * 48];
        let uv0 = vec![0x20_u8; 64 * 24];

        let slot = tb.producer_slot();
        let off = layout.slot_offset(slot).expect("槽偏移");
        write_slot(
            &mut region[off..off + layout.slot_stride],
            &header0,
            &y0,
            &uv0,
        )
        .expect("写槽成功");
        tb.publish();

        let taken = tb.acquire().expect("刚发布的帧应可取");
        let off = layout.slot_offset(taken).expect("槽偏移");
        let (h, y, uv) = read_slot(&region[off..off + layout.slot_stride]).expect("读槽成功");
        assert_eq!(h, header0);
        assert_eq!(y, y0.as_slice());
        assert_eq!(uv, uv0.as_slice());

        // 区域头仍在（写槽没越过槽越界踩到区域头）。
        let decoded = RegionHeader::decode(&region[..REGION_HEADER_LEN]).expect("区域头完好");
        assert_eq!(decoded, RegionHeader::new(&layout, FLAG_NV12_PATCH));
    }

    #[test]
    fn middle_word_offset_is_aligned_inside_region_header() {
        assert_eq!(MIDDLE_WORD_OFFSET % 4, 0, "原子字必须 4 字节对齐");
        assert!(MIDDLE_WORD_OFFSET + 4 <= REGION_HEADER_LEN);
        assert!(
            MIDDLE_WORD_OFFSET >= REGION_OFF_FLAGS + 4,
            "不能压在 flags 上"
        );
        // 把 middle 字写进区域头保留字节后再解码：保留字节不参与校验。
        let layout = layout();
        let mut raw = RegionHeader::new(&layout, FLAG_NV12_PATCH).encode();
        let word = encode_middle(Some(2), true);
        raw[MIDDLE_WORD_OFFSET..MIDDLE_WORD_OFFSET + 4].copy_from_slice(&word.to_le_bytes());
        let decoded = RegionHeader::decode(&raw).expect("写交换位不应破坏区域头校验");
        assert_eq!(decoded, RegionHeader::new(&layout, FLAG_NV12_PATCH));
    }

    #[test]
    fn atomic_ring_producer_consumer_matches_triple_buffer_semantics() {
        let middle = AtomicU32::new(MIDDLE_EMPTY);
        let mut producer = RingProducer::new();
        let mut consumer = RingConsumer::new();
        assert_eq!(producer.slot(), 0);
        assert_eq!(consumer.slot(), 1);
        assert_eq!(consumer.acquire(&middle), None, "尚未发布任何帧");
        assert_eq!(
            middle.load(Ordering::Acquire),
            MIDDLE_EMPTY,
            "空取不改交换位"
        );

        // 第一帧：写槽 0 → 发布 → 生产方拿槽 2；消费方取到 0，归还槽 1。
        let written = producer.slot();
        assert_eq!(written, 0);
        assert_eq!(producer.publish(&middle), 2);
        assert!(middle_is_fresh(middle.load(Ordering::Acquire)));
        assert_eq!(consumer.acquire(&middle), Some(0));
        assert_eq!(consumer.slot(), 0);
        assert!(
            !middle_is_fresh(middle.load(Ordering::Acquire)),
            "归还槽不是新帧"
        );
        assert_eq!(consumer.acquire(&middle), None);

        // 第二帧：生产方写槽 2 → 发布（拿回归还的 1）→ 消费方取到 2。
        assert_eq!(producer.slot(), 2);
        assert_eq!(producer.publish(&middle), 1);
        assert_eq!(consumer.acquire(&middle), Some(2));
        assert_eq!(consumer.acquire(&middle), None);

        // 慢消费：不取帧连发 3 帧，交换位只留最后一帧，生产方的写槽始终不与消费方持有槽/交换位重合。
        let mut last = None;
        for _ in 0..3 {
            let slot = producer.slot();
            last = Some(slot);
            let next = producer.publish(&middle);
            let m = decode_middle_slot(middle.load(Ordering::Acquire)).expect("交换位有槽");
            assert_ne!(next, m, "下一个写槽不能就是刚挂上交换位的槽");
            assert_ne!(next, consumer.slot(), "生产方绝不写消费方持有的槽");
        }
        assert_eq!(consumer.acquire(&middle), last, "直接取到最新帧");
        assert_eq!(consumer.acquire(&middle), None);

        // 长时间交错：三槽始终互斥、取到的帧序号严格递增。
        let mut slot_seq = [0_u32; 3];
        let mut last_taken = 0;
        for frame in 1..=60_u32 {
            let write_slot = producer.slot();
            assert_ne!(write_slot, consumer.slot());
            slot_seq[usize::from(write_slot)] = frame;
            let next = producer.publish(&middle);
            assert_ne!(next, write_slot);
            if frame % 2 == 1 {
                if let Some(slot) = consumer.acquire(&middle) {
                    let seq = slot_seq[usize::from(slot)];
                    assert!(
                        seq > last_taken,
                        "取到的帧序号必须递增（{seq} > {last_taken}）"
                    );
                    last_taken = seq;
                }
            }
        }
        // 收尾取到最后一帧。
        if let Some(slot) = consumer.acquire(&middle) {
            let seq = slot_seq[usize::from(slot)];
            assert!(seq >= last_taken);
            last_taken = seq;
        }
        assert_eq!(last_taken, 60);
    }
}
