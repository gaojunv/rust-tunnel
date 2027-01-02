//! 会话窗口 IPC 协议（方案 B1 第 3 阶段）：主进程 ↔ 会话窗口子进程之间的**管道消息**定义、
//! 帧格式与单测。本文件只有协议编解码与纯逻辑，不碰命名管道/进程创建（后续阶段接入）。
//!
//! # 两个进程之间跑什么
//!
//! ```text
//!   主进程（引擎 + RemoteManager + SessionViews）          会话窗口子进程（eframe + wgpu）
//!   ───────────────────────────────────────────          ─────────────────────────────────
//!   HostToWindow::Hello  ──(协议版本 + 帧槽几何 + 标题)──▶ 校验版本与几何，映射共享内存
//!   HostToWindow::State  ──(RemoteUiState 全量快照，定频)──▶ 刷新画面读数/标签条/统计
//!   HostToWindow::FrameReady{slot,seq} ──(共享内存)──────▶ 按三缓冲索引机取帧上屏
//!   HostToWindow::Detach ──(会话结束/隐藏/主进程退出)────▶ 关窗退出
//!   ◀─ WindowToHost::HelloAck
//!   ◀─ WindowToHost::Input{session_id, InputEvent} ────── 键鼠/滚轮/剪贴板输入
//!   ◀─ WindowToHost::Command{session_id, SessionCommand}  画质/帧率/显示器/音频/文件/断开…
//!   ◀─ WindowToHost::Closed（用户点 ✕ 隐藏窗口）
//! ```
//!
//! 像素数据**不走**管道（4K NV12 60 fps ≈ 740 MB/s）：走 [`super::frame_bridge`] 的共享内存
//! 槽，本协议只送元数据、命令与状态快照。
//!
//! # 帧格式（每条消息一帧）
//!
//! | 偏移 | 长度 | 字段 |
//! |---|---|---|
//! | 0 | 4 | 魔数 [`IPC_MAGIC`]（`RTWB` = rust-tunnel window bridge） |
//! | 4 | 4 | 负载长度（小端 `u32`，`1..=`[`MAX_MESSAGE_BYTES`]） |
//! | 8 | n | bincode 负载（[`HostToWindow`] 或 [`WindowToHost`]，按方向各自一套枚举） |
//!
//! 方向分开成两个枚举：读端拿到的类型就是「对方能发的消息」，不用在一套大枚举里按方向挑
//! （发错方向是编译错误而不是运行期错误）。魔数与长度上限都在**读负载之前**先校验：伪造的
//! 超大长度不会让我们先分配几 GB 缓冲，串线（连错管道/对端不是本协议）也会在 8 字节内被挡下。

use std::io::{Read, Write};
use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use rust_tunnel_common::protocol::RemoteMode;
use rust_tunnel_remote::{CursorShape, DisplayInfo, InputEvent, QualityPreset, RemoteUiState};

use super::frame_bridge::{BridgeError, RegionLayout, SLOT_COUNT};

/// IPC 协议版本（消息枚举/字段任何不兼容改动都要抬版；握手时双方核对）。
pub const IPC_PROTOCOL_VERSION: u16 = 1;
/// 帧头魔数（4 字节 ASCII）。
pub const IPC_MAGIC: [u8; 4] = *b"RTWB";
/// 帧头长度：魔数 4 + 负载长度 4。
pub const IPC_HEADER_LEN: usize = 8;
/// 单条消息负载上限（4 MiB）：状态快照/文件列表/剪贴板文本都远小于它；上限只防脏数据。
pub const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

/// IPC 编解码/帧格式错误。
#[derive(Debug)]
pub enum IpcError {
    /// 底层读写出错（含对端关闭/管道断裂）。
    Io(std::io::Error),
    /// 帧头魔数不对（串线，或对端不是本协议）。
    BadMagic,
    /// 负载长度字段为 0（空帧）。
    EmptyFrame,
    /// 负载长度超过 [`MAX_MESSAGE_BYTES`]。
    FrameTooLarge {
        /// 帧头声明的负载长度。
        len: usize,
        /// 允许的上限。
        max: usize,
    },
    /// bincode 编解码失败（版本不一致导致的字段漂移、数据被截断、未知枚举值等）。
    Codec(String),
    /// 握手版本不一致。
    VersionMismatch {
        /// 本端协议版本。
        ours: u16,
        /// 对端声明的协议版本。
        theirs: u16,
    },
    /// 消息顺序不对（例如握手首帧不是 `Hello` / `HelloAck`）。
    UnexpectedMessage(&'static str),
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "会话窗口 IPC 读写失败：{e}"),
            Self::BadMagic => write!(f, "会话窗口 IPC 帧头魔数不匹配"),
            Self::EmptyFrame => write!(f, "会话窗口 IPC 空帧"),
            Self::FrameTooLarge { len, max } => {
                write!(f, "会话窗口 IPC 消息过大（{len} > {max} 字节）")
            }
            Self::Codec(why) => write!(f, "会话窗口 IPC 消息编解码失败：{why}"),
            Self::VersionMismatch { ours, theirs } => {
                write!(f, "会话窗口 IPC 版本不一致（本端 {ours}，对端 {theirs}）")
            }
            Self::UnexpectedMessage(why) => write!(f, "会话窗口 IPC 消息顺序错误：{why}"),
        }
    }
}

