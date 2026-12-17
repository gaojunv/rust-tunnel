//! 远程接入控制帧编解码（自有协议）。
//!
//! 每个控制帧以固定魔数 `RTRA` + 版本字节 + 可变长长度头开头：
//!
//! ```text
//! [R][T][R][A][version] [len-header] [payload...]
//! ```
//!
//! 长度头首字节低 2 位编码「长度头字节数 - 1」，长度值左移 2 位存放。
//! 配对成功后（中继数据面）两端都切到 [`FrameCodec::set_raw`] 的**裸字节模式**：
//! 不再有任何头部，读到什么转发什么。

use bytes::{Buf, BufMut, Bytes, BytesMut};
use std::io;
use tokio_util::codec::{Decoder, Encoder};

/// 线上协议魔数：标识本项目自有控制帧，与任何第三方远程桌面协议不互通。
pub const WIRE_MAGIC: [u8; 4] = *b"RTRA";

/// 线上协议版本。
pub const WIRE_VERSION: u8 = 1;

/// 四字节头部能表达的最大载荷长度（`0x3FFF_FFFF`，约 1 GiB）。
pub const MAX_FRAME_LENGTH: usize = 0x3FFF_FFFF;

/// 头部按声明长度预分配内存时的上限。
///
/// 对端可以声明一个巨大帧却迟迟不发载荷，若照声明值 `reserve` 会放大成内存放大攻击；
/// 因此预分配封顶，超出的部分随实际读取增长。
const MAX_PREALLOCATED_PAYLOAD_LEN: usize = 256 * 1024;

/// 帧编解码错误。
#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum FrameError {
    /// 载荷超过 [`MAX_FRAME_LENGTH`]，无法用 4 字节头部表达。
    #[error("frame payload too large: {0} bytes (max {MAX_FRAME_LENGTH})")]
    TooLarge(usize),
    /// 头部声明的长度超过本端配置的上限。
    #[error("declared frame length {0} exceeds configured maximum {1}")]
    ExceedsMaximum(usize, usize),
    /// 帧头魔数或版本不匹配（不是本协议的连接）。
    #[error("invalid wire magic or protocol version")]
    InvalidMagic,
}

/// 把长度左移 2 位得到头部数值（低 2 位留给头宽标记）。
///
/// 入参已由调用方确认不超过 [`MAX_FRAME_LENGTH`]，故 `u32` 一定装得下。
fn head_value(len: usize) -> Result<u32, FrameError> {
    u32::try_from(len)
        .ok()
        .and_then(|v| v.checked_shl(2))
        .ok_or(FrameError::TooLarge(len))
}

/// 收窄位宽，失败即视为长度非法（正常路径下不可能触发）。
fn narrow<T: TryFrom<u32>>(v: u32, len: usize) -> Result<T, FrameError> {
    T::try_from(v).map_err(|_| FrameError::TooLarge(len))
}

/// 把头部写入 `buf`，返回写入的头部字节数。
///
/// 单独抽出便于对四种头宽做边界单测，不依赖完整 codec 状态机。
///
/// # Errors
/// 载荷长度超过 [`MAX_FRAME_LENGTH`] 时返回 [`FrameError::TooLarge`]。
pub fn encode_header(len: usize, buf: &mut BytesMut) -> Result<usize, FrameError> {
    let h = head_value(len)?;
    buf.put_slice(&WIRE_MAGIC);
    buf.put_u8(WIRE_VERSION);
    let body = if len <= 0x3F {
        buf.put_u8(narrow::<u8>(h, len)?);
        1
    } else if len <= 0x3FFF {
        buf.put_u16_le(narrow::<u16>(h | 0x1, len)?);
        2
    } else if len <= 0x3F_FFFF {
        let h = h | 0x2;
        buf.put_u16_le(narrow::<u16>(h & 0xFFFF, len)?);
        buf.put_u8(narrow::<u8>(h >> 16, len)?);
        3
    } else if len <= MAX_FRAME_LENGTH {
        buf.put_u32_le(h | 0x3);
        4
    } else {
        return Err(FrameError::TooLarge(len));
    };
    Ok(5 + body)
}