impl std::error::Error for IpcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for IpcError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

// 状态快照直接复用引擎的 `RemoteUiState`（`crates/remote` 的 UI 状态类型已派生 serde）：
// 会话窗口子进程拿到的就是完整快照（会话列表/文件列表/传输进度/全部遥测读数），不另设
// 镜像结构——镜像字段每加一个都要改两处，迟早漂移。

// ── 命令面（窗口 → 主进程） ────────────────────────────────────────

/// 会话窗口发给引擎的命令，与 `remote::frontend::SessionBackend` 的方法一一对应。
///
/// 由主进程上的 `SessionBackend` 实现执行（进程内直连 `SessionHandle`）。`session_id` 由外层
/// [`WindowToHost::Command`] 携带；`FocusSession` / `AbortSession` / `RequestConnect` 这类跨会话
/// 命令自带目标会话 ID，外层的 `session_id` 只表示「从哪个窗口发起的」。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionCommand {
    /// 把本会话设为引擎焦点。
    Focus,
    /// 请求对端切换到某台显示器。
    SelectDisplay(u32),
    /// 下发画质档位。
    SetQuality(QualityPreset),
    /// 下发帧率上限。
    SetFrameRate(u8),
    /// 把本机剪贴板文本发给对端。
    SendClipboard(String),
    /// 请求对端发来剪贴板文本。
    RequestClipboard,
    /// 立刻探测一次延迟。
    Ping,
    /// 列出对端共享目录内容。
    ListRemoteDir(String),
    /// 下载对端某文件到本机下载目录。
    DownloadRemoteFile(String),
    /// 上传本机文件到对端共享目录。
    UploadLocalFile {
        /// 本机文件路径。
        local: PathBuf,
        /// 对端目标目录。
        remote: String,
    },
    /// 取消一次在途传输。
    CancelTransfer(u64),
    /// 请求对端锁定屏幕。
    LockScreen,
    /// 请求对端启停音频采集。
    SetAudioEnabled(bool),
    /// 设置本地播放音量（0–200）。
    SetAudioVolume(u32),
    /// 请求立即尝试路径迁移（中继 → P2P 打洞）。
    TriggerMigration,
    /// 暂停/恢复视频解码。
    SetVideoPaused(bool),
    /// 中断本会话。
    Abort,
    /// 再发起一个新会话。
    RequestConnect {
        /// 目标客户端名。
        target: String,
        /// 会话模式。
        mode: RemoteMode,
    },
    /// 后台重连（不抢焦点）。
    RequestReconnect {
        /// 目标客户端名。
        target: String,
        /// 会话模式。
        mode: RemoteMode,
    },
    /// 把引擎焦点切到指定会话（标签切换）。
    FocusSession(String),
    /// 中断指定会话（标签条 ✕）。
    AbortSession(String),
}

// ── 消息枚举（按方向分开） ──────────────────────────────────────────

/// 主进程 → 会话窗口子进程。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostToWindow {
    /// 握手（**必须是第一帧**）：协议版本 + 帧桥共享内存几何 + 主会话 ID + 窗口标题。
    Hello {
        /// 发送方协议版本（[`IPC_PROTOCOL_VERSION`]）。
        protocol: u16,
        /// 共享内存区几何（子进程据此映射/校验帧槽区域）。
        geometry: WireGeometry,
        /// 窗口当前显示的主会话 ID。
        session_id: String,
        /// 原生窗口标题。
        title: String,
    },
    /// 引擎状态快照（定频，或状态变化时）：完整 `RemoteUiState`（含会话列表与全部读数）。
    State(Box<RemoteUiState>),
    /// 显示器列表（会话建立时下发一次；子进程会话窗口的「显示屏」面板/输入坐标映射要用）。
    Displays(Vec<DisplayInfo>),
    /// 远端光标形状变化（与进程内帧通道 `FrameSink::on_cursor` 同源；子进程据此把本机鼠标
    /// 指针切成与远端一致的形状）。
    Cursor(CursorShape),
    /// 对端发来的剪贴板文本（与进程内帧通道 `FrameSink::on_clipboard` 同源；子进程会话窗口的
    /// 「粘贴到本机」按钮与自动同步用）。
    Clipboard(String),
    /// 帧桥共享内存槽里有新帧。
    FrameReady {
        /// 刚发布帧的槽索引（供诊断/校验；实际取帧按 `TripleBuffer::acquire` 语义）。
        slot: u8,
        /// 帧序号（与槽头 `seq` 相同，供诊断/去重）。
        seq: u64,
    },
    /// 结束当前窗口绑定（会话结束 / 窗口隐藏 / 主进程退出），子进程收尾退出。
    Detach {
        /// 分离原因。
        reason: DetachReason,
    },
}

/// 主进程让会话窗口分离的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DetachReason {
    /// 会话已结束。
    SessionEnded,
    /// 用户把窗口隐藏回主窗口（会话仍在）。
    WindowHidden,
    /// 主进程退出。
    HostExiting,
    /// 被新窗口实例替换（主进程重启桥接）。
    Replaced,
}

/// 会话窗口子进程 → 主进程。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowToHost {
    /// 握手应答（**必须是子进程的第一帧**）：声明协议版本供主进程核对。
    HelloAck {
        /// 子进程协议版本。
        protocol: u16,
    },
    /// 用户输入事件（转发给 `session_id` 对应的会话）。
    Input {
        /// 目标会话 ID。
        session_id: String,
        /// 输入事件（与引擎数据面同一类型，直接复用 `InputEvent` 的 serde 实现）。
        event: InputEvent,
    },
    /// 会话命令。
    Command {
        /// 发起命令的会话 ID。
        session_id: String,
        /// 命令本体。
        command: SessionCommand,
    },
    /// 子进程侧窗口已关闭（用户点 ✕ / 隐藏），会话继续运行。
    Closed,
}

// ── 共享内存几何（Hello 负载） ──────────────────────────────────────

/// 帧桥共享内存区几何的线格式（与 [`RegionLayout`] 一一对应，单独定义以免协议层直接依赖
/// 帧桥内部结构）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireGeometry {
    /// 槽数（恒 [`SLOT_COUNT`]）。
    pub slot_count: u16,
    /// 单槽步长（字节）。
    pub slot_stride: u32,
    /// 单槽负载容量（字节）。
    pub payload_capacity: u32,
    /// 区域总字节数。
    pub total_len: u64,
}

impl WireGeometry {
    /// 由帧桥布局生成。
    #[must_use]
    pub fn from_layout(layout: &RegionLayout) -> Self {
        Self {
            slot_count: SLOT_COUNT,
            slot_stride: u32::try_from(layout.slot_stride).unwrap_or(u32::MAX),
            payload_capacity: u32::try_from(layout.payload_capacity).unwrap_or(u32::MAX),
            total_len: layout.total_len as u64,
        }
    }

    /// 还原并校验成帧桥布局：容量/槽数须能通过 [`RegionLayout::plan`]，且步长与总长必须与
    /// 重算结果一致（对端给的几何不可信，任何漂移都拒绝，不按声明的大小去映射共享内存）。
    ///
    /// # Errors
    /// 槽数/容量越界、步长或总长与重算结果不符时返回 [`BridgeError`]。
    pub fn to_layout(&self) -> Result<RegionLayout, BridgeError> {
        let layout = RegionLayout::plan(self.slot_count, self.payload_capacity)?;
        let stride = u32::try_from(layout.slot_stride)
            .map_err(|_| BridgeError::Invalid("slot_stride 溢出"))?;
        if self.slot_stride != stride || self.total_len != layout.total_len as u64 {
            return Err(BridgeError::Invalid("geometry 的步长/总长与布局不一致"));
        }
        Ok(layout)
    }
}

// ── 帧格式与编解码 ──────────────────────────────────────────────────