/// 从 `buf` 头部解析载荷长度；字节不足一个完整头部时返回 `Ok(None)`。
///
/// 解析成功会把头部字节 `advance` 掉，并按（封顶后的）长度 `reserve` 载荷空间。
///
/// # Errors
/// 声明的长度超过 [`MAX_FRAME_LENGTH`]（头部本身已损坏）时返回 [`FrameError::TooLarge`]。
pub fn decode_header(buf: &mut BytesMut) -> Result<Option<usize>, FrameError> {
    if buf.len() < 5 {
        return Ok(None);
    }
    if buf[..4] != WIRE_MAGIC || buf[4] != WIRE_VERSION {
        return Err(FrameError::InvalidMagic);
    }
    if buf.len() < 6 {
        return Ok(None);
    }
    let first = buf[5];
    let head_len = usize::from(first & 0x3) + 1;
    if buf.len() < 5 + head_len {
        return Ok(None);
    }
    let mut head = u32::from(first);
    for i in 1..head_len {
        head |= u32::from(buf[5 + i]) << (8 * i);
    }
    let len = usize::try_from(head >> 2).unwrap_or(usize::MAX);
    if len > MAX_FRAME_LENGTH {
        return Err(FrameError::TooLarge(len));
    }
    buf.advance(5 + head_len);
    buf.reserve(
        len.saturating_sub(buf.len())
            .min(MAX_PREALLOCATED_PAYLOAD_LEN),
    );
    Ok(Some(len))
}

/// 把一个载荷整帧（头部 + 载荷）追加到 `buf`。
///
/// # Errors
/// 载荷超过 [`MAX_FRAME_LENGTH`] 时返回 [`FrameError::TooLarge`]。
pub fn encode_frame(data: &[u8], buf: &mut BytesMut) -> Result<(), FrameError> {
    encode_header(data.len(), buf)?;
    buf.extend_from_slice(data);
    Ok(())
}

/// 把单个载荷编码为独立的新 [`BytesMut`]。
///
/// # Errors
/// 载荷超过 [`MAX_FRAME_LENGTH`] 时返回 [`FrameError::TooLarge`]。
pub fn frame(data: &[u8]) -> Result<BytesMut, FrameError> {
    let mut buf = BytesMut::with_capacity(data.len() + 4);
    encode_frame(data, &mut buf)?;
    Ok(buf)
}

/// 控制消息的帧编解码器。
///
/// 默认状态解析长度前缀；调用 [`FrameCodec::set_raw`] 后进入裸字节模式——此时每个
/// `decode` 直接把缓冲区现有内容整体交给上层，`encode` 也不写头部。中继数据面
/// 配对完成后必须切到裸模式，与上游行为一致。
#[derive(Debug, Clone, Copy)]
pub struct FrameCodec {
    state: DecodeState,
    raw: bool,
    max_packet_length: usize,
}

#[derive(Debug, Clone, Copy)]
enum DecodeState {
    Head,
    Data(usize),
}

impl Default for FrameCodec {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameCodec {
    /// 构造一个长度前缀模式的编解码器（长度上限为 [`MAX_FRAME_LENGTH`]）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: DecodeState::Head,
            raw: false,
            max_packet_length: MAX_FRAME_LENGTH,
        }
    }

    /// 切换到裸字节模式，不可逆。
    pub fn set_raw(&mut self) {
        self.raw = true;
    }

    /// 当前是否处于裸字节模式。
    #[must_use]
    pub fn is_raw(&self) -> bool {
        self.raw
    }

    /// 收紧可接受的单帧长度上限（用于对端不可信时限制内存）。
    pub fn set_max_packet_length(&mut self, n: usize) {
        self.max_packet_length = n;
    }
}

impl Decoder for FrameCodec {
    type Item = BytesMut;
    type Error = io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<BytesMut>, io::Error> {
        if self.raw {
            return Ok(if src.is_empty() {
                None
            } else {
                let len = src.len();
                Some(src.split_to(len))
            });
        }
        let n = match self.state {
            DecodeState::Head => match decode_header(src).map_err(to_io)? {
                Some(n) => n,
                None => return Ok(None),
            },
            DecodeState::Data(n) => n,
        };
        // 先校验再改状态：超限时连接会被上层丢弃，不留半截状态。
        if n > self.max_packet_length {
            return Err(to_io(FrameError::ExceedsMaximum(n, self.max_packet_length)));
        }
        self.state = DecodeState::Data(n);
        if src.len() < n {
            return Ok(None);
        }
        self.state = DecodeState::Head;
        Ok(Some(src.split_to(n)))
    }
}

impl Encoder<Bytes> for FrameCodec {
    type Error = io::Error;

    fn encode(&mut self, data: Bytes, buf: &mut BytesMut) -> Result<(), io::Error> {
        if self.raw {
            buf.reserve(data.len());
            buf.put(data);
            return Ok(());
        }
        encode_frame(&data[..], buf).map_err(to_io)
    }
}

fn to_io(err: FrameError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}