/// 把一条消息编码成完整帧（帧头 + bincode 负载）。
///
/// # Errors
/// bincode 编码失败、负载为空或超过 [`MAX_MESSAGE_BYTES`] 时返回 [`IpcError`]。
pub fn encode_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>, IpcError> {
    let payload = bincode::serialize(msg).map_err(|e| IpcError::Codec(e.to_string()))?;
    if payload.is_empty() {
        return Err(IpcError::EmptyFrame);
    }
    if payload.len() > MAX_MESSAGE_BYTES {
        return Err(IpcError::FrameTooLarge {
            len: payload.len(),
            max: MAX_MESSAGE_BYTES,
        });
    }
    let len = u32::try_from(payload.len()).map_err(|_| IpcError::FrameTooLarge {
        len: payload.len(),
        max: MAX_MESSAGE_BYTES,
    })?;
    let mut out = Vec::with_capacity(IPC_HEADER_LEN + payload.len());
    out.extend_from_slice(&IPC_MAGIC);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// 把一帧负载（不含帧头）解码成消息。
///
/// # Errors
/// 负载不是合法的 bincode 消息（截断/未知枚举值/字段漂移）时返回 [`IpcError::Codec`]。
pub fn decode_payload<T: DeserializeOwned>(payload: &[u8]) -> Result<T, IpcError> {
    bincode::deserialize(payload).map_err(|e| IpcError::Codec(e.to_string()))
}

/// 往实现 [`Write`] 的管道写一条消息（完整写出或报错）。
///
/// # Errors
/// 编码失败或写入失败时返回 [`IpcError`]。
pub fn write_message<T: Serialize>(writer: &mut impl Write, msg: &T) -> Result<(), IpcError> {
    let frame = encode_frame(msg)?;
    writer.write_all(&frame)?;
    Ok(())
}

/// 从实现 [`Read`] 的管道读一条消息（阻塞直到读满一帧；对端关闭返回 [`IpcError::Io`]）。
///
/// 帧头先校验魔数与长度上限，再按声明长度读负载。
///
/// # Errors
/// 读失败/对端关闭、帧头非法、或负载解码失败时返回 [`IpcError`]。
pub fn read_message<T: DeserializeOwned>(reader: &mut impl Read) -> Result<T, IpcError> {
    let mut header = [0_u8; IPC_HEADER_LEN];
    reader.read_exact(&mut header)?;
    let len = check_header(&header)?;
    let mut payload = vec![0_u8; len];
    reader.read_exact(&mut payload)?;
    decode_payload(&payload)
}

/// 校验 8 字节帧头，返回负载长度。
fn check_header(header: &[u8; IPC_HEADER_LEN]) -> Result<usize, IpcError> {
    if header[..4] != IPC_MAGIC {
        return Err(IpcError::BadMagic);
    }
    let len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    let len = usize::try_from(len).unwrap_or(usize::MAX);
    if len == 0 {
        return Err(IpcError::EmptyFrame);
    }
    if len > MAX_MESSAGE_BYTES {
        return Err(IpcError::FrameTooLarge {
            len,
            max: MAX_MESSAGE_BYTES,
        });
    }
    Ok(len)
}

/// 增量帧解码器：把管道里读到的**任意分片**喂进来，切出完整消息。
///
/// 命名管道/非阻塞读一次拿到的可能是半帧或多帧：`push` 只缓冲，`next_message` 反复取直到
/// 返回 `None`。帧头先验（魔数 + 长度上限）后才等待剩余字节，伪造的超大长度不会让它先撑爆
/// 缓冲；缓冲上限即一帧最大长度 [`MAX_MESSAGE_BYTES`] + 帧头。
#[derive(Debug, Default)]
pub struct FrameDecoder {
    /// 已收到、尚未切出的字节。
    buf: Vec<u8>,
}

impl FrameDecoder {
    /// 新建空解码器。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加一段刚读到的字节。
    pub fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// 当前缓冲中尚未切出的字节数（诊断/测试用）。
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// 取出下一条完整消息的**负载**（不含帧头）；不足一帧返回 `None`。
    ///
    /// # Errors
    /// 帧头非法（魔数/空帧/超长）时返回对应 [`IpcError`]；此时缓冲里该帧已被丢弃（调用方
    /// 应断开连接，不应继续读）。
    pub fn next_payload(&mut self) -> Result<Option<Vec<u8>>, IpcError> {
        if self.buf.len() < IPC_HEADER_LEN {
            return Ok(None);
        }
        let mut header = [0_u8; IPC_HEADER_LEN];
        header.copy_from_slice(&self.buf[..IPC_HEADER_LEN]);
        let len = match check_header(&header) {
            Ok(len) => len,
            Err(err) => {
                // 帧头已坏：清空缓冲（后续字节同样不可信），避免调用方反复撞同一个错。
                self.buf.clear();
                return Err(err);
            }
        };
        let total = IPC_HEADER_LEN + len;
        if self.buf.len() < total {
            return Ok(None);
        }
        let payload = self.buf[IPC_HEADER_LEN..total].to_vec();
        self.buf.drain(..total);
        Ok(Some(payload))
    }

    /// 取出下一条完整消息并解码；不足一帧返回 `None`。
    ///
    /// # Errors
    /// 帧头非法或负载解码失败时返回 [`IpcError`]。
    pub fn next_message<T: DeserializeOwned>(&mut self) -> Result<Option<T>, IpcError> {
        match self.next_payload()? {
            Some(payload) => Ok(Some(decode_payload(&payload)?)),
            None => Ok(None),
        }
    }
}

// ── 握手 ────────────────────────────────────────────────────────────

/// 主进程侧构造握手消息（版本恒为 [`IPC_PROTOCOL_VERSION`]）。
#[must_use]
pub fn host_hello(
    geometry: WireGeometry,
    session_id: impl Into<String>,
    title: impl Into<String>,
) -> HostToWindow {
    HostToWindow::Hello {
        protocol: IPC_PROTOCOL_VERSION,
        geometry,
        session_id: session_id.into(),
        title: title.into(),
    }
}

/// 子进程侧构造握手应答。
#[must_use]
pub fn window_hello_ack() -> WindowToHost {
    WindowToHost::HelloAck {
        protocol: IPC_PROTOCOL_VERSION,
    }
}

/// 子进程侧校验主进程握手：必须是 `Hello`、版本一致、共享内存几何合法。
///
/// # Errors
/// 首帧不是 `Hello` → [`IpcError::UnexpectedMessage`]；版本不一致 → [`IpcError::VersionMismatch`]；
/// 几何非法 → [`IpcError::Codec`]。
pub fn accept_hello(msg: HostToWindow) -> Result<HelloInfo, IpcError> {
    match msg {
        HostToWindow::Hello {
            protocol,
            geometry,
            session_id,
            title,
        } => {
            if protocol != IPC_PROTOCOL_VERSION {
                return Err(IpcError::VersionMismatch {
                    ours: IPC_PROTOCOL_VERSION,
                    theirs: protocol,
                });
            }
            let layout = geometry
                .to_layout()
                .map_err(|err| IpcError::Codec(format!("共享内存几何非法：{err}")))?;
            Ok(HelloInfo {
                geometry: layout,
                session_id,
                title,
            })
        }
        _ => Err(IpcError::UnexpectedMessage("首帧必须是 Hello")),
    }
}

/// 握手通过后的参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloInfo {
    /// 已校验过的帧桥区域布局。
    pub geometry: RegionLayout,
    /// 窗口当前显示的主会话 ID。
    pub session_id: String,
    /// 原生窗口标题。
    pub title: String,
}

/// 主进程侧校验子进程握手应答（必须是 `HelloAck` 且版本一致）。
///
/// # Errors
/// 首帧不是 `HelloAck` → [`IpcError::UnexpectedMessage`]；版本不一致 → [`IpcError::VersionMismatch`]。
pub fn accept_hello_ack(msg: WindowToHost) -> Result<(), IpcError> {
    match msg {
        WindowToHost::HelloAck { protocol } => {
            if protocol != IPC_PROTOCOL_VERSION {
                return Err(IpcError::VersionMismatch {
                    ours: IPC_PROTOCOL_VERSION,
                    theirs: protocol,
                });
            }
            Ok(())
        }
        _ => Err(IpcError::UnexpectedMessage("子进程首帧必须是 HelloAck")),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use rust_tunnel_remote::{KeyEvent, MouseButton};

    use super::*;

    /// 一个 1080p 级别的测试布局。
    fn layout_1080p() -> RegionLayout {
        RegionLayout::plan(SLOT_COUNT, 1920 * 1080 * 3 / 2 + 1024).expect("合法布局")
    }

    fn geometry_1080p() -> WireGeometry {
        WireGeometry::from_layout(&layout_1080p())
    }

    /// 一条覆盖主要字段的样例状态快照（含两个会话摘要）。
    fn sample_state() -> RemoteUiState {
        use rust_tunnel_remote::{ActiveSessionInfo, SessionRole, SessionState, SessionSummary};

        let summary = |id: &str, role: SessionRole, focused: bool| SessionSummary {
            session_id: id.to_owned(),
            role,
            peer_name: if role == SessionRole::Controller {
                "HOME-NAS".to_owned()
            } else {
                "alice".to_owned()
            },
            peer_client: if role == SessionRole::Controller {
                "home-nas".to_owned()
            } else {
                String::new()
            },
            peer_platform: if role == SessionRole::Controller {
                "windows".to_owned()
            } else {
                String::new()
            },
            mode: RemoteMode::Control,
            state: SessionState::Active,
            started_at_ms: 1_700_000_000_000,
            latency_ms: Some(12),
            transport: None,
            focused,
        };
        let mut ui = RemoteUiState::default();
        ui.connected = true;
        ui.enabled = true;
        ui.capability = true;
        ui.self_platform = "windows".to_owned();
        ui.quality = QualityPreset::Hd;
        ui.frame_rate = 60;
        ui.latency_ms = Some(12);
        ui.remote_dir = "/home/nas".to_owned();
        ui.audio_enabled = true;
        ui.decode_frames = Some(59);
        ui.sessions = vec![
            summary("s1", SessionRole::Controller, true),
            summary("s2", SessionRole::Controlled, false),
        ];
        ui.active = Some(ActiveSessionInfo {
            session_id: "s1".to_owned(),
            role: SessionRole::Controller,
            peer_name: "HOME-NAS".to_owned(),
            peer_platform: "windows".to_owned(),
            mode: RemoteMode::Control,
            state: SessionState::Active,
            started_at_ms: 1_700_000_000_000,
        });
        ui
    }

    /// 全部 `SessionCommand` 变体的样例（新增变体时这里漏写会编译失败——`match` 保底另见下）。
    fn sample_commands() -> Vec<SessionCommand> {
        vec![
            SessionCommand::Focus,
            SessionCommand::SelectDisplay(2),
            SessionCommand::SetQuality(QualityPreset::Native),
            SessionCommand::SetFrameRate(60),
            SessionCommand::SendClipboard("你好".to_owned()),
            SessionCommand::RequestClipboard,
            SessionCommand::Ping,
            SessionCommand::ListRemoteDir("/data".to_owned()),
            SessionCommand::DownloadRemoteFile("/data/a.bin".to_owned()),
            SessionCommand::UploadLocalFile {
                local: PathBuf::from("C:/tmp/a.txt"),
                remote: "/data".to_owned(),
            },
            SessionCommand::CancelTransfer(42),
            SessionCommand::LockScreen,
            SessionCommand::SetAudioEnabled(true),
            SessionCommand::SetAudioVolume(150),
            SessionCommand::TriggerMigration,
            SessionCommand::SetVideoPaused(true),
            SessionCommand::Abort,
            SessionCommand::RequestConnect {
                target: "office-pc".to_owned(),
                mode: RemoteMode::Control,
            },
            SessionCommand::RequestReconnect {
                target: "office-pc".to_owned(),
                mode: RemoteMode::ViewOnly,
            },
            SessionCommand::FocusSession("s2".to_owned()),
            SessionCommand::AbortSession("s2".to_owned()),
        ]
    }

    #[test]
    fn wire_geometry_roundtrips_from_layout() {
        let layout = layout_1080p();
        let geo = WireGeometry::from_layout(&layout);
        assert_eq!(geo.slot_count, 3);
        assert_eq!(geo.to_layout(), Ok(layout));

        // 步长 / 总长被篡改：拒绝（不按声称的大小去映射）。
        let mut forged = geo;
        forged.slot_stride -= 64;
        assert!(matches!(forged.to_layout(), Err(BridgeError::Invalid(_))));
        let mut forged = geo;
        forged.total_len += 64;
        assert!(matches!(forged.to_layout(), Err(BridgeError::Invalid(_))));
        // 槽数 / 容量非法：拒绝。
        let mut forged = geo;
        forged.slot_count = 4;
        assert!(forged.to_layout().is_err());
        let mut forged = geo;
        forged.payload_capacity = 0;
        assert!(forged.to_layout().is_err());
    }

    #[test]
    fn host_to_window_messages_roundtrip() {
        let hello = host_hello(geometry_1080p(), "s1", "远程会话 · HOME-NAS");
        let messages = vec![
            hello.clone(),
            HostToWindow::State(Box::new(sample_state())),
            HostToWindow::Displays(vec![DisplayInfo {
                id: 0,
                width: 3840,
                height: 2160,
                name: "主显示器".to_owned(),
                primary: true,
            }]),
            HostToWindow::Cursor(CursorShape::IBeam),
            HostToWindow::Clipboard("对端复制的一段文字".to_owned()),
            HostToWindow::FrameReady { slot: 1, seq: 66 },
            HostToWindow::Detach {
                reason: DetachReason::SessionEnded,
            },
            HostToWindow::Detach {
                reason: DetachReason::WindowHidden,
            },
            HostToWindow::Detach {
                reason: DetachReason::HostExiting,
            },
            HostToWindow::Detach {
                reason: DetachReason::Replaced,
            },
        ];
        for msg in messages {
            let frame = encode_frame(&msg).expect("编码成功");
            // 帧头：魔数 + 小端长度。
            assert_eq!(&frame[..4], &IPC_MAGIC);
            let len = u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
            assert_eq!(len as usize, frame.len() - IPC_HEADER_LEN);
            let decoded: HostToWindow = decode_payload(&frame[IPC_HEADER_LEN..]).expect("解码成功");
            assert_eq!(decoded, msg);
        }
        // Hello 的几何也往来一遍。
        let HostToWindow::Hello {
            protocol, geometry, ..
        } = hello
        else {
            panic!("构造的是 Hello");
        };
        assert_eq!(protocol, IPC_PROTOCOL_VERSION);
        assert_eq!(geometry.to_layout().expect("合法"), layout_1080p());
    }

    #[test]
    fn window_to_host_messages_roundtrip() {
        let mut messages = vec![
            window_hello_ack(),
            WindowToHost::Closed,
            WindowToHost::Input {
                session_id: "s1".to_owned(),
                event: InputEvent::MouseMove {
                    x: 1024,
                    y: 768,
                    display: 0,
                },
            },
            WindowToHost::Input {
                session_id: "s1".to_owned(),
                event: InputEvent::MouseButton {
                    button: MouseButton::Left,
                    pressed: true,
                },
            },
            WindowToHost::Input {
                session_id: "s1".to_owned(),
                event: InputEvent::Wheel { dx: -2, dy: 5 },
            },
            WindowToHost::Input {
                session_id: "s1".to_owned(),
                event: InputEvent::Key(KeyEvent {
                    code: 0x1B,
                    pressed: true,
                    text: None,
                    modifiers: 0x02,
                }),
            },
        ];
        for command in sample_commands() {
            messages.push(WindowToHost::Command {
                session_id: "s1".to_owned(),
                command,
            });
        }
        for msg in messages {
            let frame = encode_frame(&msg).expect("编码成功");
            let decoded: WindowToHost = decode_payload(&frame[IPC_HEADER_LEN..]).expect("解码成功");
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn frame_decoder_handles_fragmented_and_coalesced_chunks() {
        let m1 = HostToWindow::State(Box::new(sample_state()));
        let m2 = HostToWindow::FrameReady { slot: 2, seq: 9 };
        let f1 = encode_frame(&m1).expect("编码");
        let f2 = encode_frame(&m2).expect("编码");

        // ① 逐字节喂：完整帧出现前一直是 None，出现后恰好吐出一条。
        let mut decoder = FrameDecoder::new();
        let mut out = Vec::new();
        for (idx, byte) in f1.iter().chain(f2.iter()).enumerate() {
            decoder.push(std::slice::from_ref(byte));
            while let Some(msg) = decoder.next_message::<HostToWindow>().expect("解码") {
                out.push(msg);
                assert!(idx + 1 >= f1.len(), "第一帧没喂完不应吐消息（idx={idx}）");
            }
        }
        assert_eq!(out, vec![m1.clone(), m2.clone()]);
        assert_eq!(decoder.buffered(), 0);

        // ② 两帧粘在一个分片里：一次 push 连续取两条。
        let mut decoder = FrameDecoder::new();
        let mut both = f1.clone();
        both.extend_from_slice(&f2);
        decoder.push(&both);
        assert_eq!(
            decoder.next_message::<HostToWindow>().expect("解码"),
            Some(m1)
        );
        assert_eq!(
            decoder.next_message::<HostToWindow>().expect("解码"),
            Some(m2)
        );
        assert_eq!(decoder.next_message::<HostToWindow>().expect("解码"), None);
        assert_eq!(decoder.buffered(), 0);
    }

    #[test]
    fn frame_decoder_rejects_bad_headers_before_buffering_payload() {
        // 魔数错：立刻报 BadMagic，缓冲清空。
        let mut decoder = FrameDecoder::new();
        decoder.push(b"XXXX\x10\x00\x00\x00");
        assert!(matches!(decoder.next_payload(), Err(IpcError::BadMagic)));
        assert_eq!(decoder.buffered(), 0, "坏帧头后缓冲清空");

        // 空帧：长度 0。
        let mut decoder = FrameDecoder::new();
        decoder.push(b"RTWB\x00\x00\x00\x00");
        assert!(matches!(decoder.next_payload(), Err(IpcError::EmptyFrame)));

        // 超长声明：不分配负载、不等数据，直接拒。
        let mut decoder = FrameDecoder::new();
        let huge = u32::try_from(MAX_MESSAGE_BYTES + 1).expect("上限内");
        let mut header = Vec::from(IPC_MAGIC);
        header.extend_from_slice(&huge.to_le_bytes());
        decoder.push(&header);
        assert!(matches!(
            decoder.next_payload(),
            Err(IpcError::FrameTooLarge { .. })
        ));
        assert_eq!(decoder.buffered(), 0);

        // 帧头不足 8 字节：等更多字节（None），不报错也不越界。
        let mut decoder = FrameDecoder::new();
        decoder.push(&IPC_MAGIC);
        assert_eq!(decoder.next_payload().expect("不足一帧不报错"), None);
        assert_eq!(decoder.buffered(), 4);
    }

    #[test]
    fn read_and_write_messages_over_a_stream() {
        let msgs = vec![
            HostToWindow::State(Box::new(sample_state())),
            HostToWindow::FrameReady { slot: 0, seq: 1 },
            HostToWindow::Detach {
                reason: DetachReason::HostExiting,
            },
        ];
        let mut wire = Vec::new();
        for msg in &msgs {
            write_message(&mut wire, msg).expect("写入成功");
        }
        let mut cursor = Cursor::new(wire);
        for expect in &msgs {
            let got: HostToWindow = read_message(&mut cursor).expect("读取成功");
            assert_eq!(&got, expect);
        }
        // 流已读完：对端关闭 → Io(UnexpectedEof)。
        let err = read_message::<HostToWindow>(&mut cursor).expect_err("读完应报错");
        assert!(
            matches!(err, IpcError::Io(ref e) if e.kind() == std::io::ErrorKind::UnexpectedEof)
        );
    }

    #[test]
    fn read_message_rejects_truncated_payload_and_bad_payload() {
        // 帧头声称 16 字节但只有 5 字节负载：read_exact 报 UnexpectedEof。
        let mut truncated = Vec::from(IPC_MAGIC);
        truncated.extend_from_slice(&16_u32.to_le_bytes());
        truncated.extend_from_slice(b"12345");
        let err = read_message::<HostToWindow>(&mut Cursor::new(truncated)).expect_err("截断");
        assert!(
            matches!(err, IpcError::Io(ref e) if e.kind() == std::io::ErrorKind::UnexpectedEof)
        );

        // 合法帧头 + 垃圾负载：bincode 解码失败 → Codec。
        let mut garbage = Vec::from(IPC_MAGIC);
        garbage.extend_from_slice(&3_u32.to_le_bytes());
        garbage.extend_from_slice(&[0xFF, 0xFF, 0xFF]);
        let err = read_message::<HostToWindow>(&mut Cursor::new(garbage)).expect_err("垃圾负载");
        assert!(matches!(err, IpcError::Codec(_)));
        // 空负载直接解码同样报 Codec，而不是 panic。
        assert!(matches!(
            decode_payload::<HostToWindow>(&[]),
            Err(IpcError::Codec(_))
        ));
    }

    #[test]
    fn hello_handshake_validates_order_and_version() {
        // 子进程侧：合法 Hello → 返回校验过的几何与标题。
        let hello = host_hello(geometry_1080p(), "s1", "远程会话 · HOME-NAS");
        let info = accept_hello(hello).expect("合法握手");
        assert_eq!(info.geometry, layout_1080p());
        assert_eq!(info.session_id, "s1");
        assert_eq!(info.title, "远程会话 · HOME-NAS");

        // 首帧不是 Hello → UnexpectedMessage。
        let err =
            accept_hello(HostToWindow::FrameReady { slot: 0, seq: 1 }).expect_err("顺序错误应拒绝");
        assert!(matches!(err, IpcError::UnexpectedMessage(_)));

        // 版本不一致 → VersionMismatch（带双方版本）。
        let wrong = HostToWindow::Hello {
            protocol: IPC_PROTOCOL_VERSION + 1,
            geometry: geometry_1080p(),
            session_id: "s1".to_owned(),
            title: "t".to_owned(),
        };
        match accept_hello(wrong).expect_err("版本不一致应拒绝") {
            IpcError::VersionMismatch { ours, theirs } => {
                assert_eq!(ours, IPC_PROTOCOL_VERSION);
                assert_eq!(theirs, IPC_PROTOCOL_VERSION + 1);
            }
            other => panic!("期望 VersionMismatch，实际 {other:?}"),
        }

        // 几何非法 → Codec（不会带着非法布局去映射共享内存）。
        let mut bad_geo = geometry_1080p();
        bad_geo.total_len += 64;
        let err = accept_hello(HostToWindow::Hello {
            protocol: IPC_PROTOCOL_VERSION,
            geometry: bad_geo,
            session_id: "s1".to_owned(),
            title: "t".to_owned(),
        })
        .expect_err("几何非法应拒绝");
        assert!(matches!(err, IpcError::Codec(_)));

        // 主进程侧：HelloAck 正确；顺序/版本错误各自报对。
        assert!(accept_hello_ack(window_hello_ack()).is_ok());
        assert!(matches!(
            accept_hello_ack(WindowToHost::Closed),
            Err(IpcError::UnexpectedMessage(_))
        ));
        assert!(matches!(
            accept_hello_ack(WindowToHost::HelloAck {
                protocol: IPC_PROTOCOL_VERSION + 1
            }),
            Err(IpcError::VersionMismatch { .. })
        ));
    }

    #[test]
    fn frame_size_limit_is_enforced_both_ways() {
        // 编码侧：超过上限的字符串负载被拒（不产生超大帧）。
        let huge = "x".repeat(MAX_MESSAGE_BYTES + 1);
        let msg = WindowToHost::Command {
            session_id: "s1".to_owned(),
            command: SessionCommand::SendClipboard(huge),
        };
        assert!(matches!(
            encode_frame(&msg),
            Err(IpcError::FrameTooLarge { .. })
        ));

        // 解码侧：声明的长度恰好等于上限时帧头通过（负载还没到 → None）。
        let mut decoder = FrameDecoder::new();
        let mut header = Vec::from(IPC_MAGIC);
        header.extend_from_slice(
            &u32::try_from(MAX_MESSAGE_BYTES)
                .expect("上限内")
                .to_le_bytes(),
        );
        decoder.push(&header);
        assert_eq!(decoder.next_payload().expect("帧头合法"), None);
        // 声明的长度超过上限：立刻拒。
        let mut header = Vec::from(IPC_MAGIC);
        header.extend_from_slice(
            &u32::try_from(MAX_MESSAGE_BYTES + 1)
                .expect("上限内")
                .to_le_bytes(),
        );
        let mut decoder = FrameDecoder::new();
        decoder.push(&header);
        assert!(matches!(
            decoder.next_payload(),
            Err(IpcError::FrameTooLarge { .. })
        ));
    }

    #[test]
    fn errors_render_human_readable_text() {
        // Display 覆盖全部分支（现场日志要靠它看懂断连原因）。
        let cases = [
            IpcError::BadMagic,
            IpcError::EmptyFrame,
            IpcError::FrameTooLarge { len: 9, max: 1 },
            IpcError::Codec("bad".to_owned()),
            IpcError::VersionMismatch { ours: 1, theirs: 2 },
            IpcError::UnexpectedMessage("首帧必须是 Hello"),
            IpcError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "pipe closed",
            )),
        ];
        for err in cases {
            assert!(!err.to_string().is_empty());
        }
    }
}
