//! NVENC H.264 4:2:0 编码器：BGRA/RGBA 纹理输入、Annex B 输出。
//!
//! # 数据通路
//!
//! 调用方给的是 **CPU 侧 BGRA 或 RGBA**（通道顺序由 [`InputFormat`] 选择）。
//! 本模块在 NVIDIA 设备上建一块 `B8G8R8A8_UNORM` / `R8G8B8A8_UNORM` 纹理，
//! 每帧 `UpdateSubresource` 上传后用 `NV_ENC_BUFFER_FORMAT_ARGB` /
//! `NV_ENC_BUFFER_FORMAT_ABGR` 注册/映射给 NVENC，由驱动内部完成 RGB→NV12
//! （4:2:0）转换。**不做 CPU 色彩空间或通道转换**。
//!
//! # 输入尺寸与编码尺寸
//!
//! 纹理按 [`EncoderConfig::source_width`] / [`EncoderConfig::source_height`]
//! 创建；编码尺寸由 [`EncoderConfig::width`] / [`EncoderConfig::height`] 决定。
//! 两者不同时把源尺寸填进 `NV_ENC_PIC_PARAMS.inputWidth/Height`。
//!
//! **实测结论（RTX 5070 Ti + 驱动 13.1）**：驱动接受 4K 源 + 1080p 编码，但
//! 输出的是**左上角 1920x1080 裁剪**，不是缩放——两帧仅左上区域之外的内容不同
//! 时，P 帧码流逐字节相同。因此适配层要缩放仍需自行下采样（CPU box 或 GPU）。
//!
//! # 生命周期
//!
//! [`NvencEncoder`] 只借用 [`NvencApi`]（`&'a`），不拥有它；用
//! `OnceLock` + `Box::leak` 拿到 `&'static NvencApi` 即可构造
//! `NvencEncoder<'static>`。
//!
//! **设备由编码器拥有**（`Arc<D3d11>`）：调用方可以把**采集源的同一块设备**
//! 传进来，而不是每次新建一块 NVIDIA 设备；持有 `Arc` 同时保证设备在编码器
//! 存活期间不会被释放。
//!
//! # 两条输入通路
//!
//! - **CPU 上传**（[`NvencEncoder::encode_bgra`] / [`NvencEncoder::encode_rgba`]）：
//!   `UpdateSubresource` 写进本编码器自有的输入纹理。跨设备采集（Intel 核显采集
//!   + NVIDIA 独显编码）或需要 CPU 缩放时走这条。
//! - **GPU 纹理直通**（[`NvencEncoder::encode_texture`]）：调用方的采集纹理经
//!   `nvEncRegisterResource` 注册、逐帧 `nvEncMapInputResource` 后直接交给 NVENC，
//!   **不落 CPU**。前提是纹理与编码器同一设备且尺寸相等（NVENC 只裁剪不缩放）。
//!
//! 直通路径的注册按**纹理对象地址**缓存（采集纹理池反复复用同一批纹理），
//! 因此只有首帧付注册成本。任何注册/映射失败都返回错误，由调用方回退到 CPU
//! 上传——一次失败**不该**关掉整条 GPU 采集路径。
//!
//! # 关键配置
//!
//! - H.264 High profile、**峰值受限 VBR**（均值 = 峰值 × 70%）、`frameIntervalP = 1`
//!   （无 B 帧）、`gopLength = NVENC_INFINITE_GOPLENGTH`（无限 GOP）。
//! - `NV_ENC_TUNING_INFO_LOW_LATENCY` + **四分之一分辨率两遍编码** + **空间 AQ（强度 8）**：
//!   桌面文本是「大片平坦背景 + 少量高频笔画」，单遍无 AQ 会把笔画一起量化糊
//!   （旧的 `ULTRA_LOW_LATENCY` 预设正是这样）。
//! - **QP 上限 `MAX_QP`（26）**：按质量下限编码、码率当预算（RDP RemoteFX/Parsec 的
//!   做法）。只给码率时编码器会把预算摊到整幅画面，文字被平均掉。
//! - **intra refresh（GDR，周期 `INTRA_REFRESH_SECONDS` 秒）**：参考帧持续自愈且没有
//!   关键帧尖峰（驱动不支持时自动退回周期 IDR）。
//! - 只在调用方要求时用 `NV_ENC_PIC_FLAG_FORCEIDR` 产生 IDR（并同时
//!   `OUTPUT_SPSPPS`，保证任何 IDR 都能独立解码）。
//! - VUI 打 BT.709 + limited range 标签。
//!
//! # 为什么不用重建来实现 `set_bitrate` / `set_fps`
//!
//! 重建编码器会强制一个 IDR。QoS 闭环每秒都可能调整码率，若每次都插 IDR，
//! 就等于每秒制造一次带宽尖峰。因此这里走 `nvEncReconfigureEncoder` 的
//! **在线重配置**路径：`resetEncoder = 0`、`forceIDR = 0`。
//!
//! # 异步编码流水（W2-4）
//!
//! 会话按 `enableEncodeAsync = 1` 初始化；只有驱动声明
//! `NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT > 0` 且 `nvEncRegisterAsyncEvent` 注册 win32
//! 手动重置事件池成功才启用异步。
//!
//! **默认开启（2026-12-23 起）**：同步路径吞吐相当，但异步配合客户端的限时收集预算
//! （`VideoEncoderApi::deferred_frame_wait_budget`，默认 12 ms）可在不增加延迟的前提下
//! 保留帧间重叠的吞吐优势；`RUST_TUNNEL_NVENC_ASYNC=0`/`off`/`false` 可强制同步路径。
//!
//! **完成事件卡死根因与修复（2026-12-20 晚）**：旧实现让所有在飞帧**共用一个**手动重置
//! 事件，并在收集循环里每 ≤2 ms **提前**调用 `nvEncLockBitstream(doNotWait=1)` 探测输出。
//! 真机压测（RTX 5070 Ti / 驱动 621.24，4K H.265 高熵大帧 160–345 KB）表明：**在完成
//! 事件置位前调用非阻塞 lock 会让驱动把该输出槽永久留在 `LOCK_BUSY`**——与在线重配置
//! 无关，重配置只是放大命中概率（关重配置约 19 s 命中；200 ms 一次码率/帧率重配置
//! 2–5 s 命中），3 个在飞帧相继卡死后只能重建编码器（500 ms 超时 + 2 s Drop 排空 +
//! 重建 IDR ≈ 3.5 s 冻结）。修复：
//! 1. 每个输出 bitstream 各配一个已注册的手动重置事件（编程指南要求「事件数 = 输出
//!    缓冲数，一一对应」），提交前复位该槽事件；
//! 2. 收集严格按指南顺序：先等**该槽自己的**完成事件置位，置位后才
//!    `nvEncLockBitstream(doNotWait=1)`；事件未置位直接返回未就绪，**绝不提前 lock**。
//!
//! 修复后同一压测（4K H.265 噪声大帧、120 档、CPU 上传/纹理直通、100–200 ms 一次
//! 重配置、45–60 s）0 次超时、0 次卡死（改前 2–5 s 必现）。流水图：
//!
//! ```text
//! submit_*_async(pixels / texture)                         ── 调用方此时可准备下一帧 ──
//!   ├─ CPU 像素：UpdateSubresource → 空闲输入槽 i（i ∈ 0..ASYNC_MAX_IN_FLIGHT）
//!   ├─ GPU 纹理：direct 缓存借出注册 → nvEncMapInputResource（在飞期间不解映射）
//!   └─ ResetEvent(事件 j) → nvEncEncodePicture{ inputBuffer=槽映射, outputBitstream=池 j,
//!                          completionEvent=事件 j } → 立即返回 EncodeTicket{seq}
//!             │
//!             ▼
//! collect_one(timeout) / try_collect()
//!   └─ WaitForSingleObject(事件 j, 超时) ──置位后才──> nvEncLockBitstream(doNotWait=1)
//!        ├─ NV_ENC_SUCCESS：拷出码流 → nvEncUnlockBitstream → 释放输入（CPU 槽归还 /
//!        │                  纹理解映射并归还 direct 缓存）→ 喂 AdaptiveQp → 返回包
//!        ├─ LOCK_BUSY / ENCODER_BUSY：事件已置位但输出暂不可见，短步重试到 deadline
//!        └─ 其他错误：返回错误，帧留在队列（调用方重试或 Drop 收尾）
//! ```
//!
//! - **输入生命周期**：在飞帧输出被锁出之前，输入纹理/槽位不改写、不解映射；同一条
//!   GPU 纹理在飞期间重复 `submit_texture_async` 返回错误。CPU 槽与输出 bitstream
//!   池各 `ASYNC_MAX_IN_FLIGHT`（3）份，一一对应在飞帧。
//! - **输出顺序**：FIFO（`VecDeque`：`Ready` 前缀 + `InFlight` 后缀），与提交顺序一致。
//! - **在飞上限**：在飞已满时 `submit_*` 先把最老一帧收成 `Ready`（保序、不丢帧，等待
//!   上限 `ASYNC_SUBMIT_DRAIN_TIMEOUT`），再提交新帧；未取输出总数上限
//!   `ASYNC_MAX_PENDING`（16），超过返回错误。`in_flight()` 返回全部未 collect 帧数
//!   （在飞 + 已就绪）。
//! - **重配置时机**：`set_bitrate`/`set_fps`/同步 API/自适应 QP 触发
//!   `nvEncReconfigureEncoder` 前，先把在飞帧锁出转成 `Ready`（限时、保序、不丢帧），
//!   确认没有在飞帧才会话参数变化；自适应 QP 更新先记为 `deferred_qp`，在 collect
//!   尾部或空闲 submit 时排空并应用。
//! - **粘性回退**：初始化任一步（初始化/能力/事件注册/槽位或 bitstream 创建）失败时
//!   销毁本次会话并以同步模式重建（只 warn 一次）；运行期 `nvEncEncodePicture` 失败
//!   且没有在飞帧时把 `async_enabled` 置 false 并把本帧落到同步编码（不丢帧）；失败
//!   后不会自动恢复，直到重建编码器。同步回退模式下 `submit_*_async` 直接同步编码进
//!   `Ready` 队列，`collect_*` 语义不变。
//! - **同步 API**：`encode*`/`encode_into`/`encode_texture*` 签名与行为不变；在异步会话
//!   上照常可用（先排空在飞异步帧，再走 `completionEvent` + 阻塞 lock 的旧路径）。
//! - **adapter 接线建议**：`NvencAdapter` 把「读回/缩放/上传」与「取包」拆开——每帧
//!   `submit_*_async` 拿到票据后立刻准备下一帧，再用 `collect_one` 取上一帧的
//!   `EncodedPacket`（发送队列持有的 `EncodedVideo` 可直接接管 `packet.data`，无需拷贝）；
//!   首次需等包时先 `collect_one` 再准备帧即可维持 2 帧在飞。解码/发送慢于编码时在
//!   `in_flight() == ASYNC_MAX_IN_FLIGHT` 处自然背压（或继续 submit 自动排空最老帧）。

use super::{codec_guid, status_err, status_ok, sys, NvencApi, NvencSession};
use crate::codec::CodecKind;
use crate::d3d11::D3d11;
use crate::WinVideoError;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{Interface as _, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};

/// 允许的最大编码宽度（像素）。
///
/// 3840 = **原生分辨率**（硬件 H.264 4K）的上限。默认会话仍由引擎按 1920 编码，
/// 这条只是**校验边界**、不是默认值；NVENC 的真实上限另由创建会话时的
/// `NV_ENC_CAPS_WIDTH_MAX` 核对。H.264 4:2:0 在消费级 NVENC 上编 4K 是常规能力。
pub const MAX_ENCODE_WIDTH: u32 = 3840;
/// 允许的最大编码高度（NVENC H.264 能力上限）。
pub const MAX_ENCODE_HEIGHT: u32 = 4096;
/// 允许的最大输入（源）边长；4K 采集源为 3840x2160。
pub const MAX_SOURCE_DIMENSION: u32 = 4096;

/// 输入像素的通道顺序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputFormat {
    /// 自顶向下 BGRA（采集侧 WGC/DXGI 原生格式）。
    #[default]
    Bgra,
    /// 自顶向下 RGBA（remote 数据面的 `VideoEncoderApi::encode` 格式）。
    Rgba,
}

impl InputFormat {
    /// 对应的 NVENC 输入缓冲格式。
    #[must_use]
    pub fn buffer_format(self) -> sys::NV_ENC_BUFFER_FORMAT {
        match self {
            Self::Bgra => sys::_NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ARGB,
            Self::Rgba => sys::_NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ABGR,
        }
    }

    /// 对应的 DXGI 纹理格式。
    #[must_use]
    pub fn dxgi_format(self) -> DXGI_FORMAT {
        match self {
            Self::Bgra => DXGI_FORMAT_B8G8R8A8_UNORM,
            Self::Rgba => DXGI_FORMAT_R8G8B8A8_UNORM,
        }
    }

    /// 每个像素的字节数（两种格式都是 4）。
    #[must_use]
    pub const fn bytes_per_pixel(self) -> u32 {
        4
    }
}

/// NVENC 编码器参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    /// 编码宽度（像素，必须为偶数）。
    pub width: u32,
    /// 编码高度（像素，必须为偶数）。
    pub height: u32,
    /// 目标帧率（帧/秒）。
    pub fps: u32,
    /// 目标码率（kbps）。
    pub bitrate_kbps: u32,
    /// 输入纹理的通道顺序，默认 [`InputFormat::Bgra`]。
    pub input_format: InputFormat,
    /// 输入（源）宽度；默认等于 `width`。用于让 NVENC 尝试输入缩放。
    pub source_width: u32,
    /// 输入（源）高度；默认等于 `height`。
    pub source_height: u32,
    /// 编码标准（默认 H.264）。
    pub codec: CodecKind,
    /// 是否使用 4:4:4 色度（8-bit）：`true` 时 H.264 用 High 4:4:4 Predictive
    /// profile、H.265 用 Format Range Extensions（Main 4:4:4）profile，色度不子采样。
    ///
    /// 输入像素仍是 BGRA/RGBA/RGBA 纹理，驱动内部转成 YUV 4:4:4（实测 RTX 5070 Ti
    /// + 驱动 13.1 的 H.264/HEVC 4:4:4 编码均接受 `ARGB`/`ABGR` 输入）。
    pub four_four_four: bool,
}

impl EncoderConfig {
    /// 构造参数并做基本校验（BGRA 输入、源尺寸 = 编码尺寸、H.264）。
    ///
    /// # Errors
    /// 尺寸越界/为奇数、帧率为 0 或码率为 0 时返回 [`WinVideoError::Config`]。
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, WinVideoError> {
        let config = Self {
            width,
            height,
            fps,
            bitrate_kbps,
            input_format: InputFormat::Bgra,
            source_width: width,
            source_height: height,
            codec: CodecKind::H264,
            four_four_four: false,
        };
        config.validate()?;
        Ok(config)
    }

    /// 指定编码标准（H.264 / H.265）。
    #[must_use]
    pub fn with_codec(mut self, codec: CodecKind) -> Self {
        self.codec = codec;
        self
    }

    /// 指定是否使用 8-bit 4:4:4 色度（High 4:4:4 Predictive / HEVC Format Range Extensions）。
    #[must_use]
    pub fn with_four_four_four(mut self, four_four_four: bool) -> Self {
        self.four_four_four = four_four_four;
        self
    }

    /// 本配置是否启用 4:4:4 色度。
    #[must_use]
    pub fn four_four_four(&self) -> bool {
        self.four_four_four
    }

    /// 当前配置的编码标准。
    #[must_use]
    pub fn codec(&self) -> CodecKind {
        self.codec
    }

    /// 指定输入通道顺序。
    #[must_use]
    pub fn with_input_format(mut self, format: InputFormat) -> Self {
        self.input_format = format;
        self
    }

    /// 指定输入（源）尺寸，与编码尺寸不同时交给 NVENC 尝试缩放。
    #[must_use]
    pub fn with_source_size(mut self, width: u32, height: u32) -> Self {
        self.source_width = width;
        self.source_height = height;
        self
    }

    /// 校验尺寸与码率参数。
    fn validate(self) -> Result<(), WinVideoError> {
        if self.width == 0 || self.height == 0 {
            return Err(WinVideoError::Config("编码尺寸不能为 0".to_owned()));
        }
        if self.width > MAX_ENCODE_WIDTH {
            return Err(WinVideoError::Config(format!(
                "编码宽度 {} 超过上限 {MAX_ENCODE_WIDTH}",
                self.width
            )));
        }
        if self.height > MAX_ENCODE_HEIGHT {
            return Err(WinVideoError::Config(format!(
                "编码高度 {} 超过上限 {MAX_ENCODE_HEIGHT}",
                self.height
            )));
        }
        // 4:2:0 输出要求宽高都是偶数。
        if !self.width.is_multiple_of(2) || !self.height.is_multiple_of(2) {
            return Err(WinVideoError::Config(format!(
                "4:2:0 编码要求宽高为偶数，收到 {}x{}",
                self.width, self.height
            )));
        }
        if self.source_width == 0 || self.source_height == 0 {
            return Err(WinVideoError::Config("输入尺寸不能为 0".to_owned()));
        }
        if self.source_width > MAX_SOURCE_DIMENSION || self.source_height > MAX_SOURCE_DIMENSION {
            return Err(WinVideoError::Config(format!(
                "输入尺寸 {}x{} 超过上限 {MAX_SOURCE_DIMENSION}",
                self.source_width, self.source_height
            )));
        }
        if !self.source_width.is_multiple_of(2) || !self.source_height.is_multiple_of(2) {
            return Err(WinVideoError::Config(format!(
                "输入尺寸必须为偶数，收到 {}x{}",
                self.source_width, self.source_height
            )));
        }
        if self.fps == 0 {
            return Err(WinVideoError::Config("帧率不能为 0".to_owned()));
        }
        if self.bitrate_kbps == 0 {
            return Err(WinVideoError::Config("码率不能为 0".to_owned()));
        }
        Ok(())
    }
}

/// 一帧编码输出：4 字节大端长度前缀 + Annex B 字节流。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedPacket {
    /// 已带 4 字节大端长度前缀的 Annex B 码流。
    pub data: Vec<u8>,
    /// 本帧是否是关键帧（IDR / I / intra refresh）。
    pub keyframe: bool,
}

impl EncodedPacket {
    /// 码流字节数（不含 4 字节长度前缀）。
    #[must_use]
    pub fn payload_len(&self) -> usize {
        self.data.len().saturating_sub(4)
    }
}

/// 异步提交票据：`submit_*_async` 返回的顺序号。
///
/// 输出严格按提交顺序返回（NVENC 按提交顺序产出，队列也是 FIFO），所以票据主要
/// 用于日志/对账；`collect_one`/`try_collect` 不需要传票据。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EncodeTicket {
    /// 提交顺序号（从 0 单调递增，进程内每个编码器独立）。
    seq: u64,
}

impl EncodeTicket {
    /// 提交顺序号。
    #[must_use]
    pub const fn seq(self) -> u64 {
        self.seq
    }
}

/// 异步编码运行状态快照（观测/排障用，`NvencEncoder::async_stats()` 返回）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AsyncEncodeStats {
    /// 硬件异步是否生效（`false` = 同步回退路径：环境关闭、初始化失败或运行期回退）。
    pub async_enabled: bool,
    /// 尚未被 collect 的帧数（在飞 + 已就绪）。
    pub pending: usize,
    /// 真正在硬件中编码、尚未锁出码流的帧数。
    pub in_flight: usize,
    /// 在飞上限（[`ASYNC_MAX_IN_FLIGHT`]）。
    pub max_in_flight: usize,
    /// 累计 `submit_*_async` 成功次数。
    pub submitted: u64,
    /// 累计 `collect_*` 取出的帧数。
    pub collected: u64,
    /// 是否发生过回退（初始化失败转同步或运行期粘性回退）。
    pub fell_back: bool,
    /// 最近一次 submit 的耗时（微秒，含像素上传/纹理映射 + `nvEncEncodePicture`）。
    pub last_submit_us: u64,
    /// 最近一次带等待的 collect 耗时（微秒，含等待输出 + 锁码流拷贝 + 释放输入）。
    pub last_collect_us: u64,
}

fn check(status: sys::NVENCSTATUS, context: &str) -> Result<(), WinVideoError> {
    if status_ok(status) {
        Ok(())
    } else {
        Err(status_err(context, status))
    }
}

/// 把 kbps 换算成 NVENC 需要的 bps（饱和，避免溢出）。
fn kbps_to_bps(kbps: u32) -> u32 {
    kbps.saturating_mul(1000)
}

/// VBV 缓冲涵盖的帧数。
///
/// 旧实现是「半秒码率」：10 Mbps 档允许单帧吃掉 625 KB，在 2 Mbps 链路上要走
/// 500 ms，期间后续帧全被堵住（实测帧到达抖动 400–500 ms）。
///
/// **但也不能压到两帧**：VBV 同时是**单帧比特上限**，而关键帧要编码整幅画面。两帧在
/// 60 fps 下只有 33 ms 的预算——10 Mbps 档约 41 KB，内容上限收紧到 1.2 Mbps 时只剩
/// 5 KB，1080p 文本必然糊；而静态画面的 P 帧没有残差，糊掉的参考帧不会自愈（现场表现
/// 就是「静止一会儿字突然完全看不清」）。6 帧在 60 fps 下是 100 ms、30 fps 下 200 ms；
/// 高分辨率/高帧率下再被 [`VBV_BURST_PERMILLE`]（100 ms）封顶，避免 4K 整屏单帧吞掉整段链路时间。
const VBV_FRAMES: u32 = 6;

/// 单帧比特预算的**每像素上限**（2 bit/px）：整页重绘（切标签、最大化窗口）的清晰度下限。
///
/// 一帧整页变化想接近无损（QP ≈ 20 的 H.264 文本），需要 **1–2 bit/像素**。而「6 帧码率」
/// 这条口径在 4K/60 fps/40 Mbps 下只有 4 Mbit（≈0.5 bit/px），整页一换就被量化成一团；
/// 更糟的是它跟随**时变码率**——内容上限一压，预算还会再塌一截。所以这里按几何给足
/// 2 bit/px（1080p ≈520 KB、4K ≈2 MB），再用「不超过 0.35 秒码率」兜住低带宽场景
/// （见 [`vbv_size`]），避免一帧吃掉半秒量级的链路时间。
const VBV_BITS_PER_PIXEL: u32 = 2;

/// 单帧比特预算的**时间上界**（千分比：100 = 0.1 秒码率）。
///
/// VBV 同时是**单帧比特上限**，而一张 IDR 的写出时间直接决定它后面那些帧的排队延迟：
/// 10 Mbps 链路上 518 KB（旧口径「1 秒码率」）要写约 414 ms，100 ms 封顶后是 125 KB。
/// 真机 4K 整屏滚动/最大化场景（每帧整屏变化）实测 QP 20 单帧 0.5–1.2 MB：旧 0.35 s 口径
/// 在 60 Mbps 下允许 2.07 MB 单帧（≈276 ms 链路时间），QoS 下发后更会堆出秒级队列并触发
/// 编码预算跳帧（4K60 滚动实测只剩 5–8 fps）。单帧上限收到 100 ms 后，编码器必须先提 QP
/// 压小单帧，而不是把整段链路时间押在一张帧上。
///
/// 影响面（「六帧码率」这条口径都不受影响）：
/// - 1080p/30fps/10 Mbps：2 bit/px 的 518 KB 被 0.35 s 封到 **437 KB**；
/// - 2 Mbps 档（1080p/30fps）：250 KB → **87 KB**；
/// - 4K/60fps/40 Mbps：2 bit/px 的 2.07 MB 被 0.35 s 封到 **1.75 MB**（仍合 1.69 bit/px，
///   落在「1–2 bit/px 接近无损」区间内）；4K/60fps/**60 Mbps**（原生分辨率上限）才真正由
///   2 bit/px 决定（16.59 Mbit < 21 Mbit）。
///
/// **不是**真机「IDR 占 43% 字节」的主因：那是**频率**问题（补丁模式每 3 秒进入一次都要
/// 一张基准 IDR），由 `controlled.rs` 的进入门槛与冷却退避解决。本项收益主要落在**低码率
/// 档位**与 QoS 降档后的会话。
const VBV_BURST_PERMILLE: u32 = 100;

/// `NV_ENC_RC_PARAMS` 的 VBV 缓冲大小（位）：
/// `max(`[`VBV_FRAMES`] 帧的码率, min(每像素 [`VBV_BITS_PER_PIXEL`], 0.10 秒码率)`)`，至少 1 位。
///
/// `fps == 0` 按 1 处理（避免除零；正常构造路径已拒绝 0 帧率）。
///
/// **NVENC 的优越处**：`set_bitrate` / `set_fps` 会用 `nvEncReconfigureEncoder` 按新参数
/// 重算这里（`resetEncoder=0`/`forceIDR=0`，不重建、不插 IDR），所以 QoS 降档后单帧预算
/// 立刻跟着收紧。MFT 路径做不到这一点（运行期重设缓冲会给下一帧插 IDR），只在创建时设一次。
fn vbv_size(bps: u32, fps: u32, width: u32, height: u32) -> u32 {
    let frames = (bps / fps.max(1)).saturating_mul(VBV_FRAMES);
    let pixels = width
        .saturating_mul(height)
        .saturating_mul(VBV_BITS_PER_PIXEL);
    // 单帧最多吃掉 0.35 秒的链路时间（见 [`VBV_BURST_PERMILLE`]）：低带宽（或 Smooth 档）
    // 下不允许单帧吃掉半秒量级的链路；高带宽下每像素额度才有意义。先升到 u64：40–60 Mbps
    // 的 `bps × 350` 会越过 u32（40 M × 350 = 14 G），在 u32 里饱和会得到离谱的上界。
    let burst_cap =
        u32::try_from(u64::from(bps) * u64::from(VBV_BURST_PERMILLE) / 1000).unwrap_or(u32::MAX);
    frames.max(pixels.min(burst_cap.max(1))).max(1)
}

/// 一轮 **intra refresh（GDR）** 覆盖的时间（秒）：约 1 秒内把整屏刷成 intra。
///
/// 太短（< 0.5 秒）每帧的 intra 条带占比高，码率开销明显；太长参考帧自愈变慢，用户
/// 看到的糊会持续更久。注意周期是**按配置 fps 算的帧数**：实际编码帧率若只有一半
/// （静止画面只发保活帧），一轮刷新就要 2 秒——这就是现场「糊 4–5 秒才恢复」的量级
/// （旧值 2 秒 × 实际帧率减半 ≈ 4 秒）。
const INTRA_REFRESH_SECONDS: u32 = 1;

/// 一轮 intra refresh 的帧数（`fps × INTRA_REFRESH_SECONDS`，至少 1）。
///
/// NVENC 要求 `intraRefreshCnt <= intraRefreshPeriod`；两者取同一个值 = 每帧均匀刷新
/// `1/period` 的宏块。
fn intra_refresh_frames(fps: u32) -> u32 {
    fps.max(1).saturating_mul(INTRA_REFRESH_SECONDS)
}

/// 自适应 QP 上限：**用质量换帧率**的闭环（纯逻辑，便于单测）。
///
/// 固定 QP 地板（默认 20）在 4K60 高熵内容（全屏视频、复杂动画）上需要 ~45–50 Mbps，
/// 链路只有 20–30 Mbps 时编码器被地板顶住、出码远超目标码率，发送侧编码预算只能跳帧——
/// 实测帧率掉到 19 fps。这里按窗口统计「每帧实际字节数 vs 目标均值码率的每帧预算」：
/// - 持续超预算（> 1.25×）→ QP 上限 +3（编码器可以量化得更狠，帧变小、帧率保住）；
/// - 明显欠预算（< 0.5×）→ QP 上限 -4，回到 [`Self::base_qp`] 为止；
/// - 远低于预算（< 0.25×，静止桌面/保活帧）→ **立刻回到**画质地板，保证停止运动后
///   下一个窗口就恢复清晰，而不是按 -2/窗 慢慢回落（旧实现从 40 回到 20 要 10 个窗口，
///   静止桌面的 66 ms 保活帧下约 10 秒——这就是「切窗口/最小化后动不动模糊」的来源）；
/// - 中间地带不动。
///
/// 窗口按**时间**（约 250 ms）或帧数（`fps / 4`，取先到者）结算：旧实现只按帧数，
/// 而编码预算跳帧时实际帧率只有 7 fps，一个 15 帧窗口被拉长到 2 秒，QP 还没放宽
/// 就已经卡了好几秒。时间窗口让高帧率时行为不变、低帧率时仍按真实时间收敛。
///
/// # 内容自适应（W2-3）
///
/// 仅看字节 vs 预算分不清「整屏视频」和「打字/页面重绘的文本 UI」——两者都可能瞬间
/// 超预算，但文本 UI 宁可让 VBV 吃尖峰也不该把字量化糊。这里叠加**零成本**的驱动
/// 统计（`NV_ENC_LOCK_BITSTREAM` 已返回的 `averageMVX/Y`、`intraMBCount/interMBCount`，
/// 不增加驱动调用、不需要 `nvEncGetEncodeStats` 绑定），把每个结算窗口归为三类：
/// - [`ContentClass::Static`]（静止/准静止）：远低于预算，或欠预算且平均运动矢量≈0
///   → 直接回画质地板上限（`base_qp`）；打字/光标/时钟这类「低码率文本」也走这条，
///   文字始终停在地板质量。
/// - [`ContentClass::TextUi`]（低熵文本/UI）：低运动、窗口比值 ≤ 1.5× → 升 QP 更谨慎
///   （每窗 +1，上限收紧到 `base_qp + 12`），一欠预算（< 0.5×）就回地板，不按 -4 磨。
/// - [`ContentClass::HighEntropy`]（运动/高熵）：沿用旧策略（超预算 +3 直到硬上限 46，
///   欠预算 -4，远低于预算回地板）；**只在超预算时升**，QP 不会在预算内无故上跳。
///
/// 驱动未返回统计（字段全零）或关闭开关（[`CONTENT_ADAPT_ENV`] = `0`/`off`/`false`）
/// 时行为与旧实现逐位一致（无统计时分类退化为「远低于预算 = 静止，其余按高熵」，而
/// 高熵路径与旧策略完全相同）。
///
/// 调整通过 `nvEncReconfigureEncoder` 在线完成（不重建、不插 IDR）。
#[derive(Debug, Clone)]
struct AdaptiveQp {
    /// 画质地板（`crate::max_qp()`，即静止/文本场景使用的 QP 上限）。
    base_qp: u32,
    /// 放宽上限（再高画质不可接受）。
    hard_cap: u32,
    /// 当前生效的 QP 上限。
    current_qp: u32,
    /// 编码器当前峰值码率（bps），用于算每帧均值预算（VBR 均值 = 峰值的 70%）。
    peak_bps: u32,
    /// 当前目标帧率。
    fps: u32,
    /// 本窗口累计的编码帧数与字节数。
    window: u32,
    bytes: u64,
    /// 内容自适应策略开关（`false` = 旧「仅按字节 vs 预算」逻辑）。
    content_adapt: bool,
    /// 本窗口内带驱动统计的帧数与运动幅度累加（见 [`MotionSummary`]）。
    motion: MotionSummary,
    /// 本窗口的起始时刻（时间窗口，见类型文档）。
    window_started: std::time::Instant,
    /// 上一窗口是否超预算：超预算时窗口缩短到 60 ms 快速收敛（码率刚被 QoS 砍半或会话
    /// 起步目标是慢链路时，250 ms 窗口 + 3 的阶梯要约 1 秒才把 QP 抬到位，这 1 秒里
    /// 编码器仍按高码率出码，链路队列一直排不空）。
    hot: bool,
    /// 超预算之后连续非超预算窗口数（见 [`QUIET_WINDOWS_TO_RECOVER`]）。
    quiet_windows: u32,
    /// 本轮连续超预算窗口的起点（决定何时允许放宽 QP 上限，见 [`QP_RAISE_HOLD`]）；
    /// 非超预算窗口清零。
    over_since: Option<std::time::Instant>,
    /// 砍码率（[`Self::set_peak_bps`] 下降）后的首个超预算窗口直接允许放宽，不等持续门槛。
    qp_raise_hold_bypass: bool,
    /// 连续「静止/极小帧」窗口数：只有连续这么多个静止窗口才允许直接回画质地板。
    /// 快速切换时的窗口里往往混着一次整屏变化（字节未超 1.25× 但远大于静止保活），
    /// 不能算静止，否则回地板后下一次切换又出巨帧（QP 46↔20 周期振荡）。
    static_streak: u32,
    /// 当前窗口内最大单帧字节数（静止判定还要看它，见 [`STATIC_MAX_FRAME_BYTES`]）。
    max_frame_bytes: usize,
}

/// 自适应 QP 的上限。
///
/// 32 是 4K 高熵 60 fps 在 40 Mbps 档位下实测够用的上限（QP 29 已能 59 fps / 25 Mbps）；
/// 但限速链路上目标码率会降到 20/10 Mbps 甚至更低——4K60 高熵在 QP 32 下最低只能出到
/// ~10–16 Mbps，编码器压不下去，链路队列永远排不空（10 Mbps 限速实测 e2e 稳定 2.6 秒）。
/// 故硬上限放到 46：只在帧大小仍远超窗口预算（>1.25×）时才会继续放宽，静态/文本场景
/// 帧本来就远低于预算，QP 仍停在地板 20（画质不受影响）。
const ADAPTIVE_QP_CAP: u32 = 46;

/// 自适应调整的窗口长度（约 250 ms：`fps / 4` 帧，先到者触发）。
const ADAPTIVE_QP_WINDOW: std::time::Duration = std::time::Duration::from_millis(250);

/// 超预算（`hot`）时的快速窗口：约 60 ms（`fps / 16` 帧，至少 2 帧）。
const ADAPTIVE_QP_FAST_WINDOW: std::time::Duration = std::time::Duration::from_millis(60);

/// 内容自适应 QP 策略的开关环境变量名：`0`/`off`/`false` 关闭（回退旧「仅按帧字节
/// vs 预算」逻辑），缺省/空/其他值启用。
const CONTENT_ADAPT_ENV: &str = "RUST_TUNNEL_NVENC_CONTENT_ADAPT";

/// 解析内容自适应开关（缺省/空/非法值一律启用，保证真机默认走新策略）。
fn parse_content_adapt(raw: Option<&str>) -> bool {
    !matches!(
        raw.map(str::trim),
        Some(value)
            if value == "0"
                || value.eq_ignore_ascii_case("off")
                || value.eq_ignore_ascii_case("false")
    )
}

/// 本次进程是否启用 NVENC 内容自适应 QP 策略（见 [`AdaptiveQp`] 类型文档）。
fn content_adapt_enabled() -> bool {
    parse_content_adapt(std::env::var(CONTENT_ADAPT_ENV).ok().as_deref())
}

/// 异步编码开关环境变量：`0`/`off`/`false` 强制同步路径（缺省/空/其他值启用异步）。
const ASYNC_ENV: &str = "RUST_TUNNEL_NVENC_ASYNC";

/// 解析异步编码开关（缺省/空/其他值启用；仅显式 `0`/`off`/`false` 关闭，容忍空白与
/// 大小写）。
fn parse_async_switch(raw: Option<&str>) -> bool {
    !matches!(
        raw.map(str::trim),
        Some(value)
            if value == "0"
                || value.eq_ignore_ascii_case("off")
                || value.eq_ignore_ascii_case("false")
    )
}

/// 本次进程是否希望启用 NVENC 异步编码（仍以驱动能力与事件注册成功为准）。
///
/// **默认开启**（见模块文档「异步编码流水」）：早期曾因「完成事件置位前提前非阻塞
/// lock」导致 4K H.265 在飞帧永久卡死，现已修复（每输出槽独立事件 + 先等事件置位再
/// lock）。异步配合被控端的限时收集预算可在几乎不增延迟的情况下保留吞吐优势，故默认
/// 启用；故障时环境变量 `RUST_TUNNEL_NVENC_ASYNC=0` 可强制回退同步路径。任何初始化失败
/// 仍会粘性回退同步，不返回错误。
fn async_preference() -> bool {
    parse_async_switch(std::env::var(ASYNC_ENV).ok().as_deref())
}

/// 异步流水同时在飞的帧数上限（= 输入槽数 = 输出 bitstream 池大小）。
///
/// 3 帧在飞足以覆盖「提交下一帧时上一帧还在硬件里」的流水重叠，同时把 4K 输入槽
/// 的额外显存控制在可接受范围（每槽约为 `source_width × source_height × 4`）。
pub const ASYNC_MAX_IN_FLIGHT: usize = 3;

/// 尚未被 `collect_*` 取走的总帧数上限（含在飞与已就绪）。
///
/// 防止调用方只 submit 不 collect 时 `Ready` 队列无限涨内存；超过时 `submit_*`
/// 返回 [`WinVideoError::Nvenc`] 而不丢帧。
const ASYNC_MAX_PENDING: usize = 16;

/// `collect_one` 的推荐等待上限；调用方也可传自己的 `Duration`（测试用 ≤5 s）。
pub const DEFAULT_ASYNC_COLLECT_TIMEOUT: Duration = Duration::from_millis(500);

/// 完成事件已置位、但驱动输出尚未可见时的重试步长（短睡眠让出 CPU）。
const ASYNC_WAIT_SLICE: Duration = Duration::from_millis(2);

/// 在飞已满时 `submit_*` 内部自动收集最老一帧的等待上限。
const ASYNC_SUBMIT_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// 重配置（`set_bitrate`/`set_fps`/自适应 QP/同步 API）前排空在飞帧的等待上限。
const ASYNC_RECONFIG_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// `Drop` 时等待在飞帧收尾的上限（超时仍会清理资源并记录 warn）。
const ASYNC_DROP_DRAIN_TIMEOUT: Duration = Duration::from_millis(2000);

/// 首个 `true` 的下标（纯逻辑，队列定位用）。
fn first_true(flags: impl IntoIterator<Item = bool>) -> Option<usize> {
    flags.into_iter().position(|flag| flag)
}

/// 首个 `false` 的下标（纯逻辑，输入槽/bitstream 分配用：`used[i] == true` 表示占用）。
fn first_free(used: impl IntoIterator<Item = bool>) -> Option<usize> {
    used.into_iter().position(|taken| !taken)
}

/// 等待切片的毫秒数：至少 1 ms（`WaitForSingleObject` 的 0 是「只查一次」），
/// 超出 `u32` 的大切片饱和到 `u32::MAX`。
fn wait_slice_ms(slice: Duration) -> u32 {
    // 向上取整：`as_millis()` 向下截断会让 12 ms 截止时间只剩 11 ms（`now + 12ms` 后立刻
    // 求剩余时间必然略小于 12 ms），集合边界上的慢帧因此被提前判超时。向上取整最多多等
    // 不足 1 ms，且不会把 0 变成 0（至少 1 ms）。
    let raw = slice.as_millis();
    let has_sub_ms = !slice.subsec_nanos().is_multiple_of(1_000_000);
    let millis = if raw == 0 {
        1
    } else {
        raw.saturating_add(u128::from(has_sub_ms))
    };
    u32::try_from(millis).unwrap_or(u32::MAX)
}

/// 驱动在 `nvEncLockBitstream(doNotWait=1)` 时表示「输出尚未就绪」的状态码。
fn is_lock_busy(status: sys::NVENCSTATUS) -> bool {
    status == sys::_NVENCSTATUS::NV_ENC_ERR_LOCK_BUSY
        || status == sys::_NVENCSTATUS::NV_ENC_ERR_ENCODER_BUSY
}

/// 把 `Instant` 起点换算成微秒耗时（饱和到 `u64`）。
fn elapsed_us(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// 窗口比值阈值（千分比：`实际字节 / 窗口目标均值预算 × 1000`）。
const RATIO_OVER_PERMILLE: u128 = 1250;
const RATIO_UNDER_PERMILLE: u128 = 500;
const RATIO_VERY_UNDER_PERMILLE: u128 = 250;

/// 平均运动矢量幅度阈值（`|averageMVX| + |averageMVY|`，驱动单位约 1/4 像素）。
///
/// 阈值是启发式的：不高于 [`CONTENT_STATIC_MV_MAX`] 视为「几乎无运动」，不高于
/// [`CONTENT_TEXT_MV_MAX`]（约 1 像素/帧）视为「低运动（打字/页面重绘/小范围滚动）」。
/// 无真机标定条件时宁可保守：拿不准的归到高熵（旧行为），只在明显低运动时收紧。
const CONTENT_STATIC_MV_MAX: u64 = 1;
const CONTENT_TEXT_MV_MAX: u64 = 4;

/// 文本/UI 类别的窗口比值上界（1.5×）：再高说明是整屏剧烈变化，按高熵处理。
const CONTENT_TEXT_RATIO_MAX_PERMILLE: u128 = 1500;

/// 高熵/运动的升 QP 阶梯（沿用旧实现 +3）与欠预算回落阶梯（-4）。
const HIGH_ENTROPY_QP_STEP: u32 = 3;
/// 严重超预算（> 2.5×）时的快速升档：4K 整屏滚动/切换首帧在 QP 20 下可达 5–10× 预算，
/// 每窗 +3 要 0.5 s 以上才收敛，期间链路预算只能连跳帧；按 +6 两三个窗口压回预算内。
const HIGH_ENTROPY_QP_STEP_FAST: u32 = 6;
const RATIO_SEVERE_OVER_PERMILLE: u128 = 2500;
const RECOVER_QP_STEP: u32 = 4;
/// 文本/UI 的升 QP 阶梯（+1/窗）与相对画质地板的收紧上限（base + 12 = 32 @ 默认 20）。
const TEXT_QP_STEP: u32 = 1;
const TEXT_QP_CAP_ABOVE_FLOOR: u32 = 12;

/// 超预算窗口之后，连续多少个**非超预算**窗口才允许重新降 QP/回画质地板。
///
/// 快速切换（最大化/最小化、网页滚动中的静止间隙）时，整屏变化帧之间会夹着 66 ms 的
/// 静止保活帧（极小、远低于预算）。旧实现遇到这种「远欠预算」窗口立刻把 QP 上限打回
/// 地板 20，下一次整屏变化又从 QP 20 编出 0.5–1.2 MB 巨帧，链路预算随即欠账跳帧——
/// 现场 4K60 每 400 ms 切换一次实测只剩 5 fps。要求连续 4 个安静窗口（约 0.6–1 s）
/// 才回落，既能扛住切换间隙，也能在真正静止后不到 1 秒恢复清晰。
/// **真正静止**（逐像素不变、帧极小、无内容切换）走的更短门槛见
/// [`STATIC_QUIET_WINDOWS_TO_RECOVER`]。
const QUIET_WINDOWS_TO_RECOVER: u32 = 4;

/// 超预算**持续**多久之后才允许首次放宽 QP 上限（见 [`AdaptiveQp::over_since`]）。
///
/// 整屏切换（最大化/最小化窗口、切标签、开应用）会连续几帧超出每帧预算，但这是**一次性**
/// 场景切换而非持续运动：旧逻辑第一个超预算窗口就 +6，一次窗口切换动画（约 10–20 帧）就能
/// 把上限推到 46——4K 文本在 QP 30 以上已糊成一团；画面静止后还要约 1 s 才回落、再吐一张
/// 数 MB 的整屏补齐帧，用户看到的就是「最大化/最小化浏览器瞬间整屏糊掉、过一会儿才清晰」。
/// 这里要求超预算连续持续这么久（按**墙钟**计，不受编码跳帧影响）才起步放宽：短促的切换
/// 动画帧仍按画质地板编码；持续运动/视频在 ~0.3 s 后照常按 +6 阶梯收敛到硬上限
/// （`set_peak_bps` 砍码率时直接旁路，不延迟 QoS 降档后的收敛）。
const QP_RAISE_HOLD: std::time::Duration = std::time::Duration::from_millis(300);

/// 真正静止（画面逐像素不变、无内容切换）时回落画质地板所需的连续窗口数。
///
/// 比 [`QUIET_WINDOWS_TO_RECOVER`] 短：后者防的是「切换间隙夹一个 66 ms 保活帧」把 QP 打回
/// 地板导致 QP 46↔20 周期振荡；静止画面不存在这种间隙，早一点回落能把切换后「整屏发虚」的
/// 尾巴从约 1 s 压到约 0.3 s。
const STATIC_QUIET_WINDOWS_TO_RECOVER: u32 = 2;

/// 静止窗口里允许出现的最大单帧字节数（16 KiB）。
///
/// 只按「窗口总字节/预算比值 < 0.25」判静止会把高 QP 下的整屏切换帧也算成静止：
/// 4K 整屏换色在 QP46 下约 20–40 KB，远低于 60 Mbps 档的 350 KB 窗口预算，但它**不是**
/// 静止——若把它计入静止连续窗口，QP 会被打回 20，下次切换又冒出一张 0.5–1 MB 巨帧
/// （4K60 每 400 ms 切换实测 QP 46↔20 周期振荡、e2e 周期尖峰 110+ ms）。静止保活帧
/// （逐像素相同）在 4K 下也只有 1–8 KB，16 KiB 足够把它与任何真实内容变化区分开。
const STATIC_MAX_FRAME_BYTES: usize = 16 * 1024;

/// 静止窗口里允许的平均单帧字节数（4 KiB）。
///
/// 4K 真正逐像素相同的保活帧实测 0.5–3 KB；高 QP 下含一次整屏切换的窗口平均也有
/// 5.7–12.8 KB（切换帧本身仅 5–15 KB，单帧上限拦不住它）。按**窗口均值**≤4 KiB 要求，
/// 才能把「静止」与「高 QP 的小整屏切换」区分开。
const STATIC_MAX_AVG_BYTES: u64 = 4 * 1024;

/// 内容类别（按窗口内的字节/预算比值 + 驱动运动统计区分，见 [`AdaptiveQp`] 文档）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContentClass {
    /// 静止/准静止画面：直接回画质地板上限。
    Static,
    /// 低熵文本/UI：少升 QP、封顶收紧、一欠预算就回地板。
    TextUi,
    /// 高熵/运动画面：沿用旧策略（超预算 +3，硬上限 46）。
    HighEntropy,
}

/// 单帧的驱动侧内容统计（取自 `nvEncLockBitstream` 已返回的字段，不增加驱动调用，
/// 也无需 `nvEncGetEncodeStats` 绑定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameStats {
    /// `|averageMVX| + |averageMVY|`（驱动单位，约 1/4 像素）。
    mv_abs: u64,
}

/// 一帧的编码反馈（窗口统计的输入）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct FrameFeedback {
    /// 本帧码流字节数（不含 4 字节长度前缀）。
    bytes: usize,
    /// 驱动填充的统计；驱动未填（`intra/inter` 宏块计数全零）时为 `None`。
    stats: Option<FrameStats>,
}

/// 由 `NV_ENC_LOCK_BITSTREAM` 的输出字段构造单帧统计。
///
/// `intra_mb`/`inter_mb` 在这里只当「驱动是否真的填了统计」的探针：`lock_params`
/// 每帧复用，若驱动没写这些字段它们保持清零（见 [`NvencEncoder::lock_bitstream_into`]），
/// 返回 `None` 让策略退回纯字节比值（旧逻辑），绝不拿陈旧/零值误判成静止。
fn frame_stats_from_counts(
    intra_mb: u32,
    inter_mb: u32,
    mv_x: i32,
    mv_y: i32,
) -> Option<FrameStats> {
    if intra_mb == 0 && inter_mb == 0 {
        return None;
    }
    Some(FrameStats {
        mv_abs: u64::from(mv_x.unsigned_abs()) + u64::from(mv_y.unsigned_abs()),
    })
}

/// 窗口码率比值（千分比：`实际字节 / 窗口目标均值预算 × 1000`）。
///
/// 返回 `(floor, ceil)` 两个整数近似，**与旧实现的交叉相乘判定在边界上完全等价**：
/// - `<` 判定用 `floor`：`floor < K` ⇔ 真实比值 `< K/1000`；
/// - `>` 判定用 `ceil`：`ceil > K` ⇔ 真实比值 `> K/1000`。
///
/// 全程 `u128` 整数，无浮点、无分配。
fn window_ratio(bytes: u64, frames: u32, fps: u32, avg_bps: u32) -> (u128, u128) {
    let numerator = u128::from(bytes) * 8 * u128::from(fps) * 1000;
    let denominator = u128::from(avg_bps.max(1)) * u128::from(frames.max(1));
    (numerator / denominator, numerator.div_ceil(denominator))
}

/// 一个窗口内的运动统计汇总（纯数据，便于单测分类边界）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct MotionSummary {
    /// 带驱动统计的帧数；0 = 本窗口没有可用统计。
    samples: u32,
    /// Σ(|averageMVX| + |averageMVY|)。
    mv_abs_sum: u64,
}

impl MotionSummary {
    /// 平均运动矢量幅度（无样本时返回 0，调用方应先看 `samples`）。
    fn avg_mv_abs(self) -> u64 {
        self.mv_abs_sum / u64::from(self.samples.max(1))
    }
}

/// 窗口结算时的一次 QP 更新。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct QpUpdate {
    /// 新的 QP 上限。
    qp: u32,
    /// 本窗口的内容分类（日志/排障用；关闭内容自适应时仅作观测）。
    class: ContentClass,
}

/// 把窗口归为三类内容（纯函数）。
///
/// - 比值 < 0.25×：静止（不管有没有统计）；
/// - 无统计（`samples == 0`）：非静止一律高熵 → 与旧逻辑逐位等价；
/// - 欠预算（< 0.5×）且平均运动 ≤ [`CONTENT_STATIC_MV_MAX`]：准静止 → 直接回地板；
/// - 比值 ≤ 1.5× 且平均运动 ≤ [`CONTENT_TEXT_MV_MAX`]：文本/UI；
/// - 其余：高熵。
fn classify_content(ratio: (u128, u128), motion: MotionSummary) -> ContentClass {
    if ratio.0 < RATIO_VERY_UNDER_PERMILLE {
        return ContentClass::Static;
    }
    if motion.samples == 0 {
        return ContentClass::HighEntropy;
    }
    let avg_mv = motion.avg_mv_abs();
    if ratio.0 < RATIO_UNDER_PERMILLE && avg_mv <= CONTENT_STATIC_MV_MAX {
        return ContentClass::Static;
    }
    if ratio.1 <= CONTENT_TEXT_RATIO_MAX_PERMILLE && avg_mv <= CONTENT_TEXT_MV_MAX {
        return ContentClass::TextUi;
    }
    ContentClass::HighEntropy
}

/// 按内容类别给出下一窗口的 QP 上限（纯函数）。
///
/// 不变量：任何分支都不会低于 `base_qp`、不会高于 `hard_cap`；静止/文本在欠预算时
/// 直接回地板；高熵只在超预算（`ceil > 1.25×`）时升 QP。
fn next_qp_for_class(
    class: ContentClass,
    ratio: (u128, u128),
    current_qp: u32,
    base_qp: u32,
    hard_cap: u32,
) -> u32 {
    let hard_cap = hard_cap.max(base_qp);
    let over = ratio.1 > RATIO_OVER_PERMILLE;
    let under = ratio.0 < RATIO_UNDER_PERMILLE;
    let next = match class {
        ContentClass::Static => base_qp,
        ContentClass::TextUi => {
            if under {
                base_qp
            } else if over {
                let cap = base_qp
                    .saturating_add(TEXT_QP_CAP_ABOVE_FLOOR)
                    .min(hard_cap);
                current_qp.saturating_add(TEXT_QP_STEP).min(cap)
            } else {
                current_qp
            }
        }
        ContentClass::HighEntropy => {
            if ratio.0 < RATIO_VERY_UNDER_PERMILLE {
                base_qp
            } else if over {
                let step = if ratio.1 > RATIO_SEVERE_OVER_PERMILLE {
                    HIGH_ENTROPY_QP_STEP_FAST
                } else {
                    HIGH_ENTROPY_QP_STEP
                };
                current_qp.saturating_add(step).min(hard_cap)
            } else if under {
                current_qp.saturating_sub(RECOVER_QP_STEP).max(base_qp)
            } else {
                current_qp
            }
        }
    };
    next.clamp(base_qp, hard_cap)
}

/// 旧策略（仅按字节 vs 预算）：`content_adapt = false` 时使用，与原实现逐位一致。
fn legacy_next_qp(ratio: (u128, u128), current_qp: u32, base_qp: u32, hard_cap: u32) -> u32 {
    let hard_cap = hard_cap.max(base_qp);
    if ratio.1 > RATIO_OVER_PERMILLE {
        let step = if ratio.1 > RATIO_SEVERE_OVER_PERMILLE {
            HIGH_ENTROPY_QP_STEP_FAST
        } else {
            HIGH_ENTROPY_QP_STEP
        };
        current_qp.saturating_add(step).min(hard_cap)
    } else if ratio.0 < RATIO_VERY_UNDER_PERMILLE {
        base_qp
    } else if ratio.0 < RATIO_UNDER_PERMILLE {
        current_qp.saturating_sub(RECOVER_QP_STEP).max(base_qp)
    } else {
        current_qp
    }
}

/// 起步 QP 估计：目标码率相对像素吞吐越低，首帧就应量化得越狠。
///
/// 按 4K60 实测标定：QP 20 高熵 ~37 Mbps，QP 35 ~10 Mbps（约 8 QP 换一倍码率）。
/// 目标 bpp（`峰值码率 / 像素数 / 帧率`）≥ 0.06 时用画质地板 20；更低时按
/// `20 + 8·log2(0.06 / bpp)` 起算（封顶 `hard_cap`）。这样 5–12 Mbps 上行上的首张 4K
/// 整屏帧不会先按 QP 20 编出几百 KB 把链路灌满（5 Mbps 实测首秒队列 2–3 秒），
/// 后续仍由 `on_frame` 按真实出码微调。
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "尺寸/码率/帧率均有界正数，取整后落在 QP 值域内"
)]
fn estimate_initial_qp(
    peak_bps: u32,
    fps: u32,
    width: u32,
    height: u32,
    base_qp: u32,
    hard_cap: u32,
) -> u32 {
    let pixel_frames = f64::from(width) * f64::from(height) * f64::from(fps.max(1));
    if pixel_frames <= 0.0 {
        return base_qp;
    }
    let bpp = f64::from(peak_bps) / pixel_frames;
    if bpp >= 0.06 {
        return base_qp;
    }
    let steps = (0.06 / bpp).log2() * 8.0;
    let qp = base_qp.saturating_add(steps.round() as u32);
    qp.clamp(base_qp, hard_cap.max(base_qp))
}

/// 首帧 IDR 放宽 QP 的像素阈值：超过 1080p（1920×1080）的编码尺寸才放宽。
///
/// 1080p 及以下首个 IDR 约 0.2–0.4 MB，慢速上行几百毫秒就能送完，画质优先不放宽。
/// 2560×1440 / 4K 整屏内容在 `MAX_QP=20`（intra 上限 18）下首个 IDR 可达 5–9 MB：
/// 10 Mbps 上链要 4–7 秒才送出第一帧，期间写阻塞把整条会话卡住（真机 4K60 实测 8.9 MB）。
const STARTUP_RELAX_MIN_PIXELS: u64 = 1920 * 1080;

/// 高档分辨率首帧 IDR 使用的放宽 intra QP 上限（`4K 整屏实测 ≈1.0–1.2 MB`，比
/// QP 18 的 ~8.9 MB 小一个数量级）。只作用于编码器创建后的**第一帧**，随后立刻恢复
/// 常规上限（[`NvencEncoder::restore_startup_intra_if_needed`]），后续帧仍按画质地板编码。
const STARTUP_RELAX_INTRA_QP: u32 = 48;

/// 编码器首个关键帧是否使用放宽的 intra QP 上限（纯函数，返回 `Some(qp)` = 放宽到该值）。
///
/// - 编码像素 ≤ 1080p：`None`（沿用 `base_qp - 2` 的常规 intra 上限）；
/// - 更高分辨率：取 `max(48, base_qp + 2)` 并封顶 51，且必须严格高于常规上限才放宽
///   （`RUST_TUNNEL_MAX_QP` 本身已被调高到 ≥48 时不会倒挂）。
fn startup_relaxed_intra_qp(width: u32, height: u32, base_qp: u32) -> Option<u32> {
    let pixels = u64::from(width) * u64::from(height);
    if pixels <= STARTUP_RELAX_MIN_PIXELS {
        return None;
    }
    let normal = base_qp.saturating_sub(2).max(1);
    let relaxed = STARTUP_RELAX_INTRA_QP
        .max(base_qp.saturating_add(2))
        .min(51);
    (relaxed > normal).then_some(relaxed)
}

/// 慢链路关键帧预算：单张 IDR 允许占用的链路时间（毫秒）。
///
/// 超过它说明当前目标码率撑不起「画质地板」的整幅关键帧（例如 4K 整屏在 QP 18 下
/// 约 2–9 MB，10 Mbps 要 1.6–7 秒才送完）——此时让关键帧放宽 intra QP，由码控按
/// VBV/目标码率量化，宁可首帧糊一点、随后 P 帧用画质地板补齐，也不把链路堵死。
const KEYFRAME_LINK_BUDGET_MS: u64 = 300;

/// 画质地板下 IDR 的码率密度估计（bit/像素），与 `VBV_BITS_PER_PIXEL` 同口径。
const KEYFRAME_ESTIMATE_BITS_PER_PIXEL: u64 = 2;

/// 当前目标码率是否撑不起画质地板的关键帧（纯函数）。
///
/// 预算位 = `bitrate_bps × 300 ms`；画质地板 IDR 的估计位数 = `宽 × 高 × 2 bit/px`。
/// 4K（3840×2160）：预算 < 16.6 Mbit 即码率 < ~55 Mbps 时放宽（10/20/40 Mbps 均放宽，
/// 60 Mbps 档不放宽）；1080p 的整帧估计为 4.15 Mbit，≥ ~14 Mbps 不放宽。
fn slow_link_wants_relaxed_idr(bitrate_bps: u32, width: u32, height: u32) -> bool {
    let budget_bits = u64::from(bitrate_bps) * KEYFRAME_LINK_BUDGET_MS / 1000;
    let expected_bits = u64::from(width) * u64::from(height) * KEYFRAME_ESTIMATE_BITS_PER_PIXEL;
    budget_bits < expected_bits
}

/// `AdaptiveQp` 的当前时刻：生产＝真实单调时钟；单测＝线程局部假时钟（每次取时刻推进
/// 100 ms），让 60 ms 快窗 / 300 ms 持续门槛的判定可确定演算，不受机器快慢影响。
///
/// 只用于「超预算持续多久」这一个判断；窗口自身的时长（`window_started.elapsed()`）仍走
/// 真实时钟，单测里照旧由帧数先到关窗。
fn adaptive_clock_now() -> std::time::Instant {
    #[cfg(test)]
    {
        use std::cell::RefCell;
        thread_local! {
            static ADAPTIVE_TEST_CLOCK: RefCell<std::time::Instant> =
                RefCell::new(std::time::Instant::now());
        }
        ADAPTIVE_TEST_CLOCK.with(|clock| {
            let mut at = clock.borrow_mut();
            *at += std::time::Duration::from_millis(100);
            *at
        })
    }
    #[cfg(not(test))]
    {
        std::time::Instant::now()
    }
}

impl AdaptiveQp {
    fn new(peak_bps: u32, fps: u32, base_qp: u32, hard_cap: u32, initial_qp: u32) -> Self {
        let hard_cap = hard_cap.max(base_qp);
        Self {
            base_qp,
            hard_cap,
            current_qp: initial_qp.clamp(base_qp, hard_cap),
            peak_bps: peak_bps.max(1),
            fps: fps.max(1),
            window: 0,
            bytes: 0,
            content_adapt: true,
            motion: MotionSummary::default(),
            window_started: std::time::Instant::now(),
            hot: true,
            over_since: None,
            qp_raise_hold_bypass: false,
            quiet_windows: 0,
            static_streak: 0,
            max_frame_bytes: 0,
        }
    }

    /// 关闭/启用内容自适应（`false` = 旧「仅按字节 vs 预算」逻辑，逐位一致）。
    fn with_content_adapt(mut self, enabled: bool) -> Self {
        self.content_adapt = enabled;
        self
    }

    fn window_frames(&self) -> u32 {
        if self.hot {
            (self.fps / 16).max(2)
        } else {
            (self.fps / 4).max(1)
        }
    }

    fn window_duration(&self) -> std::time::Duration {
        if self.hot {
            ADAPTIVE_QP_FAST_WINDOW
        } else {
            ADAPTIVE_QP_WINDOW
        }
    }

    /// 当前生效的 QP 上限（仅单测断言用）。
    #[cfg(test)]
    fn current_qp(&self) -> u32 {
        self.current_qp
    }

    fn reset_window(&mut self) {
        self.window = 0;
        self.bytes = 0;
        self.max_frame_bytes = 0;
        self.motion = MotionSummary::default();
        self.window_started = std::time::Instant::now();
    }

    fn set_peak_bps(&mut self, peak_bps: u32) {
        let decreased = peak_bps.max(1) < self.peak_bps;
        self.peak_bps = peak_bps.max(1);
        if decreased {
            // QoS 砍码率后要立刻快收敛，不等 250 ms 窗口；也不受放宽前的持续门槛约束
            // （链路已经被砍，多等 300 ms 只会继续堆大帧）。
            self.hot = true;
            self.qp_raise_hold_bypass = true;
        }
        self.reset_window();
    }

    fn set_fps(&mut self, fps: u32) {
        self.fps = fps.max(1);
        self.reset_window();
    }

    /// 记一帧实际编码字节数（无驱动统计，单测/旧路径用）；窗口满时返回新 QP 上限。
    #[cfg(test)]
    fn on_frame(&mut self, bytes: usize) -> Option<u32> {
        self.on_frame_feedback(FrameFeedback { bytes, stats: None })
            .map(|update| update.qp)
    }

    /// 记一帧编码反馈（字节数 + 可选驱动统计，零分配）；窗口满时返回需要应用的
    /// QP 上限（`None` = 不调整）。
    fn on_frame_feedback(&mut self, feedback: FrameFeedback) -> Option<QpUpdate> {
        let now = adaptive_clock_now();
        self.window = self.window.saturating_add(1);
        self.bytes = self
            .bytes
            .saturating_add(u64::try_from(feedback.bytes).unwrap_or(u64::MAX));
        self.max_frame_bytes = self.max_frame_bytes.max(feedback.bytes);
        if let Some(stats) = feedback.stats {
            self.motion.samples = self.motion.samples.saturating_add(1);
            self.motion.mv_abs_sum = self.motion.mv_abs_sum.saturating_add(stats.mv_abs);
        }
        let window_full = self.window >= self.window_frames()
            || self.window_started.elapsed() >= self.window_duration();
        if !window_full {
            return None;
        }
        // 窗口预算（字节）= 均值码率 / 8 / fps × 帧数 = vbr_average(peak) × n / (8 × fps)。
        // 比值全程 u128 整数化，边界与旧的交叉相乘判定完全等价。
        let ratio = window_ratio(
            self.bytes,
            self.window,
            self.fps,
            vbr_average(self.peak_bps),
        );
        let over = ratio.1 > RATIO_OVER_PERMILLE;
        let motion = self.motion;
        let class = classify_content(ratio, motion);
        tracing::debug!(
            bytes = self.bytes,
            frames = self.window,
            ratio = ratio.0,
            class = ?class,
            avg_mv = motion.avg_mv_abs(),
            samples = motion.samples,
            qp = self.current_qp,
            over,
            quiet = self.quiet_windows,
            "NVENC 自适应 QP 窗口结算"
        );
        let mut candidate = if self.content_adapt {
            next_qp_for_class(class, ratio, self.current_qp, self.base_qp, self.hard_cap)
        } else {
            legacy_next_qp(ratio, self.current_qp, self.base_qp, self.hard_cap)
        };
        if over {
            let since = *self.over_since.get_or_insert_with(adaptive_clock_now);
            // 放宽前的「持续超预算」门槛（[`QP_RAISE_HOLD`]）：一次性整屏切换不跟着把 QP
            // 拉满；上限一旦已经离开画质地板就不再拦（回落/再升都按既有阶梯走）。
            let hold_ok =
                self.qp_raise_hold_bypass || now.saturating_duration_since(since) >= QP_RAISE_HOLD;
            if !hold_ok && candidate > self.current_qp && self.current_qp <= self.base_qp {
                candidate = self.current_qp;
            }
        } else {
            self.over_since = None;
            self.qp_raise_hold_bypass = false;
        }
        // 超预算后的安静窗口只计数、不让 QP 立刻回落：快速切换/滚动间隙里的保活帧不能把
        // QP 上限推回画质地板（否则下一次整屏变化又出巨帧，见 [`QUIET_WINDOWS_TO_RECOVER`]）。
        let next = if over {
            self.quiet_windows = 0;
            self.static_streak = 0;
            candidate
        } else {
            self.quiet_windows = self.quiet_windows.saturating_add(1);
            // 「静止」必须同时满足：字节足够小（类为 Static）且窗口内**没有任何一帧**超过
            // 16 KiB——排除高 QP 下同样很小但内容其实整屏切换的帧。
            let avg_bytes = self.bytes / u64::from(self.window.max(1));
            let really_static = class == ContentClass::Static
                && self.max_frame_bytes <= STATIC_MAX_FRAME_BYTES
                && avg_bytes <= STATIC_MAX_AVG_BYTES;
            if really_static {
                self.static_streak = self.static_streak.saturating_add(1);
            } else {
                self.static_streak = 0;
            }
            // 「直接回画质地板」只给真正连续静止的画面：只要中间夹着一个非静止窗口
            // （整屏切换帧/滚动帧——即便它在高 QP 下字节低于预算），就只允许按常规
            // 恢复阶梯（-4）慢慢降，避免 QP 在高位与地板之间来回振荡。
            // 真正静止（逐像素不变）时用更短的窗口数门槛（[`STATIC_QUIET_WINDOWS_TO_RECOVER`]）：
            // 切换动画一停就把上限收回地板，不让模糊参考帧多留半秒。
            let recover_allowed =
                !self.content_adapt || class != ContentClass::Static || really_static;
            let streak_ok = if really_static {
                self.static_streak >= STATIC_QUIET_WINDOWS_TO_RECOVER
            } else {
                self.quiet_windows >= QUIET_WINDOWS_TO_RECOVER
            };
            if recover_allowed && streak_ok {
                candidate
            } else {
                self.current_qp
            }
        };
        self.reset_window();
        self.hot = over;
        if next == self.current_qp {
            None
        } else {
            self.current_qp = next;
            Some(QpUpdate { qp: next, class })
        }
    }
}

/// 峰值受限 VBR 的均值码率（峰值的 70%，与 MFT 路径保持一致）。
fn vbr_average(peak_bps: u32) -> u32 {
    (peak_bps.saturating_mul(70) / 100).max(1)
}

/// 把一帧码流写成「4 字节大端长度前缀 + Annex B」写入 `dst`：先 `clear()`、复用容量。
///
/// 抽成纯函数是为了单测「缓冲复用 / 长度前缀 / 长度校验 / 错误语义」这些不依赖 GPU 的
/// 机械不变量。逐帧只剩一次从驱动锁定缓冲到 `dst` 的拷贝——解锁后该内存即失效，
/// 这次拷贝不可避免；但分配只发生在 `dst` 首次增长时（或容量不足时翻倍）。
fn write_packet(dst: &mut Vec<u8>, size: u32, payload: &[u8]) -> Result<(), WinVideoError> {
    if size == 0 {
        return Err(WinVideoError::Nvenc("NVENC 返回空码流".to_owned()));
    }
    let len = usize::try_from(size)
        .map_err(|_| WinVideoError::Nvenc("码流长度无法转为 usize".to_owned()))?;
    if payload.len() != len {
        return Err(WinVideoError::Nvenc(format!(
            "码流长度不一致：size={size}，实际 {} 字节",
            payload.len()
        )));
    }
    dst.clear();
    dst.reserve(4 + len);
    dst.extend_from_slice(&size.to_be_bytes());
    dst.extend_from_slice(payload);
    Ok(())
}

fn create_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: InputFormat,
) -> Result<ID3D11Texture2D, WinVideoError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format.dxgi_format(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        // 与 NVIDIA 示例一致：输入纹理作为 render target 创建（仅表示用途，
        // 我们不真的渲染）。`UpdateSubresource` 对 DEFAULT 纹理有效。
        BindFlags: u32::try_from(D3D11_BIND_RENDER_TARGET.0).unwrap_or_default(),
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: `desc` 与输出槽都在本栈帧内有效；设备由调用方持有且存活。
    unsafe {
        device.CreateTexture2D(
            &raw const desc,
            None::<*const D3D11_SUBRESOURCE_DATA>,
            Some(&raw mut texture),
        )
    }?;
    texture.ok_or_else(|| WinVideoError::Nvenc("D3D11 返回空输入纹理".to_owned()))
}

fn register_input(
    session: &NvencSession<'_>,
    texture: &ID3D11Texture2D,
    width: u32,
    height: u32,
    format: InputFormat,
) -> Result<sys::NV_ENC_REGISTERED_PTR, WinVideoError> {
    let register = session
        .api()
        .fns
        .nvEncRegisterResource
        .ok_or_else(|| WinVideoError::Nvenc("驱动未导出 nvEncRegisterResource".to_owned()))?;

    // SAFETY: POD；`texture` 在会话与注册资源存续期间一直存活（由本结构体持有）。
    let mut params: sys::NV_ENC_REGISTER_RESOURCE = unsafe { std::mem::zeroed() };
    params.version = sys::NV_ENC_REGISTER_RESOURCE_VER;
    params.resourceType = sys::_NV_ENC_INPUT_RESOURCE_TYPE::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
    params.width = width;
    params.height = height;
    params.pitch = 0;
    params.subResourceIndex = 0;
    params.resourceToRegister = texture.as_raw();
    params.bufferFormat = format.buffer_format();
    params.bufferUsage = sys::_NV_ENC_BUFFER_USAGE::NV_ENC_INPUT_IMAGE;

    // SAFETY: 会话句柄有效；params 指向本栈帧，D3D11 纹理指针由 `texture` 持有。
    let status = unsafe { register(session.handle(), &raw mut params) };
    check(status, "nvEncRegisterResource")?;
    if params.registeredResource.is_null() {
        return Err(WinVideoError::Nvenc(
            "nvEncRegisterResource 返回空注册句柄".to_owned(),
        ));
    }
    Ok(params.registeredResource)
}

fn map_input(
    session: &NvencSession<'_>,
    registered: sys::NV_ENC_REGISTERED_PTR,
) -> Result<(sys::NV_ENC_INPUT_PTR, sys::NV_ENC_BUFFER_FORMAT), WinVideoError> {
    let map = session
        .api()
        .fns
        .nvEncMapInputResource
        .ok_or_else(|| WinVideoError::Nvenc("驱动未导出 nvEncMapInputResource".to_owned()))?;

    // SAFETY: POD；registered 由 nvEncRegisterResource 产生且尚未注销。
    let mut params: sys::NV_ENC_MAP_INPUT_RESOURCE = unsafe { std::mem::zeroed() };
    params.version = sys::NV_ENC_MAP_INPUT_RESOURCE_VER;
    params.registeredResource = registered;

    // SAFETY: 会话句柄有效；params 指向本栈帧。
    let status = unsafe { map(session.handle(), &raw mut params) };
    check(status, "nvEncMapInputResource")?;
    if params.mappedResource.is_null() {
        return Err(WinVideoError::Nvenc(
            "nvEncMapInputResource 返回空映射句柄".to_owned(),
        ));
    }
    Ok((params.mappedResource, params.mappedBufferFmt))
}

fn create_bitstream(session: &NvencSession<'_>) -> Result<sys::NV_ENC_OUTPUT_PTR, WinVideoError> {
    let create = session
        .api()
        .fns
        .nvEncCreateBitstreamBuffer
        .ok_or_else(|| WinVideoError::Nvenc("驱动未导出 nvEncCreateBitstreamBuffer".to_owned()))?;

    // SAFETY: POD；输出句柄写入本栈帧。
    let mut params: sys::NV_ENC_CREATE_BITSTREAM_BUFFER = unsafe { std::mem::zeroed() };
    params.version = sys::NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
    params.size = 0;
    params.memoryHeap = sys::_NV_ENC_MEMORY_HEAP::NV_ENC_MEMORY_HEAP_AUTOSELECT;

    // SAFETY: 会话句柄有效；params 指向本栈帧。
    let status = unsafe { create(session.handle(), &raw mut params) };
    check(status, "nvEncCreateBitstreamBuffer")?;
    if params.bitstreamBuffer.is_null() {
        return Err(WinVideoError::Nvenc(
            "nvEncCreateBitstreamBuffer 返回空 bitstream".to_owned(),
        ));
    }
    Ok(params.bitstreamBuffer)
}

fn destroy_bitstream_raw(api: &NvencApi, handle: *mut c_void, bitstream: sys::NV_ENC_OUTPUT_PTR) {
    if bitstream.is_null() {
        return;
    }
    if let Some(destroy) = api.fns.nvEncDestroyBitstreamBuffer {
        // SAFETY: bitstream 由本模块创建且只销毁一次；会话仍存活。
        unsafe { destroy(handle, bitstream) };
    }
}

fn destroy_bitstream(session: &NvencSession<'_>, bitstream: sys::NV_ENC_OUTPUT_PTR) {
    destroy_bitstream_raw(session.api(), session.handle(), bitstream);
}

fn unmap_input_raw(api: &NvencApi, handle: *mut c_void, mapped: sys::NV_ENC_INPUT_PTR) {
    if mapped.is_null() {
        return;
    }
    if let Some(unmap) = api.fns.nvEncUnmapInputResource {
        // SAFETY: mapped 由本模块映射且只注销一次；会话仍存活。
        unsafe { unmap(handle, mapped) };
    }
}

fn unmap_input(session: &NvencSession<'_>, mapped: sys::NV_ENC_INPUT_PTR) {
    unmap_input_raw(session.api(), session.handle(), mapped);
}

fn unregister_input_raw(
    api: &NvencApi,
    handle: *mut c_void,
    registered: sys::NV_ENC_REGISTERED_PTR,
) {
    if registered.is_null() {
        return;
    }
    if let Some(unregister) = api.fns.nvEncUnregisterResource {
        // SAFETY: registered 由本模块注册且只注销一次；会话仍存活。
        unsafe { unregister(handle, registered) };
    }
}

fn unregister_input(session: &NvencSession<'_>, registered: sys::NV_ENC_REGISTERED_PTR) {
    unregister_input_raw(session.api(), session.handle(), registered);
}

/// 有界 LRU 表：容量满时淘汰最久未使用项。
///
/// 专给直通输入注册缓存用。抽成泛型是为了让「命中后变最近使用」「容量淘汰时
/// 返回旧值」这两条顺序不变量能**脱离 GPU 单测**——真机路径无法在本机跑，
/// 而淘汰顺序错了会导致注销一个仍在被映射的注册，或者泄漏注册。
struct LruCache<T> {
    /// 最近使用的在前，最久未使用的在尾。
    entries: Vec<(usize, T)>,
    /// 容量上限（至少 1）。
    capacity: usize,
}

impl<T> LruCache<T> {
    fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            entries: Vec::with_capacity(capacity),
            capacity,
        }
    }

    /// 取值并把它标记为最近使用。
    fn get_mut(&mut self, key: usize) -> Option<&mut T> {
        let index = self
            .entries
            .iter()
            .position(|(candidate, _)| *candidate == key)?;
        let entry = self.entries.remove(index);
        self.entries.insert(0, entry);
        self.entries.first_mut().map(|(_, value)| value)
    }

    /// 插入并标记为最近使用；返回被替换或淘汰的旧值（调用方负责注销）。
    fn insert(&mut self, key: usize, value: T) -> Option<T> {
        let existing = self
            .entries
            .iter()
            .position(|(candidate, _)| *candidate == key);
        let replaced = existing.map(|index| self.entries.remove(index).1);
        self.entries.insert(0, (key, value));
        if replaced.is_some() {
            return replaced;
        }
        if self.entries.len() > self.capacity {
            return self.entries.pop().map(|(_, value)| value);
        }
        None
    }

    /// 删除 `key` 并返回其值。
    fn remove(&mut self, key: usize) -> Option<T> {
        let index = self
            .entries
            .iter()
            .position(|(candidate, _)| *candidate == key)?;
        Some(self.entries.remove(index).1)
    }

    /// 取走全部值（用于 `Drop` 里统一注销）。
    fn drain(&mut self) -> Vec<T> {
        self.entries.drain(..).map(|(_, value)| value).collect()
    }
}

/// 直通缓存的容量：采集纹理池为 4 张，留一倍余量给池重建（改分辨率时新旧池会
/// 短暂并存）与探针自建的临时纹理。
const DIRECT_INPUT_CAPACITY: usize = 8;

/// 直通输入纹理的注册缓存：纹理对象地址 → 注册句柄。
///
/// **必须同时持有纹理引用**：注册期间驱动保存的是裸资源指针，若纹理先被释放、
/// 之后的新对象恰好拿到同一地址，缓存就会把过期句柄发给一张完全不同的纹理。
/// 持引用既稳定了地址，也保证资源在注销前不会被释放。
struct DirectInputCache {
    entries: LruCache<(ID3D11Texture2D, sys::NV_ENC_REGISTERED_PTR)>,
}

impl DirectInputCache {
    fn new() -> Self {
        Self {
            entries: LruCache::new(DIRECT_INPUT_CAPACITY),
        }
    }

    /// 缓存键：纹理对象地址（同一 `ID3D11Texture2D` 在生命周期内不变）。
    fn key(texture: &ID3D11Texture2D) -> usize {
        texture.as_raw() as usize
    }

    /// 取已注册句柄（命中会刷新最近使用顺序）。
    fn get(&mut self, key: usize) -> Option<sys::NV_ENC_REGISTERED_PTR> {
        self.entries.get_mut(key).map(|(_, registered)| *registered)
    }

    /// 登记一条新注册；返回需要由调用方**先注销**的旧句柄（同键替换或淘汰）。
    fn insert(
        &mut self,
        key: usize,
        texture: ID3D11Texture2D,
        registered: sys::NV_ENC_REGISTERED_PTR,
    ) -> Option<sys::NV_ENC_REGISTERED_PTR> {
        self.entries
            .insert(key, (texture, registered))
            .map(|(_, old)| old)
    }

    /// 移除并返回 `key` 的注册句柄（映射失败时用它清掉坏项）。
    fn remove(&mut self, key: usize) -> Option<sys::NV_ENC_REGISTERED_PTR> {
        self.entries.remove(key).map(|(_, registered)| registered)
    }

    /// 取走 `key` 的（纹理引用, 注册句柄）——异步纹理直通在飞期间由在飞帧独占持有，
    /// 避免注册缓存淘汰/注销仍被驱动读取的资源；`collect` 后再 [`Self::insert`] 归还。
    fn take(&mut self, key: usize) -> Option<(ID3D11Texture2D, sys::NV_ENC_REGISTERED_PTR)> {
        self.entries.remove(key)
    }

    /// 取走全部（纹理引用, 注册句柄），供 `Drop` 统一注销。
    fn drain(&mut self) -> Vec<(ID3D11Texture2D, sys::NV_ENC_REGISTERED_PTR)> {
        self.entries.drain()
    }
}

/// 异步 CPU 像素输入的独立槽位：自有纹理 + 注册句柄 + 映射句柄。
///
/// 一张纹理同时只服务一帧在飞帧（`PendingInput::Slot` 引用），在 `collect` 锁出该帧
/// 之前不会被 `UpdateSubresource` 改写——驱动异步读取期间输入保持不变。
struct AsyncInputSlot {
    texture: ID3D11Texture2D,
    registered: sys::NV_ENC_REGISTERED_PTR,
    mapped: sys::NV_ENC_INPUT_PTR,
    mapped_format: sys::NV_ENC_BUFFER_FORMAT,
}

/// 异步流水资源：完成事件池（每个输出 bitstream 一个）、CPU 输入槽池、输出 bitstream 池。
///
/// 由 [`NvencEncoder`] 独占持有；`Drop`（或初始化失败回滚）时按「注销完成事件 →
/// 关事件句柄 → 销毁 bitstream 池 → 解映射/注销输入槽」清理。**必须先于会话销毁**
/// （`NvencEncoder::drop` 显式调用 `shutdown`，之后 `NvencSession` 才销毁编码器句柄）。
struct AsyncResources<'a> {
    api: &'a NvencApi,
    session_handle: *mut c_void,
    /// 完成事件池：与输出 bitstream / 输入槽一一对应。NVENC 编程指南要求「事件句柄数 =
    /// 输出缓冲数，每个输出缓冲各配一个事件」；所有在飞帧共用一个事件时，驱动会丢完成
    /// 通知（真机实测 4K H.265 大帧下帧永久停在 LOCK_BUSY）。
    ///
    /// 手动重置事件：提交前由 [`NvencEncoder::submit_hardware`] 复位，驱动完成该帧后置位；
    /// 收集侧只用非消费的 `WaitForSingleObject(0)` 查询 / 等置位，不主动 ResetEvent。
    events: Vec<HANDLE>,
    /// 已成功向驱动注册的事件数（逐个 `nvEncRegisterAsyncEvent`）。
    events_registered: usize,
    slots: Vec<AsyncInputSlot>,
    bitstreams: Vec<sys::NV_ENC_OUTPUT_PTR>,
}

impl<'a> AsyncResources<'a> {
    /// 创建事件并注册到 NVENC，再建好输入槽与输出 bitstream 池。
    ///
    /// 任一步失败时返回错误，已创建的资源由本结构体的 `Drop` 回滚清理。
    fn create(
        api: &'a NvencApi,
        session: &NvencSession<'_>,
        device: &ID3D11Device,
        config: EncoderConfig,
    ) -> Result<Self, WinVideoError> {
        let mut res = Self {
            api,
            session_handle: session.handle(),
            events: Vec::with_capacity(ASYNC_MAX_IN_FLIGHT),
            events_registered: 0,
            slots: Vec::with_capacity(ASYNC_MAX_IN_FLIGHT),
            bitstreams: Vec::with_capacity(ASYNC_MAX_IN_FLIGHT),
        };

        // 1. Win32 手动重置事件池 + 逐个注册到 NVENC（`NV_ENC_EVENT_PARAMS.completionEvent`
        //    = Win32 HANDLE）。驱动在对应输出完成时置位；失败时 `res` 的 `Drop` 回滚已注册项。
        let register = api
            .fns
            .nvEncRegisterAsyncEvent
            .ok_or_else(|| WinVideoError::Nvenc("驱动未导出 nvEncRegisterAsyncEvent".to_owned()))?;
        for _ in 0..ASYNC_MAX_IN_FLIGHT {
            let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                .map_err(|err| WinVideoError::Nvenc(format!("CreateEventW 失败: {err}")))?;
            res.events.push(event);
            // SAFETY: POD；`completionEvent` 是刚创建且存活的 Win32 事件句柄。
            let mut params: sys::NV_ENC_EVENT_PARAMS = unsafe { std::mem::zeroed() };
            params.version = sys::NV_ENC_EVENT_PARAMS_VER;
            params.completionEvent = event.0;
            // SAFETY: 会话句柄有效；params 指向本栈帧。
            let status = unsafe { register(session.handle(), &raw mut params) };
            if !status_ok(status) {
                return Err(status_err("nvEncRegisterAsyncEvent", status));
            }
            res.events_registered += 1;
        }

        // 3. CPU 输入槽：每槽独立纹理 + 注册 + 映射（映射句柄在整个会话期保持有效）。
        for _ in 0..ASYNC_MAX_IN_FLIGHT {
            let texture = create_texture(
                device,
                config.source_width,
                config.source_height,
                config.input_format,
            )?;
            let registered = register_input(
                session,
                &texture,
                config.source_width,
                config.source_height,
                config.input_format,
            )?;
            let (mapped, mapped_format) = match map_input(session, registered) {
                Ok(pair) => pair,
                Err(err) => {
                    unregister_input(session, registered);
                    return Err(err);
                }
            };
            res.slots.push(AsyncInputSlot {
                texture,
                registered,
                mapped,
                mapped_format,
            });
        }

        // 4. 输出 bitstream 池：同一 bitstream 不能给两帧并发在飞帧复用。
        for _ in 0..ASYNC_MAX_IN_FLIGHT {
            let bitstream = create_bitstream(session)?;
            res.bitstreams.push(bitstream);
        }
        Ok(res)
    }

    /// 注销事件、关闭句柄、销毁 bitstream 池、解映射/注销输入槽（幂等）。
    fn shutdown(&mut self) {
        if self.events_registered > 0 {
            if let Some(unregister) = self.api.fns.nvEncUnregisterAsyncEvent {
                for event in self.events.iter().take(self.events_registered) {
                    let mut params: sys::NV_ENC_EVENT_PARAMS = unsafe { std::mem::zeroed() };
                    params.version = sys::NV_ENC_EVENT_PARAMS_VER;
                    params.completionEvent = event.0;
                    // SAFETY: 事件仍有效且已注册；会话在本对象之后才销毁。
                    unsafe { unregister(self.session_handle, &raw mut params) };
                }
            }
            self.events_registered = 0;
        }
        for event in self.events.drain(..) {
            if !event.0.is_null() {
                // SAFETY: 事件句柄由本对象独占创建，且只在这里关闭一次。
                let _ = unsafe { CloseHandle(event) };
            }
        }
        for bitstream in self.bitstreams.drain(..) {
            destroy_bitstream_raw(self.api, self.session_handle, bitstream);
        }
        for slot in self.slots.drain(..) {
            unmap_input_raw(self.api, self.session_handle, slot.mapped);
            unregister_input_raw(self.api, self.session_handle, slot.registered);
            // slot.texture 在注销之后才释放（随 slot 析构）。
        }
    }
}

impl Drop for AsyncResources<'_> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 一帧在飞异步编码占用的输入资源。
enum PendingInput {
    /// CPU 像素输入槽下标（该帧 collect 前槽位不会被复用/改写）。
    Slot(usize),
    /// GPU 纹理直通：注册从 `direct` 缓存借出，collect 锁出后才解映射并归还缓存。
    Direct {
        texture: ID3D11Texture2D,
        registered: sys::NV_ENC_REGISTERED_PTR,
        mapped: sys::NV_ENC_INPUT_PTR,
    },
}

/// 已提交、尚未被 `collect_*` 取走的帧。
enum PendingFrame {
    /// 已完成编码、只等取出的包（同步回退 / 重配置前排空 / 满队自动收集）。
    Ready {
        seq: u64,
        data: Vec<u8>,
        keyframe: bool,
    },
    /// 已提交给硬件、输出尚未锁出的在飞帧（仍占用输入槽或纹理注册 + bitstream）。
    InFlight {
        seq: u64,
        bitstream_idx: usize,
        input: PendingInput,
    },
}

/// 从驱动锁出的一帧在飞结果（尚未判定 QP / 返回给调用方）。
struct CollectedFrame {
    seq: u64,
    keyframe: bool,
    feedback: FrameFeedback,
}

/// 从驱动取指定标准的 preset 默认配置，再覆盖成本模块要求的固定参数。
fn build_encode_config(
    session: &NvencSession<'_>,
    kind: CodecKind,
    four_four_four: bool,
    bitrate_bps: u32,
    fps: u32,
    width: u32,
    height: u32,
) -> Result<(sys::NV_ENC_CONFIG, bool), WinVideoError> {
    let get_preset = session
        .api()
        .fns
        .nvEncGetEncodePresetConfigEx
        .ok_or_else(|| {
            WinVideoError::Nvenc("驱动未导出 nvEncGetEncodePresetConfigEx".to_owned())
        })?;

    // 不能在 Rust 里直接 `zeroed::<NV_ENC_PRESET_CONFIG>()`：其内嵌
    // `NV_ENC_CONFIG.frameFieldMode` 是 `NV_ENC_PARAMS_FRAME_FIELD_MODE`，该枚举
    // 从 1 开始，0 不是合法判别值（`mem::zeroed` 会做有效性检查并 panic）。
    // 做法：在 `MaybeUninit` 里清零，先用裸指针把该字段写成合法值，再
    // `assume_init`——此时所有字节已初始化、所有枚举都是合法值。
    let mut preset = MaybeUninit::<sys::NV_ENC_PRESET_CONFIG>::zeroed();
    let preset_ptr = preset.as_mut_ptr();
    // SAFETY: 只通过裸指针写字段，不读取尚未完成初始化的值。
    unsafe {
        (*preset_ptr).presetCfg.frameFieldMode =
            sys::_NV_ENC_PARAMS_FRAME_FIELD_MODE::NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME;
    }
    // SAFETY: 见上：零值覆盖了全部字节，唯一的非法枚举字段已修正。
    let mut preset = unsafe { preset.assume_init() };
    preset.version = sys::NV_ENC_PRESET_CONFIG_VER;
    preset.presetCfg.version = sys::NV_ENC_CONFIG_VER;

    // SAFETY: 会话句柄有效；preset 指向本栈帧，调用期间不会被移动。
    // **LOW_LATENCY 而不是 ULTRA_LOW_LATENCY**：后者为了省下最后一点延迟会关掉 RDO 与
    // 自适应量化，桌面文本（高频细节）最先被量化掉。LOW_LATENCY 仍是零 B 帧、无 lookahead
    // 的实时路径，编码耗时差别在毫秒级，画质差距却肉眼可见。
    let status = unsafe {
        get_preset(
            session.handle(),
            codec_guid(kind),
            sys::NV_ENC_PRESET_P4_GUID,
            sys::NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_LOW_LATENCY,
            &raw mut preset,
        )
    };
    check(status, "nvEncGetEncodePresetConfigEx")?;

    let mut config = preset.presetCfg;
    config.version = sys::NV_ENC_CONFIG_VER;
    config.profileGUID = match (kind, four_four_four) {
        (CodecKind::H264, false) => sys::NV_ENC_H264_PROFILE_HIGH_GUID,
        (CodecKind::H264, true) => sys::NV_ENC_H264_PROFILE_HIGH_444_GUID,
        (CodecKind::H265, false) => sys::NV_ENC_HEVC_PROFILE_MAIN_GUID,
        (CodecKind::H265, true) => sys::NV_ENC_HEVC_PROFILE_FREXT_GUID,
    };
    // 无限 GOP：只有显式 FORCEIDR 才产生关键帧。
    config.gopLength = sys::NVENC_INFINITE_GOPLENGTH;
    // 1 = 只有 P 帧（无 B 帧）。
    config.frameIntervalP = 1;
    // 峰值受限 VBR：`averageBitRate` 是均值、`maxBitRate` 是峰值。远程桌面大部分时间
    // 是静止/低变化画面，CBR 会把码率灌满目标值（白白占用上行）；VBR 让简单画面只花
    // 需要的码率，复杂画面仍可打到峰值。取值与 MFT 路径的 `VBR_MEAN_PERCENT` 一致。
    config.rcParams.rateControlMode = sys::_NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_VBR;
    config.rcParams.averageBitRate = vbr_average(bitrate_bps);
    config.rcParams.maxBitRate = bitrate_bps;
    config.rcParams.vbvBufferSize = vbv_size(bitrate_bps, fps, width, height);
    config.rcParams.vbvInitialDelay = config.rcParams.vbvBufferSize;
    // **两遍编码（四分之一分辨率）**：第一遍在低分辨率上预分析场景复杂度，第二遍据此
    // 分配比特。桌面文本的比特分配极不均匀（大片纯色 + 少量高频笔画），单遍 VBR 会把
    // 笔画一起量化掉。四分之一分辨率是延迟/画质的最佳折衷（增益接近全分辨率两遍，
    // 开销小一个量级）。
    //
    // **按像素吞吐预算开关**（见 `crate::multipass_by_budget`）：两遍会显著抬高 NVENC
    // 的 Video Encode 引擎占用。1080p30 等效吞吐以内默认开启保持画质；更高吞吐（1080p60
    // 高清档、2K60、4K 各档）默认关掉换回一半左右的编码占用——高帧率/高分辨率下编码
    // 时间本来就紧张（旧注释：4K120 两遍单帧 p95 10.8–12.2 ms，单遍 7.6 ms 才落回预算）。
    // `RUST_TUNNEL_NVENC_MULTIPASS=1|0` 可强制开/关覆盖。
    config.rcParams.multiPass = if crate::nvenc_multipass_enabled(fps, width, height) {
        sys::_NV_ENC_MULTI_PASS::NV_ENC_TWO_PASS_QUARTER_RESOLUTION
    } else {
        sys::_NV_ENC_MULTI_PASS::NV_ENC_MULTI_PASS_DISABLED
    };
    // **空间自适应量化**：把比特从平坦背景挪到文字/控件边缘。旧实现完全依赖预设，
    // 而 LOW_LATENCY 预设默认不开 AQ——这正是「同码率下字发糊」的编码器侧主因之一。
    // 强度取 8（0..15 的中上档）：再高会在纯色背景上产生可见的块状纹理。
    config.rcParams.set_enableAQ(1);
    config.rcParams.set_aqStrength(8);
    // **QP 上限（画质地板）**：只给「最多多少 Mbps」是不够的——码率控制会把预算摊到
    // 整幅画面上，文字被平均掉。给 QP 设上限等于告诉编码器「质量不许低于这条线，
    // 需要的比特你自己拿」，这是 RDP RemoteFX/Parsec 这类实现的共同做法（按质量目标
    // 编码，码率当预算）。需要更多比特时仍受上面的 VBV 约束，不会无限放大。
    // 关键帧（I）再低 2 档：它是整幅参考，后续 P 帧都靠它。
    //
    // 例外：编码尺寸 > 1080p 的**首帧**用放宽的 intra 上限（[`startup_relaxed_intra_qp`]），
    // 把 4K 首帧 IDR 从 ~9 MB 压到 ~1 MB 量级，避免慢上行开局写阻塞数秒；首帧输出后立刻
    // 恢复常规上限（[`NvencEncoder::restore_startup_intra_if_needed`]），P 帧与后续 IDR
    // 仍按画质地板编码。
    let max_qp = crate::max_qp();
    // 起步 QP 上限：低 bpp（高分辨率 / 低码率 / 高帧率）的会话不要先按画质地板 20 出码——
    // 那会在慢上行上首秒就灌满链路（2026-12-20 4K60@10Mbps 实测：QoS 已把目标码率降到
    // 6 Mbps，P 帧仍因 QP 地板出到 38 Mbps，队列堆 3 秒并触发关键帧请求）。这里把
    // `estimate_initial_qp` 的结果直接作为**初始 maxQP**，后续由 `AdaptiveQp` 窗口继续微调。
    let initial_inter_qp =
        estimate_initial_qp(bitrate_bps, fps, width, height, max_qp, ADAPTIVE_QP_CAP);
    let intra_qp = startup_relaxed_intra_qp(width, height, max_qp)
        .unwrap_or_else(|| initial_inter_qp.saturating_sub(2).max(1));
    config.rcParams.set_enableMaxQP(1);
    config.rcParams.maxQP = sys::NV_ENC_QP {
        qpInterP: initial_inter_qp,
        qpInterB: initial_inter_qp,
        qpIntra: intra_qp,
    };

    // **渐进式刷新（intra refresh / GDR）**：每帧把一小条宏块编成 intra，约
    // [`INTRA_REFRESH_SECONDS`] 秒刷完一整屏。替代「周期性 IDR」的刷新职责——参考帧
    // 持续自我修复，且**没有关键帧尖峰**（Moonlight/Sunshine 与 RDP 都这么做）。
    // 显式 FORCEIDR（新控制端接入、序号断层、几何变化）仍然生效，语义不变。
    //
    // 只在驱动声明支持时开：能力查询失败/为 0 就保持关闭，退回到引擎侧的周期 IDR
    // （见 `controlled.rs` 的 `PERIODIC_KEYFRAME_INTERVAL`），绝不因为一个可选特性
    // 让整个编码会话初始化失败。
    let intra_refresh_supported = session
        .api()
        .cap(
            session,
            codec_guid(kind),
            sys::_NV_ENC_CAPS::NV_ENC_CAPS_SUPPORT_INTRA_REFRESH,
        )
        .is_ok_and(|value| value > 0);

    // SAFETY: `encodeCodecConfig` 是 union；preset 配置按选中标准的 GUID 初始化，
    // 这里只访问与 `kind` 一致的那个分支。
    match kind {
        CodecKind::H264 => {
            configure_h264_config(&mut config, fps, intra_refresh_supported, four_four_four);
        }
        CodecKind::H265 => {
            configure_hevc_config(&mut config, fps, intra_refresh_supported, four_four_four);
        }
    }

    // 真机排障要能确认这两个「画质旋钮」真的生效（每次编码器创建只打一行）。
    tracing::info!(
        codec = kind.label(),
        max_qp,
        initial_inter_qp,
        intra_qp,
        vbv_bits = config.rcParams.vbvBufferSize,
        intra_refresh = intra_refresh_supported,
        intra_refresh_frames = intra_refresh_frames(fps),
        fps,
        bitrate_bps,
        "NVENC 编码配置就绪（QP 地板 / 单帧预算 / 渐进刷新）"
    );

    Ok((config, intra_refresh_supported))
}

/// 写入 BT.709 + limited range 的 VUI 标签（H.264 与 HEVC 共用同一结构）。
fn configure_bt709_limited_vui(vui: &mut sys::_NV_ENC_CONFIG_H264_VUI_PARAMETERS) {
    vui.videoSignalTypePresentFlag = 1;
    vui.videoFormat = sys::_NV_ENC_VUI_VIDEO_FORMAT::NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
    vui.videoFullRangeFlag = 0;
    vui.colourDescriptionPresentFlag = 1;
    vui.colourPrimaries = sys::_NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT709;
    vui.transferCharacteristics =
        sys::_NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
    vui.colourMatrix = sys::_NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_BT709;
}

/// 覆盖 H.264 分支的固定参数（preset 默认值之上）。
fn configure_h264_config(
    config: &mut sys::NV_ENC_CONFIG,
    fps: u32,
    intra_refresh_supported: bool,
    four_four_four: bool,
) {
    let h264 = unsafe { &mut config.encodeCodecConfig.h264Config };
    if intra_refresh_supported {
        h264.set_enableIntraRefresh(1);
        h264.intraRefreshPeriod = intra_refresh_frames(fps);
        h264.intraRefreshCnt = intra_refresh_frames(fps);
    } else {
        tracing::debug!("NVENC 未声明支持 intra refresh，参考帧刷新退回周期 IDR");
    }
    // 0 == NV_ENC_LEVEL_AUTOSELECT（该字段在绑定里是裸 u32）。
    h264.level = 0;
    h264.idrPeriod = sys::NVENC_INFINITE_GOPLENGTH;
    // 1 = 4:2:0，3 = 4:4:4。
    h264.chromaFormatIDC = if four_four_four { 3 } else { 1 };
    h264.entropyCodingMode =
        sys::_NV_ENC_H264_ENTROPY_CODING_MODE::NV_ENC_H264_ENTROPY_CODING_MODE_CABAC;
    h264.sliceMode = 0;
    h264.sliceModeData = 0;
    configure_bt709_limited_vui(&mut h264.h264VUIParameters);
}

/// 覆盖 HEVC 分支的固定参数（Main / Format Range Extensions 4:4:4，8-bit，无限 GOP）。
fn configure_hevc_config(
    config: &mut sys::NV_ENC_CONFIG,
    fps: u32,
    intra_refresh_supported: bool,
    four_four_four: bool,
) {
    let hevc = unsafe { &mut config.encodeCodecConfig.hevcConfig };
    if intra_refresh_supported {
        hevc.set_enableIntraRefresh(1);
        hevc.intraRefreshPeriod = intra_refresh_frames(fps);
        hevc.intraRefreshCnt = intra_refresh_frames(fps);
    } else {
        tracing::debug!("NVENC HEVC 未声明支持 intra refresh，参考帧刷新退回周期 IDR");
    }
    // 0 == NV_ENC_LEVEL_AUTOSELECT / NV_ENC_TIER_MAIN。
    hevc.level = 0;
    hevc.tier = 0;
    hevc.idrPeriod = sys::NVENC_INFINITE_GOPLENGTH;
    // `pixelBitDepthMinus8 = 0`；`chromaFormatIDC = 1`（4:2:0 Main）或 `3`（RExT 4:4:4）。
    hevc.set_chromaFormatIDC(if four_four_four { 3 } else { 1 });
    hevc.set_pixelBitDepthMinus8(0);
    // 每个 IDR 都重发 VPS/SPS/PPS：控制器按 Annex B 内联参数集解码，不能依赖
    // 带外参数集。
    hevc.set_repeatSPSPPS(1);
    hevc.sliceMode = 0;
    hevc.sliceModeData = 0;
    configure_bt709_limited_vui(&mut hevc.hevcVUIParameters);
}

/// 一个可复用的 NVENC H.264 编码器。
///
/// 生命周期绑定到 [`NvencApi`]：函数表必须比会话活得久。
#[expect(
    clippy::struct_excessive_bools,
    reason = "会话级布尔状态（异步启用/回退/帧内刷新/关键帧 QP 放宽）各自独立，枚举化反而割裂语义"
)]
pub struct NvencEncoder<'a> {
    session: NvencSession<'a>,
    /// 当前生效配置（pre-set 默认值 + 本模块覆盖）。重配置时驱动会读它。
    config: sys::NV_ENC_CONFIG,
    /// 上一次 `nvEncInitializeEncoder` 的参数副本，`set_*` 时作为重配置基底。
    init: sys::NV_ENC_INITIALIZE_PARAMS,
    bitstream: sys::NV_ENC_OUTPUT_PTR,
    registered: sys::NV_ENC_REGISTERED_PTR,
    mapped: sys::NV_ENC_INPUT_PTR,
    mapped_format: sys::NV_ENC_BUFFER_FORMAT,
    /// 设备所有权（纹理与上下文都源自它）。
    ///
    /// 复用采集设备时这里与采集源共享同一个 `Arc<D3d11>`；独立设备（探针路径）
    /// 则独占一块新建的设备。直通路径要求调用方的纹理来自**同一块**设备。
    d3d: Arc<D3d11>,
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
    /// 外部 GPU 纹理的注册缓存（[`Self::encode_texture`] 用）。
    direct: DirectInputCache,
    input_format: InputFormat,
    width: u32,
    height: u32,
    source_width: u32,
    source_height: u32,
    fps: u32,
    bitrate_bps: u32,
    frame_idx: u32,
    /// 自适应 QP 上限状态（按实测帧大小相对目标码率在线放宽/回落，见 [`AdaptiveQp`]）。
    adaptive_qp: AdaptiveQp,
    /// 复用的 `NV_ENC_PIC_PARAMS`：`new()` 里一次清零+设常量字段，逐帧只改可变字段。
    ///
    /// 旧实现每帧在栈上 `MaybeUninit::zeroed()` 约 1.8 KB 的 `NV_ENC_PIC_PARAMS`；
    /// 驱动把它当只读输入，同步调用返回后可安全复用。
    pic_params: sys::NV_ENC_PIC_PARAMS,
    /// 复用的 `NV_ENC_LOCK_BITSTREAM`：同上（旧实现每帧清零约 1.5 KB）。
    lock_params: sys::NV_ENC_LOCK_BITSTREAM,
    /// 本会话的编码标准（决定 `encodeGUID` 与码流语法）。
    codec: CodecKind,
    /// 是否使用 8-bit 4:4:4 色度（HEVC Format Range Extensions / H.264 High 4:4:4）。
    four_four_four: bool,
    /// 异步流水资源（完成事件 + 输入槽池 + 输出 bitstream 池）；同步模式下为 `None`。
    async_res: Option<AsyncResources<'a>>,
    /// 硬件异步当前是否生效（运行期粘性回退后置 `false`，资源保留到 `Drop` 注销）。
    async_enabled: bool,
    /// 待取输出队列（FIFO）：`Ready` 前缀 + `InFlight` 后缀，顺序 = 提交顺序。
    pending: VecDeque<PendingFrame>,
    /// 下一个提交顺序号。
    next_seq: u64,
    /// 自适应 QP 的挂起重配置（在飞帧排空后才对会话生效）。
    deferred_qp: Option<QpUpdate>,
    /// 当前配置的 `qpIntra` 是否处于「放宽」状态（首帧 / 慢链路关键帧临时放宽，该帧
    /// 输出后恢复，见 [`Self::restore_relaxed_intra_if_needed`]）。
    intra_relaxed: bool,
    /// 是否已启用帧内渐进刷新（GDR / intra-refresh；驱动声明支持时在配置里写入）。
    intra_refresh: bool,
    /// 累计 `submit_*_async` 成功次数。
    async_submitted: u64,
    /// 累计 `collect_*` 取出帧数。
    async_collected: u64,
    /// 是否发生过回退（初始化失败转同步或运行期粘性回退）。
    fell_back: bool,
    /// 最近一次 submit 耗时（微秒）。
    last_submit_us: u64,
    /// 最近一次 collect 耗时（微秒）。
    last_collect_us: u64,
}

// SAFETY: `NvencEncoder` 独占持有以下资源，且**不实现 `Sync`**，因此同一时刻只有
// 一个线程能访问：
// - NVENC 会话/输入/输出句柄没有线程亲和性；驱动允许在同一会话上串行调用，
//   这里的 API 都取 `&mut self`（查询类取 `&self` 但只读）。
// - D3D11 立即上下文（`ID3D11DeviceContext`）不是线程安全的，但本类型只会在
//   持有独占引用的那个线程上调用它；移动所有权后旧线程不再访问。
// - `&NvencApi` 指向只读的函数表，且 `libloading::Library` 的句柄是进程级的。
// 结论：把整个编码器（含设备/上下文/纹理/会话）整体移交给另一个线程是安全的。
unsafe impl Send for NvencEncoder<'_> {}

impl std::fmt::Debug for NvencEncoder<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NvencEncoder")
            .field("codec", &self.codec)
            .field("size", &(self.width, self.height))
            .field("source_size", &(self.source_width, self.source_height))
            .field("input_format", &self.input_format)
            .field("fps", &self.fps)
            .field("bitrate_bps", &self.bitrate_bps)
            .field("frame_idx", &self.frame_idx)
            .field("async_enabled", &self.async_enabled)
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

impl<'a> NvencEncoder<'a> {
    /// 在 `d3d` 指定的 D3D11 设备上打开一个 H.264 4:2:0 编码会话并准备好输入纹理。
    ///
    /// `d3d` 按值传入（`Arc`）：调用方可以复用采集源的设备，避免多建一块
    /// NVIDIA 设备。
    ///
    /// 缺省尝试启用 NVENC 异步编码（`enableEncodeAsync = 1` + 完成事件 + 3 输入槽/
    /// 3 bitstream 池，见模块文档）；默认开启，环境变量 `RUST_TUNNEL_NVENC_ASYNC=0`
    /// 可强制同步路径，异步初始化任一步失败时**粘性回退同步路径**（只 warn 一次，不
    /// 返回错误）。同步 API（[`Self::encode`] / [`Self::encode_into`] /
    /// [`Self::encode_texture`] 等）行为不变。
    ///
    /// # Errors
    /// 参数越界、驱动拒绝会话/初始化、D3D11 纹理创建或资源注册失败时返回
    /// [`WinVideoError`]。
    pub fn new(
        api: &'a NvencApi,
        d3d: Arc<D3d11>,
        config: EncoderConfig,
    ) -> Result<Self, WinVideoError> {
        Self::new_with_async_preference(api, d3d, config, async_preference())
    }

    /// 按显式异步偏好创建（`want_async = false` 等价于默认的同步路径；
    /// 单测用它覆盖异步/同步两条路径而不改进程环境变量）。
    fn new_with_async_preference(
        api: &'a NvencApi,
        d3d: Arc<D3d11>,
        config: EncoderConfig,
        want_async: bool,
    ) -> Result<Self, WinVideoError> {
        config.validate()?;
        if want_async {
            match Self::create(api, Arc::clone(&d3d), config, true) {
                Ok(encoder) => return Ok(encoder),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "NVENC 异步编码初始化失败，粘性回退同步路径（重建同步会话）"
                    );
                    return Self::create(api, d3d, config, false).map(|mut encoder| {
                        encoder.fell_back = true;
                        encoder
                    });
                }
            }
        }
        Self::create(api, d3d, config, false)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "同一套有顺序约束的初始化链同时服务异步/同步两种模式"
    )]
    fn create(
        api: &'a NvencApi,
        d3d: Arc<D3d11>,
        config: EncoderConfig,
        enable_async: bool,
    ) -> Result<Self, WinVideoError> {
        let session = api.open_session(&d3d)?;
        let bitrate_bps = kbps_to_bps(config.bitrate_kbps);
        let (encode_config, intra_refresh) = build_encode_config(
            &session,
            config.codec,
            config.four_four_four,
            bitrate_bps,
            config.fps,
            config.width,
            config.height,
        )?;

        let context = d3d.context.clone();
        let texture = create_texture(
            &d3d.device,
            config.source_width,
            config.source_height,
            config.input_format,
        )?;

        // 初始化参数放在配置之后构造，保证 encodeConfig 指针指向本地副本。
        let mut stored_config = encode_config;
        // SAFETY: `NV_ENC_INITIALIZE_PARAMS` 全零是合法状态（其枚举字段都有 0 值），
        // 随后逐字段赋值。
        let mut init: sys::NV_ENC_INITIALIZE_PARAMS = unsafe { std::mem::zeroed() };
        init.version = sys::NV_ENC_INITIALIZE_PARAMS_VER;
        init.encodeGUID = codec_guid(config.codec);
        init.presetGUID = sys::NV_ENC_PRESET_P4_GUID;
        init.encodeWidth = config.width;
        init.encodeHeight = config.height;
        init.darWidth = config.width;
        init.darHeight = config.height;
        init.frameRateNum = config.fps;
        init.frameRateDen = 1;
        // 异步偏好只影响这里：驱动不支持/拒绝时 initialize 失败或后续注册失败，外层
        // `new_with_async_preference` 会重建同步会话（enableEncodeAsync = 0）。
        init.enableEncodeAsync = u32::from(enable_async);
        init.enablePTD = 1;
        init.encodeConfig = &raw mut stored_config;
        init.maxEncodeWidth = config.width;
        init.maxEncodeHeight = config.height;
        init.tuningInfo = sys::NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_LOW_LATENCY;
        init.bufferFormat = config.input_format.buffer_format();

        // 顺序与 NVIDIA 示例一致：先初始化编码器，再注册/映射输入、创建码流缓冲。
        // （bitstream buffer 在初始化之前创建会得到 NV_ENC_ERR_DEVICE_NOT_EXIST。）
        let initialize =
            session.api().fns.nvEncInitializeEncoder.ok_or_else(|| {
                WinVideoError::Nvenc("驱动未导出 nvEncInitializeEncoder".to_owned())
            })?;
        // SAFETY: 会话句柄有效；init 指向本栈帧，encodeConfig 指向本地 config。
        let mut status = unsafe { initialize(session.handle(), &raw mut init) };
        if !status_ok(status)
            && stored_config.rcParams.multiPass
                == sys::_NV_ENC_MULTI_PASS::NV_ENC_TWO_PASS_QUARTER_RESOLUTION
        {
            // 个别 GPU/驱动拒绝四分之一分辨率两遍编码。只重试一次单遍：AQ、QP 地板与
            // VBR 都保留，画质略降但会话能建起来（HEVC 在低端 NVENC 上更常见）。
            tracing::warn!(
                codec = config.codec.label(),
                status = ?status,
                "NVENC 拒绝四分之一分辨率两遍编码，改用单遍重试"
            );
            stored_config.rcParams.multiPass = sys::_NV_ENC_MULTI_PASS::NV_ENC_MULTI_PASS_DISABLED;
            // SAFETY: 同上次调用；encodeConfig 仍指向 stored_config。
            status = unsafe { initialize(session.handle(), &raw mut init) };
            if status_ok(status) {
                tracing::info!(
                    codec = config.codec.label(),
                    "NVENC 已改用单遍编码（驱动拒绝两遍）"
                );
            }
        }
        check(status, "nvEncInitializeEncoder")?;
        // `stored_config` 即将移入结构体，先清掉指向栈上旧地址的指针；
        // 每次重配置都会重新绑定到 `self.config`。
        init.encodeConfig = ptr::null_mut();

        // 异步流水资源：能力查询通过、事件注册成功、槽位与 bitstream 池全部建好才启用；
        // 任一步失败直接返回错误，由外层回退同步会话（半成品资源在这里的局部 Drop 清理，
        // 早于 `session` 销毁）。
        let async_res = if enable_async {
            let supported = session
                .api()
                .cap(
                    &session,
                    codec_guid(config.codec),
                    sys::_NV_ENC_CAPS::NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT,
                )
                .unwrap_or(0);
            if supported <= 0 {
                return Err(WinVideoError::Nvenc(
                    "驱动未声明支持异步编码（NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT=0）".to_owned(),
                ));
            }
            let res = AsyncResources::create(api, &session, &d3d.device, config)?;
            tracing::info!(
                codec = config.codec.label(),
                slots = ASYNC_MAX_IN_FLIGHT,
                "NVENC 异步编码流水已启用（enableEncodeAsync + 完成事件 + 输入槽/bitstream 池）"
            );
            Some(res)
        } else {
            None
        };
        let async_enabled = async_res.is_some();

        let registered = register_input(
            &session,
            &texture,
            config.source_width,
            config.source_height,
            config.input_format,
        )?;
        let (mapped, mapped_format) = match map_input(&session, registered) {
            Ok(mapped) => mapped,
            Err(err) => {
                unregister_input(&session, registered);
                return Err(err);
            }
        };
        let bitstream = match create_bitstream(&session) {
            Ok(bitstream) => bitstream,
            Err(err) => {
                unmap_input(&session, mapped);
                unregister_input(&session, registered);
                return Err(err);
            }
        };

        // 复用的驱动参数结构体：**只在这里构造一次**（清零 + 写入唯一零值非法的枚举字段
        // `pictureStruct`，该枚举从 1 起；其余枚举/位域的零值均合法，与旧实现逐帧
        // `MaybeUninit::zeroed()` 后再补该字段的做法完全相同）。逐帧只刷新可变字段，
        // 消掉每帧两个合计约 3.3 KB 的结构体清零。
        let mut pic_params = MaybeUninit::<sys::NV_ENC_PIC_PARAMS>::zeroed();
        let pic_ptr = pic_params.as_mut_ptr();
        // SAFETY: 只通过裸指针写字段，不读取未初始化值；`pictureStruct` 在 `assume_init`
        // 前已写成合法值。
        unsafe {
            (*pic_ptr).version = sys::NV_ENC_PIC_PARAMS_VER;
            // 输入尺寸可以大于编码尺寸（NVENC 只裁剪不缩放，见模块文档）。
            (*pic_ptr).inputWidth = config.source_width;
            (*pic_ptr).inputHeight = config.source_height;
            (*pic_ptr).inputPitch = 0;
            (*pic_ptr).inputDuration = 1;
            (*pic_ptr).outputBitstream = bitstream;
            (*pic_ptr).pictureStruct = sys::_NV_ENC_PIC_STRUCT::NV_ENC_PIC_STRUCT_FRAME;
        }
        // SAFETY: 见上：全部字节已初始化且枚举合法；结构体之后按值移入 `Self`，地址
        // 变化不影响（驱动只在每次调用的同步期间读取它）。
        let pic_params = unsafe { pic_params.assume_init() };

        let mut lock_params = MaybeUninit::<sys::NV_ENC_LOCK_BITSTREAM>::zeroed();
        let lock_ptr = lock_params.as_mut_ptr();
        // SAFETY: 同上；锁成功时驱动会填充其余输出字段。
        unsafe {
            (*lock_ptr).version = sys::NV_ENC_LOCK_BITSTREAM_VER;
            (*lock_ptr).outputBitstream = bitstream;
            (*lock_ptr).pictureStruct = sys::_NV_ENC_PIC_STRUCT::NV_ENC_PIC_STRUCT_FRAME;
        }
        // SAFETY: 见上。
        let lock_params = unsafe { lock_params.assume_init() };

        Ok(Self {
            session,
            config: stored_config,
            init,
            bitstream,
            registered,
            mapped,
            mapped_format,
            d3d,
            context,
            texture,
            direct: DirectInputCache::new(),
            input_format: config.input_format,
            width: config.width,
            height: config.height,
            source_width: config.source_width,
            source_height: config.source_height,
            fps: config.fps,
            bitrate_bps,
            frame_idx: 0,
            adaptive_qp: {
                let qp_floor = crate::max_qp();
                let initial_qp = estimate_initial_qp(
                    bitrate_bps,
                    config.fps,
                    config.width,
                    config.height,
                    qp_floor,
                    ADAPTIVE_QP_CAP,
                );
                AdaptiveQp::new(
                    bitrate_bps,
                    config.fps,
                    qp_floor,
                    ADAPTIVE_QP_CAP,
                    initial_qp,
                )
                .with_content_adapt(content_adapt_enabled())
            },
            pic_params,
            lock_params,
            codec: config.codec,
            four_four_four: config.four_four_four,
            async_res,
            async_enabled,
            pending: VecDeque::new(),
            next_seq: 0,
            deferred_qp: None,
            intra_relaxed: startup_relaxed_intra_qp(config.width, config.height, crate::max_qp())
                .is_some(),
            intra_refresh,
            async_submitted: 0,
            async_collected: 0,
            fell_back: false,
            last_submit_us: 0,
            last_collect_us: 0,
        })
    }

    /// 本会话的编码标准。
    #[must_use]
    pub fn codec(&self) -> CodecKind {
        self.codec
    }

    /// 本会话是否使用 8-bit 4:4:4 色度。
    #[must_use]
    pub fn four_four_four(&self) -> bool {
        self.four_four_four
    }

    /// 编码尺寸 `(width, height)`。
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// 输入（源）尺寸 `(width, height)`。
    #[must_use]
    pub fn source_size(&self) -> (u32, u32) {
        (self.source_width, self.source_height)
    }

    /// 编码器所在的 D3D11 设备。
    ///
    /// 直通路径（[`Self::encode_texture`]）要求纹理与它**是同一块设备**，
    /// 调用方用 `Arc::ptr_eq` 校验即可。
    #[must_use]
    pub fn device(&self) -> &Arc<D3d11> {
        &self.d3d
    }

    /// `device` 是否就是本编码器所在的那块 D3D11 设备。
    #[must_use]
    pub fn is_same_device(&self, device: &Arc<D3d11>) -> bool {
        Arc::ptr_eq(&self.d3d, device)
    }

    /// 输入像素的通道顺序。
    #[must_use]
    pub fn input_format(&self) -> InputFormat {
        self.input_format
    }

    /// 当前目标帧率。
    #[must_use]
    pub fn fps(&self) -> u32 {
        self.fps
    }

    /// 当前目标码率（bps）。
    #[must_use]
    pub fn bitrate_bps(&self) -> u32 {
        self.bitrate_bps
    }

    fn check_input_format(&self, expected: InputFormat) -> Result<(), WinVideoError> {
        if self.input_format == expected {
            Ok(())
        } else {
            Err(WinVideoError::Config(format!(
                "编码器配置为 {:?} 输入，无法上传 {:?} 数据",
                self.input_format, expected
            )))
        }
    }

    /// 校验像素缓冲长度足够一帧并返回行字节数（`source_width × bytes_per_pixel`）。
    fn validate_pixels(&self, pixels: &[u8]) -> Result<u32, WinVideoError> {
        let row_pitch = self
            .source_width
            .checked_mul(self.input_format.bytes_per_pixel())
            .ok_or_else(|| WinVideoError::Config("行字节数溢出".to_owned()))?;
        let height = usize::try_from(self.source_height)
            .map_err(|_| WinVideoError::Config("输入高度无法转为 usize".to_owned()))?;
        let needed = usize::try_from(row_pitch)
            .ok()
            .and_then(|pitch| pitch.checked_mul(height))
            .ok_or_else(|| WinVideoError::Config("帧字节数溢出".to_owned()))?;
        if pixels.len() < needed {
            return Err(WinVideoError::Config(format!(
                "{:?} 数据不足：需要 {needed} 字节，收到 {}",
                self.input_format,
                pixels.len()
            )));
        }
        Ok(row_pitch)
    }

    /// 把一帧自顶向下像素上传到指定输入纹理（`row_pitch` 来自 [`Self::validate_pixels`]）。
    fn upload_pixels_to(&self, texture: &ID3D11Texture2D, pixels: &[u8], row_pitch: u32) {
        // SAFETY: 源缓冲区由调用方保证至少 `row_pitch × source_height` 字节；目标纹理是
        // 本结构体持有的同设备 DEFAULT 纹理。D3D11 立即上下文保证上一条命令完成后才读源。
        unsafe {
            self.context.UpdateSubresource(
                texture,
                0,
                None,
                pixels.as_ptr().cast::<c_void>(),
                row_pitch,
                0,
            );
        }
    }

    /// 把一帧 **自顶向下像素** 上传到输入纹理。
    ///
    /// 字节顺序必须与 [`EncoderConfig::input_format`] 一致（`Bgra` 或 `Rgba`）。
    /// `pixels.len()` 必须至少为 `source_width * source_height * 4`。
    ///
    /// # Errors
    /// 数据长度不足或 D3D11 上传失败时返回 [`WinVideoError`]。
    pub fn upload_pixels(&self, pixels: &[u8]) -> Result<(), WinVideoError> {
        let row_pitch = self.validate_pixels(pixels)?;
        self.upload_pixels_to(&self.texture, pixels, row_pitch);
        Ok(())
    }

    /// 把一帧 **自顶向下 BGRA** 上传到输入纹理（要求编码器配置为 [`InputFormat::Bgra`]）。
    ///
    /// # Errors
    /// 输入格式不匹配、数据长度不足或 D3D11 上传失败时返回 [`WinVideoError`]。
    pub fn upload_bgra(&self, bgra: &[u8]) -> Result<(), WinVideoError> {
        self.check_input_format(InputFormat::Bgra)?;
        self.upload_pixels(bgra)
    }

    /// 把一帧 **自顶向下 RGBA** 上传到输入纹理（要求编码器配置为 [`InputFormat::Rgba`]）。
    ///
    /// # Errors
    /// 输入格式不匹配、数据长度不足或 D3D11 上传失败时返回 [`WinVideoError`]。
    pub fn upload_rgba(&self, rgba: &[u8]) -> Result<(), WinVideoError> {
        self.check_input_format(InputFormat::Rgba)?;
        self.upload_pixels(rgba)
    }

    /// 编码当前输入纹理中的一帧，把「4 字节大端长度 + Annex B」写入调用方缓冲 `dst`
    /// （先 `clear()`、复用其容量），返回本帧是否关键帧。
    ///
    /// 与 [`Self::encode`] 的唯一区别是不新分配整帧 `Vec`：适配器/发送侧可长期持有
    /// 一块 `Vec<u8>` 反复调用，省掉每帧一次堆分配（关键帧可达数百 KB～2 MB）。
    /// 逐帧仍有一次从驱动锁定缓冲到 `dst` 的拷贝（解锁后该内存即失效，不可避免）。
    ///
    /// 失败时 `dst` 内容未定义（可能已清空），调用方不应使用。
    ///
    /// 在启用了异步的会话上调用本同步 API 时，会先把在飞异步帧排空成 `Ready`
    /// （保序、不丢帧，限时 [`ASYNC_RECONFIG_DRAIN_TIMEOUT`]），再走原来的阻塞编码
    /// 路径；两种范式混用时输出仍按提交顺序由 `collect_*` / 本 API 各自取回。
    ///
    /// # Errors
    /// NVENC 编码/锁码流失败（或排空在飞帧超时）时返回 [`WinVideoError`]。
    pub fn encode_into(
        &mut self,
        force_idr: bool,
        dst: &mut Vec<u8>,
    ) -> Result<bool, WinVideoError> {
        self.settle_async_for_sync()?;
        self.encode_mapped_into(self.mapped, self.mapped_format, force_idr, dst)
    }

    /// 编码当前输入纹理中的一帧（返回新分配的 [`EncodedPacket`]）。
    ///
    /// `force_idr == true` 时请求一个 IDR（并带 SPS/PPS）；否则由编码器按
    /// 无限 GOP 继续出 P 帧。需要复用输出缓冲时用 [`Self::encode_into`]。
    ///
    /// # Errors
    /// NVENC 编码/锁码流失败时返回 [`WinVideoError`]。
    pub fn encode(&mut self, force_idr: bool) -> Result<EncodedPacket, WinVideoError> {
        let mut data = Vec::new();
        let keyframe = self.encode_into(force_idr, &mut data)?;
        Ok(EncodedPacket { data, keyframe })
    }

    /// 编码一帧**调用方的 GPU 纹理**（零拷贝直通，`nvEncRegisterResource`）。
    ///
    /// 与 [`Self::encode`] 相比只换了输入来源：把纹理注册给 NVENC 后逐帧
    /// 映射 → 编码 → 解映射，**不经过本编码器自有的输入纹理、不做任何 CPU 拷贝**。
    ///
    /// 调用方必须保证：
    /// - 纹理与编码器在同一块 D3D11 设备上（跨设备注册会被驱动拒绝）；
    /// - 纹理尺寸 == [`Self::source_size`]（NVENC 只按 `inputWidth/Height` 裁剪、
    ///   不缩放），格式与 [`Self::input_format`] 一致。
    ///
    /// 注册按纹理对象地址缓存（采集纹理池会反复复用同一批纹理），首帧之后每帧
    /// 只多一次 `nvEncMapInputResource`。
    ///
    /// **失败不是致命的**：约束不满足、驱动拒绝注册/映射时返回错误，调用方应回退
    /// 到 CPU 上传路径（[`Self::encode_bgra`] / [`Self::encode_rgba`]），而**不要**
    /// 因此关掉整条 GPU 采集路径。
    ///
    /// # Errors
    /// 纹理格式/尺寸不符（[`WinVideoError::Config`]）、驱动未导出注册/映射入口、
    /// 注册或映射失败、编码/锁码流失败（[`WinVideoError::Nvenc`]）。
    pub fn encode_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        force_idr: bool,
    ) -> Result<EncodedPacket, WinVideoError> {
        let mut data = Vec::new();
        let keyframe = self.encode_texture_into(texture, force_idr, &mut data)?;
        Ok(EncodedPacket { data, keyframe })
    }

    /// 编码一帧调用方的 GPU 纹理并把码流写入 `dst`（复用缓冲，见 [`Self::encode_into`]）。
    ///
    /// 注册/映射/解映射与失败语义同 [`Self::encode_texture`]；返回本帧是否关键帧。
    ///
    /// # Errors
    /// 与 [`Self::encode_texture`] 相同。
    pub fn encode_texture_into(
        &mut self,
        texture: &ID3D11Texture2D,
        force_idr: bool,
        dst: &mut Vec<u8>,
    ) -> Result<bool, WinVideoError> {
        // 与 `encode_into` 相同：先排空在飞异步帧（包括可能还持有本纹理注册的在飞直通帧）。
        self.settle_async_for_sync()?;
        let key = DirectInputCache::key(texture);
        let registered = self.direct_input(key, texture)?;
        let (mapped, mapped_format) = match map_input(&self.session, registered) {
            Ok(mapped) => mapped,
            Err(err) => {
                // 映射失败说明这条注册不可用，别把坏句柄留在缓存里（否则每帧都会
                // 在同一处失败，且 Drop 时还会去注销一个可能已失效的句柄）。
                if let Some(dead) = self.direct.remove(key) {
                    unregister_input(&self.session, dead);
                }
                return Err(err);
            }
        };
        let result = self.encode_mapped_into(mapped, mapped_format, force_idr, dst);
        // 无论编码成功与否都必须解映射，否则下一帧无法再映射这张纹理。
        unmap_input(&self.session, mapped);
        result
    }

    /// 校验直通纹理的格式/尺寸与本编码器输入一致（同步/异步直通共用）。
    fn validate_direct_texture(&self, texture: &ID3D11Texture2D) -> Result<(), WinVideoError> {
        // 首次见到这张纹理才校验：同一对象的描述不会变，缓存命中时无需重复查询。
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `texture` 是调用方保证有效的纹理；`desc` 指向本栈帧。
        unsafe { texture.GetDesc(&raw mut desc) };
        // 采集纹理可能是 `_SRGB` 变体（WGC/DXGI 的帧格式），字节布局与 `_UNORM`
        // 完全相同；NVENC 注册只看排列不看传输曲线，故一并接受。
        let srgb_bgra = self.input_format == InputFormat::Bgra
            && desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB;
        if desc.Format != self.input_format.dxgi_format() && !srgb_bgra {
            return Err(WinVideoError::Config(format!(
                "直通纹理格式 {:?} 与编码器输入格式 {:?} 不一致",
                desc.Format, self.input_format
            )));
        }
        if (desc.Width, desc.Height) != (self.source_width, self.source_height) {
            return Err(WinVideoError::Config(format!(
                "直通纹理尺寸 {}x{} 与编码器输入尺寸 {}x{} 不一致（缩放必须先回读）",
                desc.Width, desc.Height, self.source_width, self.source_height
            )));
        }
        Ok(())
    }

    /// 取（必要时注册）外部纹理对应的 NVENC 注册句柄。
    fn direct_input(
        &mut self,
        key: usize,
        texture: &ID3D11Texture2D,
    ) -> Result<sys::NV_ENC_REGISTERED_PTR, WinVideoError> {
        if let Some(registered) = self.direct.get(key) {
            return Ok(registered);
        }
        self.validate_direct_texture(texture)?;
        let registered = register_input(
            &self.session,
            texture,
            self.source_width,
            self.source_height,
            self.input_format,
        )?;
        if let Some(old) = self.direct.insert(key, texture.clone(), registered) {
            // 同键替换（不该发生：命中时不会走到这里）或容量淘汰。
            unregister_input(&self.session, old);
        }
        Ok(registered)
    }

    /// 为异步纹理直通取注册句柄：缓存命中则**借出**（所有权移入在飞帧，避免缓存淘汰
    /// 注销在飞资源）；未命中则校验并新注册，同样由在飞帧直接持有。
    fn take_or_register_direct(
        &mut self,
        key: usize,
        texture: &ID3D11Texture2D,
    ) -> Result<(ID3D11Texture2D, sys::NV_ENC_REGISTERED_PTR), WinVideoError> {
        if let Some(pair) = self.direct.take(key) {
            return Ok(pair);
        }
        self.validate_direct_texture(texture)?;
        let registered = register_input(
            &self.session,
            texture,
            self.source_width,
            self.source_height,
            self.input_format,
        )?;
        Ok((texture.clone(), registered))
    }

    /// 异步会话第 `bitstream_idx` 个输出槽的完成事件句柄；未启用异步（或下标越界）时为空指针。
    fn completion_event_raw(&self, bitstream_idx: usize) -> *mut c_void {
        self.async_res
            .as_ref()
            .and_then(|res| res.events.get(bitstream_idx))
            .map_or(ptr::null_mut(), |event| event.0)
    }

    /// 第 `bitstream_idx` 个输出槽的完成事件句柄（未启用异步时 `None`）。
    fn completion_event(&self, bitstream_idx: usize) -> Option<HANDLE> {
        self.async_res
            .as_ref()
            .and_then(|res| res.events.get(bitstream_idx))
            .copied()
    }

    /// 用**已映射**的输入资源编码一帧并把码流写入 `dst`；CPU 上传与纹理直通共用。
    ///
    /// 这是**同步**接口的实现：`nvEncEncodePicture` 后立即
    /// `nvEncLockBitstream(doNotWait = 0)`，由驱动内阻塞等输出（无用户态自旋，不烧 CPU）。
    /// 异步会话（`enableEncodeAsync = 1`）下同时带上已注册的 `completionEvent`（阻塞
    /// lock 仍会等本帧输出），所以同一份同步路径在异步会话上照常工作；真正的两段式
    /// 流水见 [`Self::submit_pixels_async`] / [`Self::submit_texture_async`] +
    /// [`Self::collect_one`] / [`Self::try_collect`]。
    fn encode_mapped_into(
        &mut self,
        mapped: sys::NV_ENC_INPUT_PTR,
        mapped_format: sys::NV_ENC_BUFFER_FORMAT,
        force_idr: bool,
        dst: &mut Vec<u8>,
    ) -> Result<bool, WinVideoError> {
        let encode_picture = self
            .session
            .api()
            .fns
            .nvEncEncodePicture
            .ok_or_else(|| WinVideoError::Nvenc("驱动未导出 nvEncEncodePicture".to_owned()))?;
        let bitstream = self.bitstream;
        // 同步路径固定用第 0 个事件（异步会话上前提是已排空全部在飞帧，槽 0 空闲）。
        let completion_event = self.completion_event_raw(0);
        if force_idr {
            // 慢链路关键帧预算：需要时先把 intra QP 放宽（同步路径调用前已排空在飞帧）。
            self.ensure_relaxed_intra_for_keyframe();
        }

        // **不重建参数结构体**：`self.pic_params` 在 `new()` 里已完整初始化（版本、
        // 输入尺寸、`inputDuration`、`pictureStruct` 等常量字段），这里只刷新每帧变化的
        // 字段。旧实现每帧 `MaybeUninit::zeroed()` 约 1.8 KB。
        let pic = &mut self.pic_params;
        pic.encodePicFlags = if force_idr {
            pic_flag(sys::_NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_FORCEIDR)
                | pic_flag(sys::_NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS)
        } else {
            0
        };
        pic.frameIdx = self.frame_idx;
        pic.inputTimeStamp = u64::from(self.frame_idx);
        pic.inputBuffer = mapped;
        pic.bufferFmt = mapped_format;
        pic.outputBitstream = bitstream;
        pic.completionEvent = completion_event;

        let handle = self.session.handle();
        // SAFETY: `handle` 有效；`pic` 指向结构体内部、已完整初始化且只在本次同步
        // 调用期间被驱动只读；输入缓冲来自本编码器映射的资源，输出缓冲由本编码器
        // 创建且在 `Drop` 前一直存活。
        let status = unsafe { encode_picture(handle, &raw mut *pic) };
        check(status, "nvEncEncodePicture")?;
        self.frame_idx = self.frame_idx.wrapping_add(1);

        let (keyframe, feedback) = self.lock_bitstream_into(dst)?;
        // 只有真正编出来的帧计入闭环：编码预算跳过的帧不会走到这里。
        if let Some(update) = self.adaptive_qp.on_frame_feedback(feedback) {
            if let Err(err) = self.apply_max_qp(update.qp) {
                // 驱动拒绝重配置（少见）：回滚配置并继续用旧上限，下一个窗口再试。
                tracing::debug!(
                    qp = update.qp,
                    class = ?update.class,
                    error = %err,
                    "自适应 QP 重配置失败，保留旧上限"
                );
            }
        }
        // 关键帧已产出：恢复常规 intra QP 上限（自适应重配置已写过则自然成为空操作）。
        self.restore_relaxed_intra_if_needed();
        Ok(keyframe)
    }

    /// 慢链路关键帧预算：编码 `force_idr` 帧前，若当前目标码率撑不起画质地板的关键帧
    /// （[`slow_link_wants_relaxed_idr`]）且几何 >1080p（[`startup_relaxed_intra_qp`]），
    /// 把 `qpIntra` 放宽到该值——IDR 由码控按目标码率/VBV 量化，不再强出 2–9 MB 大帧。
    ///
    /// 异步会话若仍有在飞帧，先排空成 `Ready`（保序、不丢帧、限时）再重配置；失败只记
    /// debug 并继续用当前配置编码（不阻断出帧）。放宽后由
    /// [`Self::restore_relaxed_intra_if_needed`] 在该关键帧输出后恢复。
    fn ensure_relaxed_intra_for_keyframe(&mut self) {
        if self.intra_relaxed {
            return;
        }
        let Some(relaxed) = startup_relaxed_intra_qp(self.width, self.height, crate::max_qp())
        else {
            return;
        };
        if !slow_link_wants_relaxed_idr(self.bitrate_bps, self.width, self.height) {
            return;
        }
        let normal_intra = self.config.rcParams.maxQP.qpInterP.saturating_sub(2).max(1);
        if relaxed <= normal_intra {
            return;
        }
        if self.hardware_in_flight() > 0 {
            if let Err(err) = self.drain_in_flight_to_ready(ASYNC_RECONFIG_DRAIN_TIMEOUT) {
                tracing::debug!(
                    error = %err,
                    "慢链路关键帧预算：在飞帧未排空，本帧保持常规 intra QP"
                );
                return;
            }
        }
        let previous = self.config.rcParams.maxQP;
        self.config.rcParams.maxQP.qpIntra = relaxed;
        match self.reconfigure() {
            Ok(()) => {
                self.intra_relaxed = true;
                tracing::debug!(
                    bitrate_bps = self.bitrate_bps,
                    from = previous.qpIntra,
                    to = relaxed,
                    "慢链路关键帧预算：放宽本帧 intra QP（输出后恢复）"
                );
            }
            Err(err) => {
                self.config.rcParams.maxQP = previous;
                tracing::debug!(error = %err, "慢链路关键帧预算：放宽 intra QP 失败，继续用常规上限");
            }
        }
    }

    /// 放宽状态下的恢复：把 `qpIntra` 改回 `qpInterP - 2`（不重建、不插 IDR）。
    ///
    /// 在放宽的那一帧输出后调用；若异步会话仍有在飞帧，先把它们排空成 `Ready`
    /// （保序、不丢帧，限时）——`nvEncReconfigureEncoder` 要求会话里没有在飞帧。失败只
    /// 记 debug 并保留标志，下一次收集再试，不影响出帧。
    fn restore_relaxed_intra_if_needed(&mut self) {
        if !self.intra_relaxed {
            return;
        }
        if self.hardware_in_flight() > 0 {
            if let Err(err) = self.drain_in_flight_to_ready(ASYNC_RECONFIG_DRAIN_TIMEOUT) {
                tracing::debug!(
                    error = %err,
                    "恢复 intra QP：在飞帧未排空，稍后重试"
                );
                return;
            }
        }
        let previous = self.config.rcParams.maxQP;
        let normal_intra = previous.qpInterP.saturating_sub(2).max(1);
        if previous.qpIntra <= normal_intra {
            self.intra_relaxed = false;
            return;
        }
        self.config.rcParams.maxQP.qpIntra = normal_intra;
        match self.reconfigure() {
            Ok(()) => {
                self.intra_relaxed = false;
                tracing::debug!(
                    from = previous.qpIntra,
                    to = normal_intra,
                    "关键帧已送出：恢复常规 intra QP 上限"
                );
            }
            Err(err) => {
                self.config.rcParams.maxQP = previous;
                tracing::debug!(error = %err, "恢复 intra QP 失败，下一输出帧重试");
            }
        }
    }

    /// 在线调整 QP 上限（不重建编码器、不插 IDR）。
    fn apply_max_qp(&mut self, qp: u32) -> Result<(), WinVideoError> {
        let previous = self.config.rcParams.maxQP;
        self.config.rcParams.maxQP = sys::NV_ENC_QP {
            qpInterP: qp,
            qpInterB: qp,
            qpIntra: qp.saturating_sub(2).max(1),
        };
        match self.reconfigure() {
            Ok(()) => {
                // 重配置写入了完整的 maxQP（含常规 intra），放宽状态随之结束。
                self.intra_relaxed = false;
                tracing::info!(
                    from = previous.qpInterP,
                    to = qp,
                    "自适应 QP 上限调整（高熵内容保帧率 / 静止回落画质）"
                );
                Ok(())
            }
            Err(err) => {
                self.config.rcParams.maxQP = previous;
                Err(err)
            }
        }
    }

    /// 上传像素并编码一帧，输出写入 `dst`（复用缓冲，见 [`Self::encode_into`]）。
    ///
    /// # Errors
    /// 上传或编码失败时返回 [`WinVideoError`]。
    pub fn encode_pixels_into(
        &mut self,
        pixels: &[u8],
        force_idr: bool,
        dst: &mut Vec<u8>,
    ) -> Result<bool, WinVideoError> {
        self.upload_pixels(pixels)?;
        self.encode_into(force_idr, dst)
    }

    /// 上传像素并编码一帧（便捷组合，字节顺序由 `input_format` 决定）。
    ///
    /// # Errors
    /// 上传或编码失败时返回 [`WinVideoError`]。
    pub fn encode_pixels(
        &mut self,
        pixels: &[u8],
        force_idr: bool,
    ) -> Result<EncodedPacket, WinVideoError> {
        let mut data = Vec::new();
        let keyframe = self.encode_pixels_into(pixels, force_idr, &mut data)?;
        Ok(EncodedPacket { data, keyframe })
    }

    /// 上传 BGRA 并编码一帧（便捷组合）。
    ///
    /// # Errors
    /// 输入格式不匹配、上传或编码失败时返回 [`WinVideoError`]。
    pub fn encode_bgra(
        &mut self,
        bgra: &[u8],
        force_idr: bool,
    ) -> Result<EncodedPacket, WinVideoError> {
        self.check_input_format(InputFormat::Bgra)?;
        self.encode_pixels(bgra, force_idr)
    }

    /// 上传 RGBA 并编码一帧（便捷组合）。
    ///
    /// # Errors
    /// 输入格式不匹配、上传或编码失败时返回 [`WinVideoError`]。
    pub fn encode_rgba(
        &mut self,
        rgba: &[u8],
        force_idr: bool,
    ) -> Result<EncodedPacket, WinVideoError> {
        self.check_input_format(InputFormat::Rgba)?;
        self.encode_pixels(rgba, force_idr)
    }

    /// 锁定当前帧的码流，写入 `dst`，返回 `(是否关键帧, 帧反馈)`。
    ///
    /// - **无每帧分配/清零**：复用 `self.lock_params`（旧实现每帧清零约 1.5 KB 的
    ///   `NV_ENC_LOCK_BITSTREAM`），只重置驱动要回填的 7 个标量；码流由
    ///   [`write_packet`] 写入调用方缓冲；
    /// - **零额外驱动调用**：内容统计直接读锁结果里的 `intraMBCount/interMBCount/
    ///   averageMVX/Y`（不需要 `nvEncGetEncodeStats`）；
    /// - **阻塞等待在驱动内**：`doNotWait = 0`，不在用户态自旋（不烧 CPU）。
    fn lock_bitstream_into(
        &mut self,
        dst: &mut Vec<u8>,
    ) -> Result<(bool, FrameFeedback), WinVideoError> {
        let api = self.session.api();
        let lock = api
            .fns
            .nvEncLockBitstream
            .ok_or_else(|| WinVideoError::Nvenc("驱动未导出 nvEncLockBitstream".to_owned()))?;
        let unlock = api
            .fns
            .nvEncUnlockBitstream
            .ok_or_else(|| WinVideoError::Nvenc("驱动未导出 nvEncUnlockBitstream".to_owned()))?;
        let handle = self.session.handle();

        // 复用参数：版本/输出缓冲/`pictureStruct` 在 `new()` 里设好；这里只把
        // 本帧由驱动回填的字段清零（`doNotWait` 保持 0 = 阻塞等待）。清零也保证驱动
        // 若没填统计字段不会读到上一帧的陈旧值。
        self.reset_lock_params(0);
        // 异步池的锁出会改写 `outputBitstream`，同步路径每次显式绑回自有 bitstream。
        self.lock_params.outputBitstream = self.bitstream;

        // SAFETY: `handle` 有效；`lock_params` 指向结构体内部、已完整初始化（含合法
        // 版本/输出缓冲/`pictureStruct`），只在本次调用期间被驱动读写。
        let status = unsafe { lock(handle, &raw mut self.lock_params) };
        check(status, "nvEncLockBitstream")?;

        // 先把结果算出来再解锁：无论成功/失败都必须解锁，否则下一帧无法锁码流。
        let result = Self::packet_from_locked(&self.lock_params, dst);
        // SAFETY: 刚刚成功锁定的同一 bitstream，且 `lock_params` 不再使用。
        unsafe { unlock(handle, self.bitstream) };
        result
    }

    /// 刷新复用 `lock_params` 的逐帧可变字段：`doNotWait`（0 = 驱动内阻塞 / 1 = 非阻塞）
    /// 与驱动回填的标量（清零后驱动未填也不会误读上一帧的旧值）。
    fn reset_lock_params(&mut self, do_not_wait: u32) {
        let lock_params = &mut self.lock_params;
        lock_params.set_doNotWait(do_not_wait);
        lock_params.bitstreamSizeInBytes = 0;
        lock_params.bitstreamBufferPtr = ptr::null_mut();
        lock_params.pictureType = sys::_NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_UNKNOWN;
        lock_params.intraMBCount = 0;
        lock_params.interMBCount = 0;
        lock_params.averageMVX = 0;
        lock_params.averageMVY = 0;
    }

    /// 从已锁定的码流参数拼出包（写入 `dst`）并提取内容统计。
    ///
    /// 旧实现（`copy_locked`）每帧 `Vec::with_capacity(4 + len)` 新分配 + 两次
    /// `extend_from_slice`；这里分配只发生在 `dst` 首次增长/扩容时，逐帧只剩
    /// 「驱动锁定缓冲 → `dst`」这一次不可避免的拷贝（解锁后源内存即失效）。
    fn packet_from_locked(
        params: &sys::NV_ENC_LOCK_BITSTREAM,
        dst: &mut Vec<u8>,
    ) -> Result<(bool, FrameFeedback), WinVideoError> {
        let size = params.bitstreamSizeInBytes;
        if size == 0 {
            return Err(WinVideoError::Nvenc("NVENC 返回空码流".to_owned()));
        }
        if params.bitstreamBufferPtr.is_null() {
            return Err(WinVideoError::Nvenc("NVENC 返回空码流指针".to_owned()));
        }
        let len = usize::try_from(size)
            .map_err(|_| WinVideoError::Nvenc("码流长度无法转为 usize".to_owned()))?;
        // SAFETY: 驱动承诺 `bitstreamBufferPtr` 指向 `bitstreamSizeInBytes` 字节
        // 的有效内存，且解锁前保持有效。
        let bytes =
            unsafe { std::slice::from_raw_parts(params.bitstreamBufferPtr.cast::<u8>(), len) };
        let keyframe = matches!(
            params.pictureType,
            sys::_NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_IDR
                | sys::_NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_I
                | sys::_NV_ENC_PIC_TYPE::NV_ENC_PIC_TYPE_INTRA_REFRESH
        );
        write_packet(dst, size, bytes)?;
        let stats = frame_stats_from_counts(
            params.intraMBCount,
            params.interMBCount,
            params.averageMVX,
            params.averageMVY,
        );
        Ok((keyframe, FrameFeedback { bytes: len, stats }))
    }

    /// 在线修改目标码率，**不重建编码器、不插 IDR**。
    ///
    /// `kbps` 是**峰值**；均值按 [`vbr_average`] 取峰值的 70%（峰值受限 VBR）。
    ///
    /// 异步模式下若还有在飞帧，会先把它们锁出转成 `Ready`（保序、不丢帧，等待上限
    /// [`ASYNC_RECONFIG_DRAIN_TIMEOUT`]），确认没有在飞帧后才调用
    /// `nvEncReconfigureEncoder`——驱动未明确承诺在飞期间重配置安全，这里不赌。
    ///
    /// # Errors
    /// `kbps == 0`、驱动拒绝重配置、或在飞帧未能在限时内排空时返回 [`WinVideoError`]。
    pub fn set_bitrate(&mut self, kbps: u32) -> Result<(), WinVideoError> {
        if kbps == 0 {
            return Err(WinVideoError::Config("码率不能为 0".to_owned()));
        }
        self.drain_async_for_reconfigure()?;
        let bps = kbps_to_bps(kbps);
        self.config.rcParams.averageBitRate = vbr_average(bps);
        self.config.rcParams.maxBitRate = bps;
        self.config.rcParams.vbvBufferSize = vbv_size(bps, self.fps, self.width, self.height);
        self.config.rcParams.vbvInitialDelay = self.config.rcParams.vbvBufferSize;
        self.reconfigure()?;
        self.bitrate_bps = bps;
        self.adaptive_qp.set_peak_bps(bps);
        Ok(())
    }

    /// 在线修改目标帧率，**不重建编码器、不插 IDR**。
    ///
    /// 与 [`Self::set_bitrate`] 相同：异步模式下先排空在飞帧再重配置。
    ///
    /// # Errors
    /// `fps == 0`、驱动拒绝重配置、或在飞帧未能在限时内排空时返回 [`WinVideoError`]。
    pub fn set_fps(&mut self, fps: u32) -> Result<(), WinVideoError> {
        if fps == 0 {
            return Err(WinVideoError::Config("帧率不能为 0".to_owned()));
        }
        self.drain_async_for_reconfigure()?;
        self.init.frameRateNum = fps;
        // VBV 额度按帧数计算，帧率一变额度也跟着变，故必须重算后一起重配置
        // （NVENC 的 `nvEncReconfigureEncoder` 同时接受帧率与 VBV，仍不重建/不插 IDR）。
        self.config.rcParams.vbvBufferSize =
            vbv_size(self.bitrate_bps, fps, self.width, self.height);
        self.config.rcParams.vbvInitialDelay = self.config.rcParams.vbvBufferSize;
        self.reconfigure()?;
        self.fps = fps;
        self.adaptive_qp.set_fps(fps);
        Ok(())
    }

    // ───────────────────────────── 异步编码流水（W2-4） ─────────────────────────────

    /// 硬件异步编码当前是否生效（`false` = 同步回退路径：环境关闭、初始化失败或运行期回退）。
    #[must_use]
    pub fn is_async_enabled(&self) -> bool {
        self.async_enabled
    }

    /// 是否已启用帧内渐进刷新（GDR / intra-refresh）。为 `true` 时参考帧每帧由 strip 刷新
    /// 自愈，被控端可省掉 10 秒周期兜底 IDR（见 remote `VideoEncoderApi::intra_refresh_active`）。
    #[must_use]
    pub fn intra_refresh_enabled(&self) -> bool {
        self.intra_refresh
    }

    /// 尚未被 `collect_*` 取走的帧数（在飞 + 已就绪，即待取包队列长度）。
    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.pending.len()
    }

    /// 异步编码运行状态快照（在飞深度、提交/收集计数与最近耗时、是否回退）。
    #[must_use]
    pub fn async_stats(&self) -> AsyncEncodeStats {
        AsyncEncodeStats {
            async_enabled: self.async_enabled,
            pending: self.pending.len(),
            in_flight: self.hardware_in_flight(),
            max_in_flight: ASYNC_MAX_IN_FLIGHT,
            submitted: self.async_submitted,
            collected: self.async_collected,
            fell_back: self.fell_back,
            last_submit_us: self.last_submit_us,
            last_collect_us: self.last_collect_us,
        }
    }

    /// 异步提交一帧 **自顶向下像素**（字节顺序由 [`EncoderConfig::input_format`] 决定）。
    ///
    /// - **异步启用**：把像素 `UpdateSubresource` 到一个空闲输入槽（在飞期间不重用、
    ///   不改写），`nvEncEncodePicture`（带完成事件与独占输出 bitstream）后立即返回
    ///   [`EncodeTicket`]；调用方可立刻准备下一帧，再用 [`Self::collect_one`] /
    ///   [`Self::try_collect`] 按提交顺序取包。在飞已满（[`ASYNC_MAX_IN_FLIGHT`]）时
    ///   先把最老一帧收成 `Ready` 再提交（保序、不丢帧，等待上限
    ///   [`ASYNC_SUBMIT_DRAIN_TIMEOUT`]）。
    /// - **同步回退**（[`Self::is_async_enabled`] 为 `false`）：直接同步编码并放入
    ///   `Ready` 队列，票据语义不变，`collect_*` 立即可取。
    ///
    /// # Errors
    /// 数据长度不足（[`WinVideoError::Config`]）、未取输出已达 `ASYNC_MAX_PENDING`、
    /// 在飞已满且自动收集超时、或驱动拒绝提交时返回错误（不丢帧、不破坏队列）。
    pub fn submit_pixels_async(
        &mut self,
        pixels: &[u8],
        force_idr: bool,
    ) -> Result<EncodeTicket, WinVideoError> {
        let started = Instant::now();
        // 先校验长度：无论走哪条路径都不能把半帧数据交给驱动。
        let row_pitch = self.validate_pixels(pixels)?;
        if !self.async_enabled {
            return self.submit_sync_ready(started, |this, dst| {
                this.encode_pixels_into(pixels, force_idr, dst)
            });
        }
        // 空闲且存在挂起的自适应 QP 更新：先应用，让本帧用上新上限。
        self.flush_deferred_qp(false);
        if force_idr {
            // 慢链路关键帧预算：需要时先排空在飞帧并放宽本帧 intra QP（输出后恢复）。
            self.ensure_relaxed_intra_for_keyframe();
        }
        self.ensure_pending_room()?;
        if self.hardware_in_flight() >= ASYNC_MAX_IN_FLIGHT {
            self.collect_oldest_to_ready(ASYNC_SUBMIT_DRAIN_TIMEOUT)?;
        }
        let Some(bitstream_idx) = self.free_bitstream_index() else {
            return Err(WinVideoError::Nvenc(
                "没有空闲的异步输出 bitstream".to_owned(),
            ));
        };
        let Some(slot_idx) = self.free_cpu_slot_index() else {
            return Err(WinVideoError::Nvenc("没有空闲的异步输入槽".to_owned()));
        };
        let (mapped, mapped_format) = {
            let res = self
                .async_res
                .as_ref()
                .ok_or_else(|| WinVideoError::Nvenc("异步资源未初始化".to_owned()))?;
            let slot = res
                .slots
                .get(slot_idx)
                .ok_or_else(|| WinVideoError::Nvenc("异步输入槽下标越界".to_owned()))?;
            self.upload_pixels_to(&slot.texture, pixels, row_pitch);
            (slot.mapped, slot.mapped_format)
        };
        match self.submit_hardware(
            mapped,
            mapped_format,
            bitstream_idx,
            force_idr,
            PendingInput::Slot(slot_idx),
        ) {
            Ok(ticket) => {
                self.last_submit_us = elapsed_us(started);
                tracing::debug!(
                    seq = ticket.seq,
                    in_flight = self.hardware_in_flight(),
                    pending = self.pending.len(),
                    submit_us = self.last_submit_us,
                    "NVENC 异步提交（CPU 像素）"
                );
                Ok(ticket)
            }
            Err(err) => {
                // 没有在飞帧时才能安全改道：本帧落到同步路径（不丢帧），并粘性关闭异步。
                if self.hardware_in_flight() == 0 {
                    tracing::warn!(
                        error = %err,
                        "NVENC 异步提交失败，粘性回退同步路径"
                    );
                    self.disable_async();
                    self.submit_sync_ready(started, |this, dst| {
                        this.encode_pixels_into(pixels, force_idr, dst)
                    })
                } else {
                    Err(err)
                }
            }
        }
    }

    /// 异步提交一帧 **自顶向下 BGRA**（要求编码器配置为 [`InputFormat::Bgra`]）。
    ///
    /// # Errors
    /// 输入格式不匹配（[`WinVideoError::Config`]）或同 [`Self::submit_pixels_async`]。
    pub fn submit_bgra_async(
        &mut self,
        bgra: &[u8],
        force_idr: bool,
    ) -> Result<EncodeTicket, WinVideoError> {
        self.check_input_format(InputFormat::Bgra)?;
        self.submit_pixels_async(bgra, force_idr)
    }

    /// 异步提交一帧 **自顶向下 RGBA**（要求编码器配置为 [`InputFormat::Rgba`]）。
    ///
    /// # Errors
    /// 输入格式不匹配（[`WinVideoError::Config`]）或同 [`Self::submit_pixels_async`]。
    pub fn submit_rgba_async(
        &mut self,
        rgba: &[u8],
        force_idr: bool,
    ) -> Result<EncodeTicket, WinVideoError> {
        self.check_input_format(InputFormat::Rgba)?;
        self.submit_pixels_async(rgba, force_idr)
    }

    /// 异步提交一帧**调用方的 GPU 纹理**（零拷贝直通，`nvEncRegisterResource`）。
    ///
    /// 约束与 [`Self::encode_texture`] 相同（同设备、尺寸/格式一致）。注册句柄从
    /// `direct` 缓存**借出**并随在飞帧独占持有，`collect_*` 锁出输出后才
    /// `nvEncUnmapInputResource` 并归还缓存——在飞期间调用方**不得**改写这张纹理
    /// （重复提交同一张仍在飞的纹理返回错误）；采集侧应使用纹理池轮转（≥2 张）。
    /// 其余（在飞上限、满队自动收集、同步回退）同 [`Self::submit_pixels_async`]。
    ///
    /// # Errors
    /// 纹理格式/尺寸不符（[`WinVideoError::Config`]）、同一纹理仍在飞、队列已满、
    /// 注册/映射/驱动提交失败（[`WinVideoError::Nvenc`]）。
    pub fn submit_texture_async(
        &mut self,
        texture: &ID3D11Texture2D,
        force_idr: bool,
    ) -> Result<EncodeTicket, WinVideoError> {
        let started = Instant::now();
        if !self.async_enabled {
            return self.submit_sync_ready(started, |this, dst| {
                this.encode_texture_into(texture, force_idr, dst)
            });
        }
        self.flush_deferred_qp(false);
        if force_idr {
            // 慢链路关键帧预算：需要时先排空在飞帧并放宽本帧 intra QP（输出后恢复）。
            self.ensure_relaxed_intra_for_keyframe();
        }
        self.ensure_pending_room()?;
        if self.hardware_in_flight() >= ASYNC_MAX_IN_FLIGHT {
            self.collect_oldest_to_ready(ASYNC_SUBMIT_DRAIN_TIMEOUT)?;
        }
        let key = DirectInputCache::key(texture);
        if self.texture_in_flight(key) {
            return Err(WinVideoError::Nvenc(
                "该纹理仍被在飞异步帧使用：先 collect 该帧后再提交/改写这张纹理".to_owned(),
            ));
        }
        let Some(bitstream_idx) = self.free_bitstream_index() else {
            return Err(WinVideoError::Nvenc(
                "没有空闲的异步输出 bitstream".to_owned(),
            ));
        };
        let (texture_owned, registered) = self.take_or_register_direct(key, texture)?;
        let (mapped, mapped_format) = match map_input(&self.session, registered) {
            Ok(pair) => pair,
            Err(err) => {
                // 注册不可用：注销掉，不把坏句柄塞回缓存（与同步路径一致）。
                unregister_input(&self.session, registered);
                return Err(err);
            }
        };
        let input = PendingInput::Direct {
            texture: texture_owned,
            registered,
            mapped,
        };
        match self.submit_hardware(mapped, mapped_format, bitstream_idx, force_idr, input) {
            Ok(ticket) => {
                self.last_submit_us = elapsed_us(started);
                tracing::debug!(
                    seq = ticket.seq,
                    in_flight = self.hardware_in_flight(),
                    pending = self.pending.len(),
                    submit_us = self.last_submit_us,
                    "NVENC 异步提交（GPU 纹理直通）"
                );
                Ok(ticket)
            }
            Err(err) => {
                if self.hardware_in_flight() == 0 {
                    // `submit_hardware` 失败时已释放输入：解映射并归还 `direct` 缓存。
                    tracing::warn!(
                        error = %err,
                        "NVENC 异步纹理提交失败，粘性回退同步路径"
                    );
                    self.disable_async();
                    self.submit_sync_ready(started, |this, dst| {
                        this.encode_texture_into(texture, force_idr, dst)
                    })
                } else {
                    Err(err)
                }
            }
        }
    }

    /// 非阻塞取队首一帧：`Ok(None)` = 暂无可取输出（队列为空或队首在飞帧尚未完成）。
    ///
    /// 输出按提交顺序返回；`EncodedPacket::data` 是「4 字节大端长度 + Annex B」。
    ///
    /// # Errors
    /// 锁码流/拷出失败时返回 [`WinVideoError`]（该帧仍在队列里，可稍后重试）。
    pub fn try_collect(&mut self) -> Result<Option<EncodedPacket>, WinVideoError> {
        let mut data = Vec::new();
        match self.collect_internal(Duration::ZERO, false, &mut data)? {
            Some(keyframe) => Ok(Some(EncodedPacket { data, keyframe })),
            None => Ok(None),
        }
    }

    /// 非阻塞取队首一帧并写入复用缓冲 `dst`：`Ok(Some(keyframe))` 或 `Ok(None)`。
    ///
    /// 失败时 `dst` 内容未定义（与 [`Self::encode_into`] 一致）。
    ///
    /// # Errors
    /// 同 [`Self::try_collect`]。
    pub fn try_collect_into(&mut self, dst: &mut Vec<u8>) -> Result<Option<bool>, WinVideoError> {
        self.collect_internal(Duration::ZERO, false, dst)
    }

    /// 等待并取队首一帧（最多等 `timeout`）。
    ///
    /// - 队列为空：`Ok(None)`；
    /// - 输出在 `timeout` 内就绪：`Ok(Some(packet))`；
    /// - 队首在飞帧超时：`Err(WinVideoError::Nvenc)`，**帧仍留在队列里**（可再次
    ///   `collect_one` 重试），不会永久阻塞。
    ///
    /// 等待方式是「先阻塞等该输出槽自己的完成事件置位（`WaitForSingleObject`，总上限由
    /// `timeout` 决定，推荐 [`DEFAULT_ASYNC_COLLECT_TIMEOUT`]），置位后再
    /// `nvEncLockBitstream(doNotWait = 1)` 取码流」；事件置位前绝不调用 lock（见
    /// [`Self::wait_lock_in_flight_at`]）。
    ///
    /// # Errors
    /// 超时或锁码流/拷出失败时返回 [`WinVideoError`]。
    pub fn collect_one(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<EncodedPacket>, WinVideoError> {
        let mut data = Vec::new();
        match self.collect_internal(timeout, true, &mut data)? {
            Some(keyframe) => Ok(Some(EncodedPacket { data, keyframe })),
            None => Ok(None),
        }
    }

    /// 等待并取队首一帧并写入复用缓冲 `dst`（语义同 [`Self::collect_one`]）。
    ///
    /// # Errors
    /// 同 [`Self::collect_one`]。
    pub fn collect_one_into(
        &mut self,
        timeout: Duration,
        dst: &mut Vec<u8>,
    ) -> Result<Option<bool>, WinVideoError> {
        self.collect_internal(timeout, true, dst)
    }

    /// 真正在硬件里编码、尚未锁出码流的帧数（`Ready` 帧不计）。
    fn hardware_in_flight(&self) -> usize {
        self.pending
            .iter()
            .filter(|frame| matches!(frame, PendingFrame::InFlight { .. }))
            .count()
    }

    /// 队首第一个在飞帧的下标（`Ready` 前缀之后）。
    fn first_in_flight_index(&self) -> Option<usize> {
        first_true(
            self.pending
                .iter()
                .map(|frame| matches!(frame, PendingFrame::InFlight { .. })),
        )
    }

    /// 未取输出达到上限时返回错误（不丢帧、不自动清队列）。
    fn ensure_pending_room(&self) -> Result<(), WinVideoError> {
        if self.pending.len() >= ASYNC_MAX_PENDING {
            Err(WinVideoError::Nvenc(format!(
                "未取出的编码输出已达上限 {ASYNC_MAX_PENDING} 帧，请先 collect_*"
            )))
        } else {
            Ok(())
        }
    }

    /// 释放一帧在飞帧占用的输入资源：
    /// - CPU 槽位：无需操作（是否被占由队列里不再有 `Slot(i)` 自然推导）；
    /// - 纹理直通：解映射后把（纹理引用, 注册句柄）归还 `direct` 缓存（容量淘汰旧项并注销）。
    fn release_input(&mut self, input: PendingInput) {
        if let PendingInput::Direct {
            texture,
            registered,
            mapped,
        } = input
        {
            unmap_input(&self.session, mapped);
            let key = DirectInputCache::key(&texture);
            if let Some(old) = self.direct.insert(key, texture, registered) {
                unregister_input(&self.session, old);
            }
        }
    }

    /// 找空闲 CPU 输入槽（被在飞 `Slot` 引用的槽不可复用）。
    fn free_cpu_slot_index(&self) -> Option<usize> {
        let mut used = [false; ASYNC_MAX_IN_FLIGHT];
        for frame in &self.pending {
            if let PendingFrame::InFlight {
                input: PendingInput::Slot(idx),
                ..
            } = frame
            {
                if let Some(flag) = used.get_mut(*idx) {
                    *flag = true;
                }
            }
        }
        first_free(used)
    }

    /// 找空闲输出 bitstream（被在飞帧引用的不可复用）。
    fn free_bitstream_index(&self) -> Option<usize> {
        let mut used = [false; ASYNC_MAX_IN_FLIGHT];
        for frame in &self.pending {
            if let PendingFrame::InFlight { bitstream_idx, .. } = frame {
                if let Some(flag) = used.get_mut(*bitstream_idx) {
                    *flag = true;
                }
            }
        }
        first_free(used)
    }

    /// 该纹理地址是否仍被某个在飞直通帧占用（驱动还在读它，不能重复提交/改写）。
    fn texture_in_flight(&self, key: usize) -> bool {
        self.pending.iter().any(|frame| {
            matches!(
                frame,
                PendingFrame::InFlight {
                    input: PendingInput::Direct { texture, .. },
                    ..
                } if DirectInputCache::key(texture) == key
            )
        })
    }

    /// 同步回退路径的提交：立刻同步编码并把包放进 `Ready` 队列（保序、不丢帧）。
    fn submit_sync_ready<F>(
        &mut self,
        started: Instant,
        encode: F,
    ) -> Result<EncodeTicket, WinVideoError>
    where
        F: FnOnce(&mut Self, &mut Vec<u8>) -> Result<bool, WinVideoError>,
    {
        self.ensure_pending_room()?;
        // 队列里若还有在飞异步帧（运行期回退后残留）先排空，保证同步编码插在队尾。
        self.settle_async_for_sync()?;
        let mut data = Vec::new();
        let keyframe = encode(self, &mut data)?;
        let seq = self.next_seq;
        self.next_seq = seq.wrapping_add(1);
        self.pending.push_back(PendingFrame::Ready {
            seq,
            data,
            keyframe,
        });
        self.async_submitted = self.async_submitted.saturating_add(1);
        self.last_submit_us = elapsed_us(started);
        Ok(EncodeTicket { seq })
    }

    /// 把一帧交给驱动异步编码：设置 `NV_ENC_PIC_PARAMS`（完成事件 + 独占输出
    /// bitstream + 输入映射），`nvEncEncodePicture` 成功后压入队列尾部成为 `InFlight`。
    ///
    /// 失败时不压队列、不改 `frame_idx`，并先释放 `input` 占用的资源。
    fn submit_hardware(
        &mut self,
        mapped: sys::NV_ENC_INPUT_PTR,
        mapped_format: sys::NV_ENC_BUFFER_FORMAT,
        bitstream_idx: usize,
        force_idr: bool,
        input: PendingInput,
    ) -> Result<EncodeTicket, WinVideoError> {
        let Some(encode_picture) = self.session.api().fns.nvEncEncodePicture else {
            self.release_input(input);
            return Err(WinVideoError::Nvenc(
                "驱动未导出 nvEncEncodePicture".to_owned(),
            ));
        };
        let Some(bitstream) = self
            .async_res
            .as_ref()
            .and_then(|res| res.bitstreams.get(bitstream_idx))
            .copied()
        else {
            self.release_input(input);
            return Err(WinVideoError::Nvenc(format!(
                "异步输出 bitstream #{bitstream_idx} 不存在"
            )));
        };
        // 每个输出槽配自己的完成事件（事件与 bitstream 一一对应）。
        let event_raw = self.completion_event_raw(bitstream_idx);
        if !event_raw.is_null() {
            // 该槽由本帧独占（收集前不复用）：提交前复位，清掉上一帧的置位。
            // SAFETY: 事件句柄归本编码器所有且存活。
            let _ = unsafe { ResetEvent(HANDLE(event_raw)) };
        }
        let frame_idx = self.frame_idx;
        let pic = &mut self.pic_params;
        pic.encodePicFlags = if force_idr {
            pic_flag(sys::_NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_FORCEIDR)
                | pic_flag(sys::_NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS)
        } else {
            0
        };
        pic.frameIdx = frame_idx;
        pic.inputTimeStamp = u64::from(frame_idx);
        pic.inputBuffer = mapped;
        pic.bufferFmt = mapped_format;
        pic.outputBitstream = bitstream;
        pic.completionEvent = event_raw;

        let handle = self.session.handle();
        // SAFETY: `handle` 有效；`pic` 已完整初始化且只在本次调用期间被驱动读取；
        // 输入映射/输出 bitstream/完成事件都来自本编码器且生命周期覆盖整个在飞期。
        let status = unsafe { encode_picture(handle, &raw mut *pic) };
        if !status_ok(status) {
            self.release_input(input);
            return Err(status_err("nvEncEncodePicture(async)", status));
        }
        self.frame_idx = frame_idx.wrapping_add(1);
        let seq = self.next_seq;
        self.next_seq = seq.wrapping_add(1);
        self.pending.push_back(PendingFrame::InFlight {
            seq,
            bitstream_idx,
            input,
        });
        self.async_submitted = self.async_submitted.saturating_add(1);
        Ok(EncodeTicket { seq })
    }

    /// `collect_one` / `try_collect` 共用实现（`allow_wait = false` 时只做一次非阻塞尝试）。
    fn collect_internal(
        &mut self,
        timeout: Duration,
        allow_wait: bool,
        dst: &mut Vec<u8>,
    ) -> Result<Option<bool>, WinVideoError> {
        let started = Instant::now();
        match self.pending.front() {
            Some(PendingFrame::Ready { .. }) => {
                let Some(PendingFrame::Ready {
                    seq,
                    data,
                    keyframe,
                }) = self.pending.pop_front()
                else {
                    return Ok(None);
                };
                dst.clear();
                dst.extend_from_slice(&data);
                self.last_collect_us = elapsed_us(started);
                self.async_collected = self.async_collected.saturating_add(1);
                tracing::debug!(
                    seq,
                    keyframe,
                    pending = self.pending.len(),
                    collect_us = self.last_collect_us,
                    "NVENC 异步取出已就绪输出"
                );
                // Ready 帧不产生新反馈；若此前有挂起的 QP 更新且现在在飞为空，顺手应用。
                self.flush_deferred_qp(false);
                self.restore_relaxed_intra_if_needed();
                Ok(Some(keyframe))
            }
            Some(PendingFrame::InFlight { .. }) => {
                // 队首是在飞帧时它一定是 `first_in_flight_index()`。
                let collected = if allow_wait {
                    self.wait_lock_in_flight_at(0, timeout, dst)?
                } else {
                    match self.try_lock_in_flight_at(0, dst)? {
                        Some(collected) => collected,
                        None => return Ok(None),
                    }
                };
                self.last_collect_us = elapsed_us(started);
                self.async_collected = self.async_collected.saturating_add(1);
                self.absorb_feedback(collected.feedback);
                // 应用/挂起自适应 QP 更新：必要时先把其余在飞帧排空成 Ready（保序、
                // 不丢帧）再重配置，确保 reconfigure 时没有在飞帧。
                self.flush_deferred_qp(true);
                // 关键帧已产出：若仍处于放宽 intra 状态则恢复常规上限。
                self.restore_relaxed_intra_if_needed();
                tracing::debug!(
                    seq = collected.seq,
                    in_flight = self.hardware_in_flight(),
                    pending = self.pending.len(),
                    collect_us = self.last_collect_us,
                    keyframe = collected.keyframe,
                    "NVENC 异步收集输出"
                );
                Ok(Some(collected.keyframe))
            }
            None => {
                // 队列为空：若有挂起的自适应 QP 更新（此时没有在飞帧）直接应用。
                self.flush_deferred_qp(false);
                Ok(None)
            }
        }
    }

    /// 等待并锁出 `pending[idx]` 的在飞帧（`idx` 必须指向 `InFlight`）；超时返回错误。
    ///
    /// **严格按 NVENC 编程指南的异步顺序**：先阻塞等**该输出槽自己的**完成事件置位
    /// （`WaitForSingleObject(事件, 剩余时间)`，手动重置事件查询不消费置位），事件置位后
    /// 才调用 `nvEncLockBitstream(doNotWait = 1)`。**绝不**在事件置位前反复轮询非阻塞
    /// lock：真机实测（RTX 5070 Ti / 驱动 621.24，4K H.265 大帧）在飞期间提前
    /// `nvEncLockBitstream(doNotWait=1)` 会让驱动把该输出缓冲永久留在 `LOCK_BUSY`，
    /// 之后同一会话新提交的帧也一并卡死，只能重建编码器（约 3.5 s 冻结）。
    fn wait_lock_in_flight_at(
        &mut self,
        idx: usize,
        timeout: Duration,
        dst: &mut Vec<u8>,
    ) -> Result<CollectedFrame, WinVideoError> {
        let Some(PendingFrame::InFlight { bitstream_idx, .. }) = self.pending.get(idx) else {
            return Err(WinVideoError::Nvenc(format!(
                "异步队列下标 {idx} 不是在飞帧"
            )));
        };
        let bitstream_idx = *bitstream_idx;
        let started = Instant::now();
        if let Some(event) = self.completion_event(bitstream_idx) {
            let wait_ms = wait_slice_ms(timeout);
            // SAFETY: 事件句柄归本编码器所有且存活；等待不修改驱动状态。
            if unsafe { WaitForSingleObject(event, wait_ms) } != WAIT_OBJECT_0 {
                return Err(self.async_collect_timeout(timeout));
            }
        }
        // 事件已置位：按文档此时输出可取。极端情况下驱动可见性略有滞后，短步重试至 deadline。
        loop {
            if let Some(collected) = self.try_lock_in_flight_at(idx, dst)? {
                return Ok(collected);
            }
            if started.elapsed() >= timeout {
                return Err(self.async_collect_timeout(timeout));
            }
            std::thread::sleep(ASYNC_WAIT_SLICE);
        }
    }

    /// 异步收集超时错误（帧仍留在队列里，可再次 `collect_*` 重试）。
    fn async_collect_timeout(&self, timeout: Duration) -> WinVideoError {
        WinVideoError::Nvenc(format!(
            "异步编码等待输出超时（上限 {:?}，仍在飞 {} 帧）",
            timeout,
            self.hardware_in_flight()
        ))
    }

    /// 非阻塞尝试锁出 `pending[idx]` 的在飞帧（`doNotWait = 1`）：
    /// - `Ok(None)`：完成事件尚未置位（此时**不调用** lock），或已置位但驱动尚未可见
    ///   （`LOCK_BUSY`/`ENCODER_BUSY` 或成功但空码流），队列与资源不变；
    /// - `Ok(Some(..))`：锁出成功，已弹出该条并释放输入占用；
    /// - `Err`：其他驱动错误（队列不变，帧仍在队列里可重试）。
    fn try_lock_in_flight_at(
        &mut self,
        idx: usize,
        dst: &mut Vec<u8>,
    ) -> Result<Option<CollectedFrame>, WinVideoError> {
        let (seq, bitstream_idx) = match self.pending.get(idx) {
            Some(PendingFrame::InFlight {
                seq, bitstream_idx, ..
            }) => (*seq, *bitstream_idx),
            _ => {
                return Err(WinVideoError::Nvenc(format!(
                    "异步队列下标 {idx} 不是在飞帧"
                )));
            }
        };
        let Some(bitstream) = self
            .async_res
            .as_ref()
            .and_then(|res| res.bitstreams.get(bitstream_idx))
            .copied()
        else {
            return Err(WinVideoError::Nvenc(format!(
                "异步输出 bitstream #{bitstream_idx} 不存在"
            )));
        };
        // 官方顺序：完成事件未置位就是「未就绪」，直接返回，不提前调用
        // nvEncLockBitstream（见 `wait_lock_in_flight_at` 文档：提前非阻塞 lock 会卡死输出槽）。
        if let Some(event) = self.completion_event(bitstream_idx) {
            // SAFETY: 事件句柄归本编码器所有且存活；0 ms 超时只查询不阻塞、不消费置位。
            if unsafe { WaitForSingleObject(event, 0) } != WAIT_OBJECT_0 {
                return Ok(None);
            }
        }
        let api = self.session.api();
        let lock = api
            .fns
            .nvEncLockBitstream
            .ok_or_else(|| WinVideoError::Nvenc("驱动未导出 nvEncLockBitstream".to_owned()))?;
        let unlock = api
            .fns
            .nvEncUnlockBitstream
            .ok_or_else(|| WinVideoError::Nvenc("驱动未导出 nvEncUnlockBitstream".to_owned()))?;
        let handle = self.session.handle();
        self.reset_lock_params(1);
        // `NV_ENC_LOCK_BITSTREAM.outputBitstream` 指定本次锁哪个输出缓冲（池里的哪一个）。
        self.lock_params.outputBitstream = bitstream;
        // SAFETY: `handle` 有效；`lock_params` 已完整初始化（合法版本/输出缓冲/
        // `pictureStruct`），只在本次调用期间被驱动读写；`doNotWait = 1` 时未就绪立即返回。
        let status = unsafe { lock(handle, &raw mut self.lock_params) };
        if is_lock_busy(status) {
            return Ok(None);
        }
        check(status, "nvEncLockBitstream(async)")?;
        if self.lock_params.bitstreamSizeInBytes == 0
            || self.lock_params.bitstreamBufferPtr.is_null()
        {
            // 有的驱动在未就绪时返回成功 + 空码流：视为未就绪，立即解锁后再试。
            // SAFETY: 刚刚成功锁定同一 bitstream，立即释放避免占锁。
            unsafe { unlock(handle, bitstream) };
            return Ok(None);
        }
        // 先把结果拷出来再解锁：无论成功/失败都必须解锁，否则该 bitstream 无法再次锁定。
        let result = Self::packet_from_locked(&self.lock_params, dst);
        // SAFETY: 刚刚成功锁定的同一 bitstream，且 `lock_params` 不再使用。
        unsafe { unlock(handle, bitstream) };
        let (keyframe, feedback) = result?;
        // 弹出该条并释放输入占用（直通帧在此解映射并归还 `direct` 缓存）。
        let Some(PendingFrame::InFlight { input, .. }) = self.pending.remove(idx) else {
            return Err(WinVideoError::Nvenc("异步队列在锁出期间被破坏".to_owned()));
        };
        self.release_input(input);
        Ok(Some(CollectedFrame {
            seq,
            keyframe,
            feedback,
        }))
    }

    /// 把队首第一个在飞帧收成 `Ready`（满队自动收集用；保持队列顺序）。
    fn collect_oldest_to_ready(&mut self, timeout: Duration) -> Result<(), WinVideoError> {
        let Some(idx) = self.first_in_flight_index() else {
            return Ok(());
        };
        let mut data = Vec::new();
        let collected = self.wait_lock_in_flight_at(idx, timeout, &mut data)?;
        self.absorb_feedback(collected.feedback);
        self.pending.insert(
            idx,
            PendingFrame::Ready {
                seq: collected.seq,
                data,
                keyframe: collected.keyframe,
            },
        );
        Ok(())
    }

    /// 把所有在飞帧锁出并**原地**转成 `Ready`（保持队列顺序、不丢帧）。
    ///
    /// 用于重配置前（`set_bitrate`/`set_fps`/自适应 QP/同步 API）确保会话没有在飞帧。
    /// 超时返回错误：已转成 `Ready` 的帧保留，剩余在飞帧留在队列里，可稍后重试。
    fn drain_in_flight_to_ready(&mut self, timeout: Duration) -> Result<(), WinVideoError> {
        if self.hardware_in_flight() == 0 {
            return Ok(());
        }
        let started = Instant::now();
        loop {
            let Some(idx) = self.first_in_flight_index() else {
                return Ok(());
            };
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                return Err(WinVideoError::Nvenc(format!(
                    "异步编码排空在飞帧超时（上限 {:?}，仍有 {} 帧在飞）",
                    timeout,
                    self.hardware_in_flight()
                )));
            }
            let mut data = Vec::new();
            let collected =
                self.wait_lock_in_flight_at(idx, timeout.saturating_sub(elapsed), &mut data)?;
            self.absorb_feedback(collected.feedback);
            self.pending.insert(
                idx,
                PendingFrame::Ready {
                    seq: collected.seq,
                    data,
                    keyframe: collected.keyframe,
                },
            );
        }
    }

    /// 把一帧已锁出的驱动反馈喂给自适应 QP；窗口结算出更新时记为挂起（由
    /// [`Self::flush_deferred_qp`] 在无在飞帧时应用）。
    fn absorb_feedback(&mut self, feedback: FrameFeedback) {
        if let Some(update) = self.adaptive_qp.on_frame_feedback(feedback) {
            self.deferred_qp = Some(update);
        }
    }

    /// 应用挂起的自适应 QP 更新（`nvEncReconfigureEncoder`，不重建、不插 IDR）。
    ///
    /// - 在飞为空：立即应用；
    /// - 还有在飞帧且 `allow_drain == false`：保持挂起（下一次 collect 尾部再应用）；
    /// - 还有在飞帧且 `allow_drain == true`：先把在飞帧排空成 `Ready`（保序、不丢帧，
    ///   等待上限 [`ASYNC_RECONFIG_DRAIN_TIMEOUT`]）再应用；排空超时则保持挂起。
    fn flush_deferred_qp(&mut self, allow_drain: bool) {
        if self.deferred_qp.is_none() {
            return;
        }
        if self.hardware_in_flight() > 0 {
            if !allow_drain {
                return;
            }
            if let Err(err) = self.drain_in_flight_to_ready(ASYNC_RECONFIG_DRAIN_TIMEOUT) {
                tracing::debug!(
                    error = %err,
                    "自适应 QP 重配置前在飞帧未排空，更新保持挂起"
                );
                return;
            }
        }
        let Some(update) = self.deferred_qp.take() else {
            return;
        };
        if let Err(err) = self.apply_max_qp(update.qp) {
            // 驱动拒绝重配置（少见）：保留旧上限，下一个窗口再试（与同步路径一致）。
            tracing::debug!(
                qp = update.qp,
                class = ?update.class,
                error = %err,
                "异步自适应 QP 重配置失败，保留旧上限"
            );
        }
    }

    /// 重配置前清场：排空在飞异步帧（保序转 `Ready`）并丢弃基于旧参数的挂起 QP 更新。
    fn drain_async_for_reconfigure(&mut self) -> Result<(), WinVideoError> {
        self.drain_in_flight_to_ready(ASYNC_RECONFIG_DRAIN_TIMEOUT)?;
        // 新码率/帧率会重置 AdaptiveQp 窗口；旧参数下算出的挂起 QP 不再适用。
        self.deferred_qp = None;
        Ok(())
    }

    /// 同步 API 入口：先把在飞异步帧收成 `Ready`（保序、不丢帧），再应用挂起 QP。
    fn settle_async_for_sync(&mut self) -> Result<(), WinVideoError> {
        if self.hardware_in_flight() > 0 {
            self.drain_in_flight_to_ready(ASYNC_RECONFIG_DRAIN_TIMEOUT)?;
        }
        self.flush_deferred_qp(false);
        Ok(())
    }

    /// 运行期粘性回退：关闭异步（不再尝试），记录一次 warn；资源保留到 `Drop` 注销。
    fn disable_async(&mut self) {
        if self.async_enabled {
            self.async_enabled = false;
            self.fell_back = true;
            tracing::warn!(
                "NVENC 异步编码运行期失败：粘性回退同步路径（事件与缓冲池保留到 Drop 注销；重建编码器后才会再试异步）"
            );
        }
    }

    fn reconfigure(&mut self) -> Result<(), WinVideoError> {
        let reconfigure = self
            .session
            .api()
            .fns
            .nvEncReconfigureEncoder
            .ok_or_else(|| WinVideoError::Nvenc("驱动未导出 nvEncReconfigureEncoder".to_owned()))?;

        let mut params: sys::NV_ENC_RECONFIGURE_PARAMS = unsafe { std::mem::zeroed() };
        params.version = sys::NV_ENC_RECONFIGURE_PARAMS_VER;
        params.reInitEncodeParams = self.init;
        params.reInitEncodeParams.encodeConfig = &raw mut self.config;
        // 关键：不复位、不强制 IDR——QoS 闭环每秒改一次，插 IDR 会制造带宽尖峰。
        params.set_resetEncoder(0);
        params.set_forceIDR(0);

        // SAFETY: 会话句柄有效；params 指向本栈帧，encodeConfig 指向结构体内部
        // 的稳定字段。
        let status = unsafe { reconfigure(self.session.handle(), &raw mut params) };
        check(status, "nvEncReconfigureEncoder")
    }
}

impl Drop for NvencEncoder<'_> {
    fn drop(&mut self) {
        // 异步在飞帧必须先收尾（锁出 + 解锁），再解映射/注销输入与销毁 bitstream；
        // 限时等待，超时只记录 warn 并继续清理（编码器随后由会话销毁兜底）。
        if self.hardware_in_flight() > 0 {
            if let Err(err) = self.drain_in_flight_to_ready(ASYNC_DROP_DRAIN_TIMEOUT) {
                tracing::warn!(
                    error = %err,
                    in_flight = self.hardware_in_flight(),
                    "NVENC Drop 时在飞帧未在限时内完成，继续清理异步资源"
                );
            }
        }
        self.pending.clear();
        // 异步资源：注销完成事件 → 关事件句柄 → 销毁 bitstream 池 → 解映射/注销输入槽。
        // `shutdown` 幂等（`AsyncResources::drop` 再调用时无操作），且早于会话销毁。
        if let Some(mut res) = self.async_res.take() {
            res.shutdown();
        }
        unmap_input(&self.session, self.mapped);
        self.mapped = ptr::null_mut();
        unregister_input(&self.session, self.registered);
        self.registered = ptr::null_mut();
        // 直通缓存：**先注销再放掉纹理引用**。顺序不能反——纹理一旦先释放，
        // 注销的就不再是一块有效资源。异步直通帧的注册在 `collect` 后已归还缓存
        // （或在 `Drop` 的排空里归还），这里统一注销剩余项。
        for (_, registered) in self.direct.drain() {
            unregister_input(&self.session, registered);
        }
        destroy_bitstream(&self.session, self.bitstream);
        self.bitstream = ptr::null_mut();
        // 纹理 / 设备 / 上下文随字段析构；编码器句柄由 `NvencSession::drop` 销毁，
        // 它在 `Drop::drop` 返回后才真正销毁——所以上面所有 NVENC 调用都在会话存活时完成。
    }
}

/// 把 NVENC 的 pic flag 枚举转成 `u32` 位掩码。
#[expect(
    clippy::cast_sign_loss,
    reason = "NVENC pic flag 枚举值均为非负的位掩码"
)]
fn pic_flag(flag: sys::_NV_ENC_PIC_FLAGS) -> u32 {
    flag as i32 as u32
}

#[cfg(test)]
mod tests {
    use super::{
        classify_content, estimate_initial_qp, first_free, first_true, frame_stats_from_counts,
        intra_refresh_frames, is_lock_busy, next_qp_for_class, parse_async_switch,
        parse_content_adapt, slow_link_wants_relaxed_idr, startup_relaxed_intra_qp, sys,
        vbr_average, vbv_size, wait_slice_ms, window_ratio, write_packet, AdaptiveQp, ContentClass,
        FrameFeedback, FrameStats, LruCache, MotionSummary, QpUpdate, ADAPTIVE_QP_CAP,
        ASYNC_MAX_IN_FLIGHT, ASYNC_MAX_PENDING, ASYNC_WAIT_SLICE, CONTENT_STATIC_MV_MAX,
        CONTENT_TEXT_MV_MAX, CONTENT_TEXT_RATIO_MAX_PERMILLE, DEFAULT_ASYNC_COLLECT_TIMEOUT,
        INTRA_REFRESH_SECONDS, RATIO_OVER_PERMILLE, RATIO_UNDER_PERMILLE,
        RATIO_VERY_UNDER_PERMILLE, TEXT_QP_CAP_ABOVE_FLOOR, VBV_BITS_PER_PIXEL, VBV_BURST_PERMILLE,
        VBV_FRAMES,
    };
    use crate::WinVideoError;

    /// Intra refresh 的周期按「秒 × fps」算；刷新跨度的帧数必须 ≥1 且不除零。
    #[test]
    fn intra_refresh_period_covers_seconds_at_any_fps() {
        assert_eq!(intra_refresh_frames(60), 60 * INTRA_REFRESH_SECONDS);
        assert_eq!(intra_refresh_frames(30), 30 * INTRA_REFRESH_SECONDS);
        assert_eq!(
            intra_refresh_frames(0),
            INTRA_REFRESH_SECONDS,
            "fps=0 按 1 处理"
        );
        // 极大 fps 走饱和乘法，不溢出。
        assert!(intra_refresh_frames(u32::MAX) > 0);
    }

    /// VBV 取「六帧码率」与 `min(每像素 2 位, 0.10 秒码率)` 的较大者。
    #[test]
    fn vbv_size_gives_keyframes_headroom() {
        // 10 Mbps @ 30fps、640×360：六帧 1_999_998 位 > 每像素额度 460_800 位。
        assert_eq!(vbv_size(10_000_000, 30, 640, 360), 1_999_998);
        // 2 Mbps @ 15fps、640×360：六帧 799_998 位 > 460_800 位。
        assert_eq!(vbv_size(2_000_000, 15, 640, 360), 799_998);
        // 1080p、2 Mbps/15fps：100 ms 码率 200_000 位被六帧 799_998 位盖过 → 仍是六帧。
        assert_eq!(vbv_size(2_000_000, 15, 1920, 1080), 799_998);
        // 4K、60 Mbps/60fps：六帧与 100 ms 码率同为 6 Mbit → 750 KB（不再是旧的 2 MB 单帧）。
        assert_eq!(vbv_size(60_000_000, 60, 3840, 2160), 6_000_000);
        assert_eq!(VBV_FRAMES, 6);
        assert_eq!(VBV_BITS_PER_PIXEL, 2);
        assert_eq!(VBV_BURST_PERMILLE, 100);
    }

    /// 单帧预算的**时间上界**：单帧不得吃掉超过 100 ms（或六帧）的链路时间。
    #[test]
    fn vbv_size_caps_single_frame_to_a_burst_window() {
        // 1080p/30fps/10 Mbps：六帧 1_999_998 位（≈250 KB）> 100 ms 的 1_000_000 位。
        assert_eq!(vbv_size(10_000_000, 30, 1920, 1080), 1_999_998);
        assert_eq!(vbv_size(10_000_000, 30, 1920, 1080) / 8, 249_999);
        // 2 Mbps 档（1080p/30fps）：六帧 399_996 位封顶 → 50 KB。
        assert_eq!(vbv_size(2_000_000, 30, 1920, 1080), 399_996);
        // 4K/60fps/40 Mbps：六帧 = 100 ms = 4 Mbit → 500 KB。
        assert_eq!(vbv_size(40_000_000, 60, 3840, 2160), 4_000_000);
        // 4K/120fps/60 Mbps：六帧（50 ms）= 3 Mbit 低于 100 ms 码率 6 Mbit → 750 KB。
        assert_eq!(vbv_size(60_000_000, 120, 3840, 2160), 6_000_000);
        // 4K/60fps/10 Mbps：六帧 = 100 ms = 1 Mbit → 125 KB。
        assert_eq!(vbv_size(10_000_000, 60, 3840, 2160), 1_000_000);
    }

    /// 关键回归：整页重绘的单帧有界，4K60 不再允许 2 MB 单帧砸进链路。
    ///
    /// 代价是极端整屏变化时首帧需要更高 QP（清晰度由自适应 QP 在几个 60 ms 窗口内收敛，
    /// 而不是让 2 MB 单帧把 60 Mbps 链路堵 276 ms 并触发编码预算连跳帧）。
    #[test]
    fn vbv_size_bounds_full_page_repaint_frame() {
        // 60 Mbps @ 60fps、4K：6 Mbit = 750 KB = 100 ms 链路时间。
        let budget = vbv_size(60_000_000, 60, 3840, 2160);
        assert_eq!(budget / 8, 750_000);
        // 4K 40 Mbps：封到 100 ms = 500 KB。
        assert_eq!(vbv_size(40_000_000, 60, 3840, 2160) / 8, 500_000);
        // 低带宽（4.8 Mbps，4K60）：六帧 480_000 位 = 60 KB（与 100 ms 码率 480_000 位相同）。
        assert_eq!(vbv_size(4_800_000, 60, 3840, 2160), 480_000);
        // 1080p/10 Mbps/60fps：六帧 1_000_000 位 = 125 KB。
        assert_eq!(vbv_size(10_000_000, 60, 1920, 1080), 1_000_000);
        // 任何率下 VBV 不超过「六帧码率」与「2 bit/px」的较大者（不会无限放大单帧）。
        for (bps, fps) in [(60_000_000u32, 60u32), (120_000_000, 120), (40_000_000, 30)] {
            let frames = (bps / fps) * VBV_FRAMES;
            let pixels = 1920 * 1080 * VBV_BITS_PER_PIXEL;
            assert!(vbv_size(bps, fps, 1920, 1080) <= frames.max(pixels));
        }
    }

    /// 帧率为 0 时按 1 处理（不除零），极小码率也不返回 0。
    #[test]
    fn vbv_size_guards_zero() {
        assert_eq!(vbv_size(1, 0, 0, 0), 6);
        assert_eq!(vbv_size(0, 30, 0, 0), 1);
        // 极大值走饱和乘法，不 panic。
        assert!(vbv_size(u32::MAX, 1, u32::MAX, u32::MAX) > 0);
    }

    /// 首帧 IDR 放宽 QP：≤1080p 不放宽；>1080p 放到 48（且不低于 `base+2`、封顶 51）。
    #[test]
    fn startup_relaxed_intra_qp_only_for_above_1080p() {
        assert_eq!(startup_relaxed_intra_qp(1920, 1080, 20), None);
        assert_eq!(startup_relaxed_intra_qp(1280, 720, 20), None);
        assert_eq!(startup_relaxed_intra_qp(3840, 2160, 20), Some(48));
        assert_eq!(startup_relaxed_intra_qp(2560, 1440, 20), Some(48));
        // base_qp 被调高时放宽值随之抬升并封顶 51；仍高于常规 intra（base - 2）。
        assert_eq!(startup_relaxed_intra_qp(3840, 2160, 46), Some(48));
        assert_eq!(startup_relaxed_intra_qp(3840, 2160, 50), Some(51));
        assert_eq!(startup_relaxed_intra_qp(3840, 2160, 51), Some(51));
        // 极端 base_qp 也不会返回高于 51 的 QP。
        assert!(startup_relaxed_intra_qp(7680, 4320, 51).is_some_and(|qp| qp <= 51));
    }

    /// 慢链路关键帧预算：300 ms 码率预算 < 2 bit/px × 像素数时要求放宽 intra QP。
    #[test]
    fn slow_link_keyframe_budget_boundaries() {
        // 4K：60 Mbps（300 ms = 18 Mbit ≥ 16.59 Mbit）不放宽；40 / 20 / 10 Mbps 放宽。
        assert!(!slow_link_wants_relaxed_idr(60_000_000, 3840, 2160));
        assert!(slow_link_wants_relaxed_idr(40_000_000, 3840, 2160));
        assert!(slow_link_wants_relaxed_idr(20_000_000, 3840, 2160));
        assert!(slow_link_wants_relaxed_idr(10_000_000, 3840, 2160));
        assert!(slow_link_wants_relaxed_idr(4_000_000, 3840, 2160));
        // 1080p（估计 4.15 Mbit）：预算 300 ms × 码率，14 Mbps（4.2 Mbit）够用不再放宽，
        // 12 Mbps 及以下不够（实际是否放宽还受 >1080p 几何门槛约束，见 `startup_relaxed_intra_qp`）。
        assert!(!slow_link_wants_relaxed_idr(14_000_000, 1920, 1080));
        assert!(slow_link_wants_relaxed_idr(12_000_000, 1920, 1080));
        assert!(slow_link_wants_relaxed_idr(10_000_000, 1920, 1080));
    }

    #[test]
    fn vbr_average_is_seventy_percent_of_peak() {
        assert_eq!(vbr_average(10_000_000), 7_000_000);
        assert_eq!(vbr_average(2_000_000), 1_400_000);
        // 均值必须严格小于峰值，否则 VBR 退化成 CBR（远程桌面静止时仍灌满上行）。
        for peak in [2_000_000, 6_000_000, 10_000_000] {
            assert!(vbr_average(peak) < peak);
        }
        // 极小码率也不能算出 0：NVENC 会拒绝 0 码率。
        assert_eq!(vbr_average(1), 1);
        assert_eq!(vbr_average(0), 1);
        // 极大值走饱和乘法，不 panic。
        assert!(vbr_average(u32::MAX) > 0);
    }

    /// 直通注册缓存的**淘汰顺序**：命中刷新最近使用、满容量淘汰最久未使用。
    ///
    /// 顺序错了会注销一张仍在使用中的注册（画面直接坏掉）或泄漏注册，
    /// 而这条路径在本机无法真机验证，只能靠这里的机械锁。
    #[test]
    fn lru_cache_evicts_least_recently_used() {
        let mut cache = LruCache::new(2);
        assert_eq!(cache.insert(1, "a"), None);
        assert_eq!(cache.insert(2, "b"), None);
        // 命中 1：顺序变成 1（最近）→ 2（最久）。
        assert_eq!(cache.get_mut(1), Some(&mut "a"));
        // 插入 3 必须淘汰 2，而不是 1。
        assert_eq!(cache.insert(3, "c"), Some("b"));
        assert!(cache.get_mut(2).is_none(), "被淘汰的键不能再命中");
        assert_eq!(cache.get_mut(1), Some(&mut "a"));
        assert_eq!(cache.get_mut(3), Some(&mut "c"));
    }

    /// 同键重复插入必须把旧值交回调用方注销（不能静默丢弃句柄）。
    #[test]
    fn lru_cache_same_key_returns_old_value() {
        let mut cache = LruCache::new(4);
        assert_eq!(cache.insert(7, 10_u32), None);
        assert_eq!(cache.insert(7, 20_u32), Some(10));
        assert_eq!(cache.get_mut(7), Some(&mut 20));
    }

    /// 容量为 0 会被抬到 1（一个键都不缓存等于每帧重新注册）。
    #[test]
    fn lru_cache_capacity_is_at_least_one() {
        let mut cache = LruCache::new(0);
        assert_eq!(cache.insert(1, "a"), None);
        assert_eq!(cache.insert(2, "b"), Some("a"));
        assert_eq!(cache.get_mut(2), Some(&mut "b"));
    }

    /// `remove` / `drain` 必须真的把值交出来（`Drop` 靠 `drain` 逐个注销）。
    #[test]
    fn lru_cache_remove_and_drain_return_values() {
        let mut cache = LruCache::new(4);
        cache.insert(1, "a");
        cache.insert(2, "b");
        cache.insert(3, "c");
        assert_eq!(cache.remove(2), Some("b"));
        assert_eq!(cache.remove(2), None);
        let mut drained = cache.drain();
        drained.sort_unstable();
        assert_eq!(drained, vec!["a", "c"]);
        assert!(cache.get_mut(1).is_none(), "drain 之后表必须为空");
    }

    /// 低 bpp 目标（慢上行）起步就抬 QP，避免首帧按 QP 20 编出巨帧灌满链路；
    /// 高 bpp 目标（40 Mbps 档位）仍从画质地板 20 起步。
    #[test]
    fn initial_qp_scales_with_target_bpp() {
        // 4K60 40 Mbps：bpp ≈ 0.08 → 地板 20。
        assert_eq!(estimate_initial_qp(40_000_000, 60, 3840, 2160, 20, 46), 20);
        // 4K60 12 Mbps：bpp ≈ 0.024 → 20 + 8×log2(2.5) ≈ 31。
        let q12 = estimate_initial_qp(12_000_000, 60, 3840, 2160, 20, 46);
        assert!((30..=33).contains(&q12), "实际 {q12}");
        // 4K60 4 Mbps：bpp ≈ 0.008 → 20 + 8×log2(7.5) ≈ 43。
        let q4 = estimate_initial_qp(4_000_000, 60, 3840, 2160, 20, 46);
        assert!((40..=46).contains(&q4), "实际 {q4}");
    }

    /// 高熵内容持续超预算：QP 上限按 +3 阶梯放宽，封顶 `ADAPTIVE_QP_CAP`。
    #[test]
    fn adaptive_qp_raises_when_frames_exceed_budget() {
        // 24 Mbps 峰值、60 fps：均值预算 = 24M × 0.7 / 8 / 60 ≈ 35 KB/帧。
        // 4K60 全屏视频在 QP 20 下实测 ~162 KB/帧 → 远超 1.25×，连续放宽。
        let mut aqp = AdaptiveQp::new(24_000_000, 60, 20, ADAPTIVE_QP_CAP, 20);
        assert_eq!(aqp.current_qp(), 20);
        let mut raises = Vec::new();
        for _ in 0..(10 * 15) {
            if let Some(qp) = aqp.on_frame(162_000) {
                raises.push(qp);
            }
        }
        assert_eq!(
            raises[..3],
            [26, 32, 38],
            "严重超预算（>2.5×）按每窗 +6 快升"
        );
        assert_eq!(
            raises.last().copied(),
            Some(ADAPTIVE_QP_CAP),
            "封顶在硬上限"
        );
    }

    /// 低熵内容（静止/打字）：超预算后要连续安静窗口才回落，但绝不跌破画质地板。
    #[test]
    fn adaptive_qp_recovers_toward_floor_but_never_below() {
        let mut aqp = AdaptiveQp::new(24_000_000, 60, 20, ADAPTIVE_QP_CAP, 20);
        // 先推到上限（每个 60 ms 快窗 3 帧 +3）。
        for _ in 0..(10 * 15) {
            aqp.on_frame(162_000);
        }
        assert_eq!(aqp.current_qp(), ADAPTIVE_QP_CAP);
        // 静止画面每帧 2 KB（远低于预算）：真正静止只用连续 2 个窗口就回画质地板
        // （快窗 3 帧 + 首个常规窗 15 帧 = 第 18 帧）。
        for _ in 0..17 {
            assert_eq!(aqp.on_frame(2_000), None, "静止窗口未满前不得回落");
        }
        assert_eq!(
            aqp.on_frame(2_000),
            Some(20),
            "连续 2 个真正静止窗口后回落到画质地板"
        );
        assert_eq!(aqp.current_qp(), 20);
        // 已在地板时继续低熵不再产出调整。
        for _ in 0..(2 * 15) {
            assert_eq!(aqp.on_frame(2_000), None);
        }
    }

    /// 中间地带（预算 0.6–1.25×）保持不动；窗口内未满不调整；码率/帧率变更重置窗口预算。
    #[test]
    fn adaptive_qp_holds_when_within_band_and_tracks_rate() {
        let mut aqp = AdaptiveQp::new(24_000_000, 60, 20, ADAPTIVE_QP_CAP, 20);
        // 预算 ~35 KB/帧，取 35 KB（落在中间带）。
        for _ in 0..(4 * 15) {
            assert_eq!(aqp.on_frame(35_000), None);
        }
        assert_eq!(aqp.current_qp(), 20);
        // 码率降到 8 Mbps（预算 ~11.7 KB/帧）：35 KB 超过 1.25× → 放宽。
        // 砍码率后进入快窗（60 ms ≈ 3 帧 @60fps）：前 2 帧不满窗不调整，第 3 帧放宽到 23。
        aqp.set_peak_bps(8_000_000);
        assert_eq!(aqp.on_frame(35_000), None);
        assert_eq!(aqp.on_frame(35_000), None);
        assert_eq!(aqp.on_frame(35_000), Some(26), "严重超预算按 60 ms 快窗 +6");
        // 连续低熵帧（真正静止）：快窗 3 帧 + 常规窗 15 帧 = 第 18 帧回地板。
        let mut quiet = Vec::new();
        for _ in 0..17 {
            quiet.push(aqp.on_frame(10));
        }
        assert!(
            quiet.iter().all(Option::is_none),
            "静止窗口未满不降档：{quiet:?}"
        );
        assert_eq!(aqp.on_frame(10), Some(20));
        // 未满一个常规窗口（fps=60 → 15 帧）不调整。
        aqp.set_fps(60);
        for _ in 0..14 {
            assert_eq!(aqp.on_frame(10), None);
        }
    }

    fn stats_feedback(bytes: usize, mv_abs: u64) -> FrameFeedback {
        FrameFeedback {
            bytes,
            stats: Some(FrameStats { mv_abs }),
        }
    }

    /// 内容自适应开关解析：缺省/空/非法一律启用；0/off/false 关闭（容忍空白与大小写）。
    #[test]
    fn content_adapt_switch_parsing() {
        assert!(parse_content_adapt(None));
        assert!(parse_content_adapt(Some("")));
        assert!(parse_content_adapt(Some("1")));
        assert!(parse_content_adapt(Some("on")));
        assert!(parse_content_adapt(Some("maybe")));
        assert!(!parse_content_adapt(Some("0")));
        assert!(!parse_content_adapt(Some(" 0 ")));
        assert!(!parse_content_adapt(Some("off")));
        assert!(!parse_content_adapt(Some("OFF")));
        assert!(!parse_content_adapt(Some("false")));
        assert!(!parse_content_adapt(Some("False")));
    }

    /// 窗口比值取整边界与旧交叉相乘判定完全等价：`>` 用 ceil、`<` 用 floor。
    #[test]
    fn window_ratio_matches_legacy_cross_multiplication_at_boundaries() {
        // avg = 10M × 0.7 = 7_000_000，fps = 10，frames = 1：
        // 比值(千分比) = bytes × 8 × fps × 1000 / avg = bytes × 80_000 / 7_000_000。
        let (avg, fps, frames) = (7_000_000_u32, 10_u32, 1_u32);
        let old_over = |bytes: u64| -> bool {
            u128::from(bytes) * 8 * u128::from(fps) * 4 > u128::from(avg) * u128::from(frames) * 5
        };
        // 恰好 1.25×：109_375 字节。旧判定不算超，ceil 也是 1250 → 不超。
        let exact_over = 109_375;
        assert_eq!(window_ratio(exact_over, frames, fps, avg), (1250, 1250));
        assert!(!old_over(exact_over));
        assert!(window_ratio(exact_over, frames, fps, avg).1 <= RATIO_OVER_PERMILLE);
        // 多 1 字节：比值 1250.01‰ → floor 1250、ceil 1251；旧判定算超。
        assert_eq!(window_ratio(exact_over + 1, frames, fps, avg), (1250, 1251));
        assert!(old_over(exact_over + 1));
        assert!(window_ratio(exact_over + 1, frames, fps, avg).1 > RATIO_OVER_PERMILLE);
        // 恰好 0.5×（43_750 字节）：floor 500 → 不算欠；少 1 字节 floor 499 → 欠。
        assert_eq!(window_ratio(43_750, frames, fps, avg).0, 500);
        assert!(window_ratio(43_750, frames, fps, avg).0 >= RATIO_UNDER_PERMILLE);
        assert_eq!(window_ratio(43_749, frames, fps, avg).0, 499);
        assert!(window_ratio(43_749, frames, fps, avg).0 < RATIO_UNDER_PERMILLE);
        // 恰好 0.25×（21_875 字节）：floor 250；少 1 字节 floor 249 → 远低于预算。
        assert_eq!(window_ratio(21_875, frames, fps, avg).0, 250);
        assert!(window_ratio(21_875, frames, fps, avg).0 >= RATIO_VERY_UNDER_PERMILLE);
        assert_eq!(window_ratio(21_874, frames, fps, avg).0, 249);
        assert!(window_ratio(21_874, frames, fps, avg).0 < RATIO_VERY_UNDER_PERMILLE);
        // 除零保护：fps=0 → 分子为 0；avg=0/frames=0 → 分母抬到 1，不 panic。
        assert_eq!(window_ratio(1_000, 0, 0, 0), (0, 0));
        assert_eq!(window_ratio(1_000, 1, 60, 0), (480_000_000, 480_000_000));
    }

    /// 三类内容的分类边界（纯函数）：静止、文本/UI、高熵，以及无统计时的退化。
    #[test]
    fn content_classification_covers_three_classes() {
        // 远低于预算（< 0.25×）：不管有没有统计都是静止。
        assert_eq!(
            classify_content((249, 250), MotionSummary::default()),
            ContentClass::Static
        );
        // 无统计：非静止一律高熵（与旧逻辑等价）。
        assert_eq!(
            classify_content((250, 250), MotionSummary::default()),
            ContentClass::HighEntropy
        );
        assert_eq!(
            classify_content((1300, 1301), MotionSummary::default()),
            ContentClass::HighEntropy
        );
        // 欠预算（0.25–0.5×）+ 平均运动 ≤ 1（1/4 像素单位）：准静止。
        let still = MotionSummary {
            samples: 4,
            mv_abs_sum: 4,
        };
        assert_eq!(still.avg_mv_abs(), CONTENT_STATIC_MV_MAX);
        assert_eq!(classify_content((400, 400), still), ContentClass::Static);
        // 同一比值但平均运动 = 2：不再算静止，落进取稳的文本/UI 类。
        let tiny_motion = MotionSummary {
            samples: 4,
            mv_abs_sum: 8,
        };
        assert_eq!(tiny_motion.avg_mv_abs(), 2);
        assert_eq!(
            classify_content((400, 400), tiny_motion),
            ContentClass::TextUi
        );
        // 文本/UI 上界：比值 ≤ 1.5× 且平均运动 ≤ 4。
        let text = MotionSummary {
            samples: 3,
            mv_abs_sum: 12,
        };
        assert_eq!(text.avg_mv_abs(), CONTENT_TEXT_MV_MAX);
        assert_eq!(classify_content((1400, 1401), text), ContentClass::TextUi);
        assert_eq!(classify_content((1500, 1500), text), ContentClass::TextUi);
        assert_eq!(
            CONTENT_TEXT_RATIO_MAX_PERMILLE, 1500,
            "文本/UI 的比值上界是 1.5×"
        );
        // 超过 1.5× 或平均运动 > 4：高熵。
        assert_eq!(
            classify_content((1501, 1502), text),
            ContentClass::HighEntropy
        );
        let moving = MotionSummary {
            samples: 3,
            mv_abs_sum: 15,
        };
        assert_eq!(moving.avg_mv_abs(), 5);
        assert_eq!(
            classify_content((1400, 1401), moving),
            ContentClass::HighEntropy
        );
    }

    /// 各类别的 QP 策略表：静止回地板；文本 +1/窗、封顶 base+12、欠预算直接回地板；
    /// 高熵 +3/-4/地板；任何输入都不越出 `[base, hard_cap]`。
    #[test]
    fn next_qp_policy_per_content_class() {
        let (base, hard) = (20, 46);
        // 静止：任何比值/当前值都直接回地板。
        assert_eq!(
            next_qp_for_class(ContentClass::Static, (400, 400), 44, base, hard),
            base
        );
        assert_eq!(
            next_qp_for_class(ContentClass::Static, (900, 900), 44, base, hard),
            base
        );
        // 文本：超预算 +1；封顶 base + 12 = 32；中间带不动；欠预算直接回地板。
        assert_eq!(
            next_qp_for_class(ContentClass::TextUi, (1300, 1301), 20, base, hard),
            21
        );
        assert_eq!(
            next_qp_for_class(ContentClass::TextUi, (1300, 1301), 31, base, hard),
            32
        );
        assert_eq!(
            next_qp_for_class(ContentClass::TextUi, (1300, 1301), 32, base, hard),
            32
        );
        assert_eq!(
            next_qp_for_class(ContentClass::TextUi, (1000, 1000), 27, base, hard),
            27
        );
        assert_eq!(
            next_qp_for_class(ContentClass::TextUi, (499, 500), 32, base, hard),
            20
        );
        // 高熵：+3 封顶 46；欠预算 -4 不破地板；中间带不动；远低于预算回地板。
        assert_eq!(
            next_qp_for_class(ContentClass::HighEntropy, (1300, 1301), 20, base, hard),
            23
        );
        assert_eq!(
            next_qp_for_class(ContentClass::HighEntropy, (1300, 1301), 44, base, hard),
            46
        );
        assert_eq!(
            next_qp_for_class(ContentClass::HighEntropy, (1300, 1301), 46, base, hard),
            46
        );
        assert_eq!(
            next_qp_for_class(ContentClass::HighEntropy, (300, 300), 20, base, hard),
            20
        );
        assert_eq!(
            next_qp_for_class(ContentClass::HighEntropy, (300, 300), 40, base, hard),
            36
        );
        assert_eq!(
            next_qp_for_class(ContentClass::HighEntropy, (1000, 1000), 30, base, hard),
            30
        );
        assert_eq!(
            next_qp_for_class(ContentClass::HighEntropy, (100, 100), 46, base, hard),
            20
        );
        // 比值恰在 1.25×（ceil = 1250）不算超预算。
        assert_eq!(
            next_qp_for_class(ContentClass::HighEntropy, (1250, 1250), 20, base, hard),
            20
        );
        // 归位夹紧：current 越界也被拉回 [base, hard]。
        assert_eq!(
            next_qp_for_class(ContentClass::HighEntropy, (1000, 1000), 99, base, hard),
            hard
        );
        assert_eq!(
            next_qp_for_class(ContentClass::TextUi, (1000, 1000), 5, base, hard),
            base
        );
    }

    /// 高熵（运动画面）轨迹：4K60 高码率超预算 → 每 60 ms 快窗 +3，1 秒内 20→29，
    /// 继续升到硬上限 46 后不再变化。
    #[test]
    fn content_adapt_high_entropy_climbs_fast_and_caps_at_hard_limit() {
        let mut aqp = AdaptiveQp::new(24_000_000, 60, 20, ADAPTIVE_QP_CAP, 20);
        // 35 KB/帧预算下 162 KB/帧（4.6× 超）+ 平均运动 60 → 高熵。
        let mut raises = Vec::new();
        let mut frames_used = 0_u32;
        for _ in 0..(10 * 60) {
            frames_used += 1;
            if let Some(update) = aqp.on_frame_feedback(stats_feedback(162_000, 60)) {
                assert_eq!(update.class, ContentClass::HighEntropy);
                raises.push((frames_used, update.qp));
            }
        }
        let first_three: Vec<u32> = raises.iter().take(3).map(|&(_, qp)| qp).collect();
        assert_eq!(first_three, [26, 32, 38]);
        assert!(
            raises[2].0 <= 60,
            "60 fps 下 1 秒内必须到 29，实际用了 {} 帧",
            raises[2].0
        );
        assert_eq!(
            raises.last().copied().map(|(_, qp)| qp),
            Some(ADAPTIVE_QP_CAP)
        );
        assert_eq!(aqp.current_qp(), ADAPTIVE_QP_CAP);
        // 到达上限后继续超预算 3 秒（180 帧）不再产生更新。
        for _ in 0..180 {
            assert_eq!(aqp.on_frame_feedback(stats_feedback(162_000, 60)), None);
        }
        assert_eq!(aqp.current_qp(), ADAPTIVE_QP_CAP);
    }

    /// 文本/UI 轨迹：低运动 + 超预算 1.37× → 每窗只 +1，封顶收紧到 base+12 = 32；
    /// 欠预算后需要连续安静窗口才回地板；回落时 QP 不会在切换间隙被保活帧打回 20。
    #[test]
    fn content_adapt_text_ui_raises_slowly_is_capped_and_recovers_after_holdoff() {
        let mut aqp = AdaptiveQp::new(24_000_000, 60, 20, ADAPTIVE_QP_CAP, 20);
        // 48 KB/帧 ÷ 35 KB/帧预算 = 1.37×（≤1.5×）且运动 0 → 文本/UI；快窗 3 帧。
        let mut raises = Vec::new();
        for _ in 0..(20 * 3) {
            if let Some(update) = aqp.on_frame_feedback(stats_feedback(48_000, 0)) {
                assert_eq!(update.class, ContentClass::TextUi);
                raises.push(update.qp);
            }
        }
        assert_eq!(&raises[..3], &[21, 22, 23], "文本类每窗只升 1 档");
        let expected_cap = 20 + TEXT_QP_CAP_ABOVE_FLOOR;
        assert_eq!(raises.last().copied(), Some(expected_cap));
        assert_eq!(aqp.current_qp(), expected_cap);
        assert!(
            expected_cap < ADAPTIVE_QP_CAP,
            "文本类的 QP 上限应低于高熵硬上限"
        );
        assert_eq!(
            raises.len(),
            (expected_cap - 20) as usize,
            "到达收紧上限后不再升"
        );
        // 欠预算（10 KB/帧 ÷ 35 KB = 0.29×，运动 2 → TextUi）：前 47 帧是冷却窗口（保持），
        // 第 4 个安静窗口（第 48 帧）才回地板。
        for index in 0..47 {
            assert_eq!(
                aqp.on_frame_feedback(stats_feedback(10_000, 2)),
                None,
                "冷却窗口 {index} 不应降档"
            );
        }
        let recovered = aqp.on_frame_feedback(stats_feedback(10_000, 2));
        assert_eq!(
            recovered,
            Some(QpUpdate {
                qp: 20,
                class: ContentClass::TextUi
            })
        );
        assert_eq!(aqp.current_qp(), 20);
        // 已在地板后继续低码率文本帧不再产生更新（不越界到地板以下）。
        for _ in 0..(4 * 15) {
            assert_eq!(aqp.on_frame_feedback(stats_feedback(10_000, 2)), None);
        }
        assert_eq!(aqp.current_qp(), 20);
    }

    /// 准静止（欠预算 + 平均运动 ≈0）：内容自适应在连续安静窗口后直接回地板；
    /// 关闭开关（`RUST_TUNNEL_NVENC_CONTENT_ADAPT=0` 等价）时退回 -4 阶梯。
    #[test]
    fn content_adapt_static_recovers_after_holdoff_legacy_steps_by_four() {
        let start = |enabled: bool| {
            AdaptiveQp::new(24_000_000, 60, 20, ADAPTIVE_QP_CAP, 40).with_content_adapt(enabled)
        };
        // 15 KB/帧 ÷ 35 KB = 0.43×（落在 0.25–0.5× 的「欠预算」带）。返回该段里**最后一次**
        // 触发过的调整（真正静止时会更早回地板，之后不再产出调整）。
        let feed_quiet = |aqp: &mut AdaptiveQp, bytes: usize, mv: u64| {
            let mut last = None;
            for _ in 0..48 {
                if let Some(update) = aqp.on_frame_feedback(stats_feedback(bytes, mv)) {
                    last = Some(update.qp);
                }
            }
            last
        };
        let mut adapt = start(true);
        let mut legacy = start(false);
        // 真实静止保活帧是 0.5–4 KB（窗口均值 ≤4 KiB 才算连续静止）。
        let adapt_last = feed_quiet(&mut adapt, 2_000, 0);
        let legacy_last = feed_quiet(&mut legacy, 15_000, 0);
        assert_eq!(adapt_last, Some(20), "静止：连续安静窗口后直接回地板");
        assert_eq!(legacy_last, Some(36), "旧逻辑：欠预算 -4 阶梯");
        assert_eq!(adapt.current_qp(), 20);
        assert_eq!(legacy.current_qp(), 36);
        // 同样是欠预算但平均运动 30（有运动）：不当作静止，走 -4。
        let mut moving = start(true);
        assert_eq!(feed_quiet(&mut moving, 15_000, 30), Some(36));
        assert_eq!(moving.current_qp(), 36);
        // `set_peak_bps` 重置窗口时必须一并清掉运动累加，陈旧统计不得把静止判成运动。
        let mut reset = start(true);
        for _ in 0..2 {
            assert_eq!(reset.on_frame_feedback(stats_feedback(15_000, 60)), None);
        }
        reset.set_peak_bps(24_000_000);
        assert_eq!(
            feed_quiet(&mut reset, 2_000, 0),
            Some(20),
            "重置窗口后旧运动统计不得残留"
        );
    }

    /// 快速切换（最大化/最小化、滚动间隙）回归：整屏变化 → 一个极小保活帧 → 再整屏变化。
    /// 保活帧的「远欠预算」窗口不得把 QP 上限打回画质地板 20。
    #[test]
    fn brief_static_gap_between_bursts_does_not_reset_qp_floor() {
        let mut aqp = AdaptiveQp::new(24_000_000, 60, 20, ADAPTIVE_QP_CAP, 20);
        // 一次整屏变化：首个超预算快窗（3 帧）被「持续超预算」门槛挡住（见 QP_RAISE_HOLD），
        // 连续第二个快窗（第 6 帧，假时钟已过 300 ms）才 +6 把 QP 从 20 推到 26。
        for _ in 0..5 {
            assert_eq!(aqp.on_frame(100_000), None, "首个超预算窗口不放宽 QP");
        }
        assert_eq!(aqp.on_frame(100_000), Some(26));
        assert_eq!(aqp.current_qp(), 26);
        // 66 ms 静止保活（一个快窗的 3 帧极小帧）只计数，不回地板（真正静止的回落门槛是
        // 连续 2 个窗口 = 3 + 15 帧）。
        for _ in 0..3 {
            assert_eq!(aqp.on_frame(1_000), None, "切换间隙的保活帧不得重置 QP");
        }
        assert_eq!(aqp.current_qp(), 26);
        // 下一次整屏变化：在已有 QP 26 的基础上继续 +6，而不是从 20 重新开始。
        let mut next = None;
        for _ in 0..15 {
            next = aqp.on_frame(100_000).or(next);
        }
        assert_eq!(next, Some(32));
    }

    /// 最大化/最小化浏览器回归：一次短促的整屏切换（一个快窗内的 3 帧全屏变化）不得把
    /// QP 上限从画质地板拉起来；随后的静止画面也不产生任何调整。
    #[test]
    fn transient_fullscreen_switch_does_not_raise_qp_from_floor() {
        // 60 Mbps / 60 fps：均值预算 ≈ 87.5 KB/帧；整屏切换帧 800 KB（约 9× 超预算）。
        let mut aqp = AdaptiveQp::new(60_000_000, 60, 20, ADAPTIVE_QP_CAP, 20);
        for _ in 0..3 {
            assert_eq!(
                aqp.on_frame(800_000),
                None,
                "短促整屏切换（未达持续门槛）不得放宽 QP"
            );
        }
        assert_eq!(aqp.current_qp(), 20);
        // 切换结束、画面静止：极小保活帧不再产生任何调整（一直停在地板）。
        for _ in 0..30 {
            assert_eq!(aqp.on_frame(250), None);
        }
        assert_eq!(aqp.current_qp(), 20);
    }

    /// 快速切换回归：高 QP 下整屏切换帧本身字节低于预算（HighEntropy under），不能把它
    /// 当成静止去累积「静止连续窗口」；只有真正连续极小的保活窗口才允许回画质地板。
    #[test]
    fn alternating_static_and_switching_does_not_snap_qp_to_floor() {
        let mut aqp = AdaptiveQp::new(24_000_000, 60, 20, ADAPTIVE_QP_CAP, 46);
        // 交替：一个 30 KB 的整屏切换帧窗口 + 若干极小保活帧窗口。
        // 30 KB / 35 KB ≈ 0.86×（中间带但非静止），窗口按 60 ms 快窗 3 帧关闭 → 但这里
        // 用时间不可控，改为直接按帧数花：每个窗口里先喂 2 个极小保活帧再喂 1 个 30 KB 帧。
        for _round in 0..12 {
            for _ in 0..2 {
                assert_eq!(aqp.on_frame(1_500), None);
            }
            let _ = aqp.on_frame(30_000);
        }
        assert_eq!(aqp.current_qp(), 46, "交替切换期间 QP 不得被打回地板 20");
        // 真正持续静止（连续极小帧窗口）才允许回地板：4 个非 hot 窗口（15 帧/窗），
        // 起点可能带上一轮的半截窗口，60 帧内必回地板。
        let mut snap = None;
        for index in 1..=120 {
            if aqp.on_frame(1_500) == Some(20) {
                snap = Some(index);
                break;
            }
        }
        assert!(snap.is_some(), "连续静止窗口内应回画质地板");
    }

    /// 高 QP 下的小整屏切换窗口（均值 > 4 KiB、但总字节远低于预算 → 类为 Static）
    /// 不得计入静止窗口，否则仍会周期性回地板并产生巨帧尖峰。
    #[test]
    fn small_switch_window_is_not_treated_as_static() {
        let mut aqp = AdaptiveQp::new(24_000_000, 60, 20, ADAPTIVE_QP_CAP, 46);
        // 每个窗口 3 帧（hot 快窗）：4K 保活 4 KB ×2 + 高 QP 整屏切换 12 KB = 20 KB，
        // 均值 6.7 KB > 4 KiB；相对 3×35 KB 预算的比值 0.19 < 0.25 → 类为 Static。
        for _round in 0..12 {
            assert_eq!(aqp.on_frame(4_000), None);
            assert_eq!(aqp.on_frame(4_000), None);
            let _ = aqp.on_frame(12_000);
        }
        assert_eq!(aqp.current_qp(), 46, "小切换窗口不得被当成连续静止而回地板");
    }

    /// 无统计（或开关关闭）时内容自适应路径与旧逻辑逐帧逐位一致；旧逻辑不因新增
    /// 统计字段改变任何一步。
    #[test]
    fn content_adapt_without_stats_equals_legacy_on_every_frame() {
        let script: &[usize] = &[
            162_000, 162_000, 162_000, 48_000, 48_000, 48_000, 15_000, 15_000, 15_000, 2_000,
            2_000, 2_000, 35_000, 35_000, 35_000, 120_000, 120_000, 120_000, 60_000, 60_000,
            60_000, 10_000, 10_000, 10_000, 90_000, 90_000, 90_000, 35_000, 35_000, 35_000, 35_000,
            35_000, 35_000, 200_000, 200_000, 200_000, 200_000, 200_000, 200_000, 200_000, 200_000,
            200_000, 200_000, 200_000, 200_000, 20_000, 20_000, 20_000,
        ];
        let mut enabled = AdaptiveQp::new(24_000_000, 60, 20, ADAPTIVE_QP_CAP, 20);
        let mut disabled =
            AdaptiveQp::new(24_000_000, 60, 20, ADAPTIVE_QP_CAP, 20).with_content_adapt(false);
        for bytes in script {
            let a = enabled
                .on_frame_feedback(FrameFeedback {
                    bytes: *bytes,
                    stats: None,
                })
                .map(|u| u.qp);
            let b = disabled
                .on_frame_feedback(FrameFeedback {
                    bytes: *bytes,
                    stats: None,
                })
                .map(|u| u.qp);
            assert_eq!(a, b, "bytes={bytes}");
            assert_eq!(enabled.current_qp(), disabled.current_qp());
        }
        assert!(disabled.current_qp() >= 20 && disabled.current_qp() <= ADAPTIVE_QP_CAP);
    }

    /// `write_packet`：长度前缀大端、复用调用方缓冲容量、清掉旧内容、长度校验。
    #[test]
    fn write_packet_reuses_buffer_and_prefixes_big_endian_length() {
        let mut dst = Vec::new();
        assert!(write_packet(&mut dst, 3, &[0xAB, 0xCD, 0xEF]).is_ok());
        assert_eq!(dst, [0, 0, 0, 3, 0xAB, 0xCD, 0xEF]);
        // 复用一块已有大容量且带旧数据的缓冲：容量不缩、旧内容清掉、逐字节正确。
        let mut dst = Vec::with_capacity(64);
        dst.extend_from_slice(&[0xFF; 4096]);
        let cap = dst.capacity();
        assert!(cap >= 4096);
        let payload = vec![0x5A_u8; 300];
        assert!(write_packet(&mut dst, 300, &payload).is_ok());
        assert_eq!(dst.len(), 304);
        assert_eq!(dst.capacity(), cap, "复用容量，不应重新分配");
        assert_eq!(&dst[..4], &300_u32.to_be_bytes());
        assert_eq!(&dst[4..], payload.as_slice());
        // 写比上次小的包不留尾巴，容量继续复用。
        assert!(write_packet(&mut dst, 2, &[1, 2]).is_ok());
        assert_eq!(dst, [0, 0, 0, 2, 1, 2]);
        assert_eq!(dst.capacity(), cap, "小包继续复用原容量");
        // 错误：空码流 / 长度不一致，返回 Nvenc 错误且不 panic。
        assert!(matches!(
            write_packet(&mut dst, 0, &[]),
            Err(WinVideoError::Nvenc(_))
        ));
        assert!(matches!(
            write_packet(&mut dst, 4, &[1, 2, 3]),
            Err(WinVideoError::Nvenc(_))
        ));
        assert!(matches!(
            write_packet(&mut dst, 2, &[1, 2, 3]),
            Err(WinVideoError::Nvenc(_))
        ));
    }

    /// 单帧统计提取：宏块计数全零视为驱动未填（拒绝误判静止），MV 取绝对值防负数。
    #[test]
    fn frame_stats_requires_populated_mb_counts_and_uses_abs_motion() {
        assert_eq!(frame_stats_from_counts(0, 0, 0, 0), None);
        assert_eq!(
            frame_stats_from_counts(0, 0, -7, 9),
            None,
            "无宏块计数 → 视为驱动未填统计"
        );
        assert_eq!(
            frame_stats_from_counts(12, 34, -3, 4),
            Some(FrameStats { mv_abs: 7 })
        );
        assert_eq!(
            frame_stats_from_counts(1, 0, i32::MIN, 0),
            Some(FrameStats { mv_abs: 1 << 31 }),
            "i32::MIN 取绝对值不溢出"
        );
    }

    /// 异步开关解析：**缺省/空/非法值一律启用**（默认异步）；仅显式 `0`/`off`/`false`
    /// 关闭（容忍空白与大小写）。
    #[test]
    fn async_switch_parsing() {
        assert!(parse_async_switch(None));
        assert!(parse_async_switch(Some("")));
        assert!(parse_async_switch(Some("1")));
        assert!(parse_async_switch(Some(" on ")));
        assert!(parse_async_switch(Some("TRUE")));
        assert!(parse_async_switch(Some("maybe")));
        assert!(!parse_async_switch(Some("0")));
        assert!(!parse_async_switch(Some(" 0 ")));
        assert!(!parse_async_switch(Some("off")));
        assert!(!parse_async_switch(Some("OFF")));
        assert!(!parse_async_switch(Some("false")));
        assert!(!parse_async_switch(Some("False")));
    }

    /// 槽位/bitstream 分配（`used[i] == true` 表示占用）：取第一个空闲下标；
    /// 全占或无容量返回 None；队列定位 `first_true` 取第一个在飞帧。
    #[test]
    fn async_slot_allocation_picks_first_free() {
        assert_eq!(first_free([false, false, false]), Some(0));
        assert_eq!(first_free([true, false, false]), Some(1));
        assert_eq!(first_free([true, true, false]), Some(2));
        assert_eq!(first_free([true, true, true]), None);
        assert_eq!(first_free([]), None);
        // 空槽池（容量 0）等价于全占。
        assert_eq!(first_free([false; 0]), None);
        // 队列定位：跳过 Ready 前缀找第一个在飞帧。
        assert_eq!(first_true([false, false, true, true]), Some(2));
        assert_eq!(first_true([true, false, true]), Some(0));
        assert_eq!(first_true([false, false]), None);
        assert_eq!(first_true([]), None);
        // 分配上限常量与建议区间一致。
        assert!((2..=3).contains(&ASYNC_MAX_IN_FLIGHT));
        assert!(ASYNC_MAX_PENDING > ASYNC_MAX_IN_FLIGHT);
        assert!(DEFAULT_ASYNC_COLLECT_TIMEOUT <= std::time::Duration::from_secs(5));
    }

    /// 等待切片毫秒换算：至少 1 ms（0 会被 WaitForSingleObject 解释成「只查一次」）、
    /// 超大时长饱和到 u32::MAX，不 panic/不回绕。
    #[test]
    fn async_wait_slice_clamps_milliseconds() {
        assert_eq!(wait_slice_ms(std::time::Duration::ZERO), 1);
        assert_eq!(wait_slice_ms(std::time::Duration::from_micros(1)), 1);
        assert_eq!(wait_slice_ms(std::time::Duration::from_millis(7)), 7);
        // 向上取整：略小于 12 ms 的剩余时间不能退化成 11 ms。
        assert_eq!(wait_slice_ms(std::time::Duration::from_micros(11_999)), 12);
        assert_eq!(wait_slice_ms(std::time::Duration::from_nanos(1_000_001)), 2);
        assert_eq!(wait_slice_ms(ASYNC_WAIT_SLICE), 2);
        assert_eq!(
            wait_slice_ms(std::time::Duration::from_secs(u64::from(u32::MAX))),
            u32::MAX
        );
        assert_eq!(wait_slice_ms(std::time::Duration::MAX), u32::MAX);
    }

    /// 只有 LOCK_BUSY / ENCODER_BUSY 视为「输出未就绪」；成功与其他错误码不算。
    #[test]
    fn async_busy_status_detection() {
        use sys::_NVENCSTATUS;
        assert!(is_lock_busy(_NVENCSTATUS::NV_ENC_ERR_LOCK_BUSY));
        assert!(is_lock_busy(_NVENCSTATUS::NV_ENC_ERR_ENCODER_BUSY));
        assert!(!is_lock_busy(_NVENCSTATUS::NV_ENC_SUCCESS));
        assert!(!is_lock_busy(_NVENCSTATUS::NV_ENC_ERR_GENERIC));
        assert!(!is_lock_busy(_NVENCSTATUS::NV_ENC_ERR_INVALID_PARAM));
        assert!(!is_lock_busy(_NVENCSTATUS::NV_ENC_ERR_DEVICE_NOT_EXIST));
        assert!(!is_lock_busy(_NVENCSTATUS::NV_ENC_ERR_RESOURCE_NOT_MAPPED));
    }

    /// 异步所需 FFI 绑定布局断言（对照官方 nvEncodeAPI.h / API 12.1）：
    /// 字段名/偏移/结构尺寸必须与驱动 ABI 一致，否则事件注册/完成事件/非阻塞锁会读错内存。
    #[test]
    fn async_ffi_layout_matches_official_headers() {
        use std::mem::{align_of, offset_of, size_of, MaybeUninit};

        // `NV_ENC_EVENT_PARAMS`：version(0) reserved(4) completionEvent(8) ...
        assert_eq!(size_of::<sys::NV_ENC_EVENT_PARAMS>(), 1544);
        assert_eq!(align_of::<sys::NV_ENC_EVENT_PARAMS>(), 8);
        assert_eq!(offset_of!(sys::NV_ENC_EVENT_PARAMS, version), 0);
        assert_eq!(offset_of!(sys::NV_ENC_EVENT_PARAMS, completionEvent), 8);

        // `NV_ENC_PIC_PARAMS`：completionEvent 紧跟 outputBitstream（偏移 56）。
        assert_eq!(size_of::<sys::NV_ENC_PIC_PARAMS>(), 3360);
        assert_eq!(offset_of!(sys::NV_ENC_PIC_PARAMS, inputBuffer), 40);
        assert_eq!(offset_of!(sys::NV_ENC_PIC_PARAMS, outputBitstream), 48);
        assert_eq!(offset_of!(sys::NV_ENC_PIC_PARAMS, completionEvent), 56);

        // `NV_ENC_LOCK_BITSTREAM`：version(0) + doNotWait 位域(u32 @ 4) + 指针 @ 8。
        assert_eq!(size_of::<sys::NV_ENC_LOCK_BITSTREAM>(), 1552);
        assert_eq!(offset_of!(sys::NV_ENC_LOCK_BITSTREAM, outputBitstream), 8);
        let mut lock = MaybeUninit::<sys::NV_ENC_LOCK_BITSTREAM>::zeroed();
        // SAFETY: 只读写位域所在的 4 字节（零初始化已是合法位模式），不读取未初始化值。
        unsafe {
            (*lock.as_mut_ptr()).set_doNotWait(1);
            assert_eq!((*lock.as_ptr()).doNotWait(), 1);
            assert_eq!(
                *lock.as_ptr().cast::<u8>().add(4),
                1,
                "doNotWait 是偏移 4 的最低位"
            );
            (*lock.as_mut_ptr()).set_doNotWait(0);
            assert_eq!((*lock.as_ptr()).doNotWait(), 0);
            assert_eq!(*lock.as_ptr().cast::<u8>().add(4), 0);
        }

        // 能力枚举值：NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT = 30。
        assert_eq!(
            sys::_NV_ENC_CAPS::NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT as i32,
            30
        );
        // 错误码：LOCK_BUSY=13 / ENCODER_BUSY=18（与 is_lock_busy 判定一致）。
        assert_eq!(sys::_NVENCSTATUS::NV_ENC_ERR_LOCK_BUSY as i32, 13);
        assert_eq!(sys::_NVENCSTATUS::NV_ENC_ERR_ENCODER_BUSY as i32, 18);

        // 函数表字段确实存在（编译期绑定检查）：注册/注销事件、编码、非阻塞锁入口。
        let _ = |fns: &sys::NV_ENCODE_API_FUNCTION_LIST| {
            (
                fns.nvEncRegisterAsyncEvent,
                fns.nvEncUnregisterAsyncEvent,
                fns.nvEncEncodePicture,
                fns.nvEncLockBitstream,
                fns.nvEncUnlockBitstream,
            )
        };
    }
}

/// 真机异步编码运行时测试（`#[cfg(windows)]`）：在真实 NVIDIA 驱动上验证
/// `enableEncodeAsync + 完成事件 + submit/collect` 全流程与同步回退路径。
///
/// 机器没有 NVENC 驱动/设备/会话时打印原因后直接返回（不失败）；有 NVIDIA 卡时
/// 必须真正启用异步并跑完整流程。
#[cfg(all(test, windows))]
mod async_runtime_tests {
    use super::{
        parse_async_switch, AsyncEncodeStats, EncodeTicket, InputFormat, NvencEncoder,
        ASYNC_MAX_IN_FLIGHT,
    };
    use crate::codec::CodecKind;
    use crate::d3d11;
    use crate::decode::MfVideoDecoder;
    use crate::nvenc::{EncoderConfig, NvencApi};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

    const WIDTH: u32 = 640;
    const HEIGHT: u32 = 360;
    const FPS: u32 = 30;
    const KBPS: u32 = 4000;
    const FRAMES: usize = 6;
    /// 全部等待 ≤5 s（超时即失败，不永久挂起）。
    const COLLECT_TIMEOUT: Duration = Duration::from_secs(5);

    /// 打开真实 NVENC H.264 会话；驱动/设备/会话不可用时打印原因并返回 `None`。
    fn open_encoder(want_async: bool) -> Option<NvencEncoder<'static>> {
        let api: &'static NvencApi = match NvencApi::load() {
            Ok(api) => Box::leak(Box::new(api)),
            Err(err) => {
                eprintln!("跳过真机 NVENC 测试：驱动不可用（{err}）");
                return None;
            }
        };
        let d3d = match d3d11::create_nvidia() {
            Ok(d3d) => Arc::new(d3d),
            Err(err) => {
                eprintln!("跳过真机 NVENC 测试：无可用 NVIDIA 适配器（{err}）");
                return None;
            }
        };
        let config = EncoderConfig::new(WIDTH, HEIGHT, FPS, KBPS)
            .expect("测试配置参数合法")
            .with_input_format(InputFormat::Bgra)
            .with_codec(CodecKind::H264);
        match NvencEncoder::new_with_async_preference(api, d3d, config, want_async) {
            Ok(encoder) => Some(encoder),
            Err(err) => {
                eprintln!("跳过真机 NVENC 测试：无法创建 NVENC H.264 会话（{err}）");
                None
            }
        }
    }

    /// 6 帧互不相同的亮色图案（自顶向下 BGRA）：解码首帧必须非全黑。
    fn pattern_frame(index: usize) -> Vec<u8> {
        let mut pixels = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let off = ((y * WIDTH + x) * 4) as usize;
                let (b, g, r) = match index {
                    // 纯亮蓝底
                    0 => (0xD0, 0x90, 0x40),
                    // 水平渐变
                    1 => ((x * 255 / WIDTH) as u8, 0x60, 0xE0),
                    // 垂直渐变
                    2 => (0x30, (y * 255 / HEIGHT) as u8, 0xF0),
                    // 32px 棋盘
                    3 => {
                        if ((x / 32) + (y / 32)) % 2 == 0 {
                            (0xFF, 0xFF, 0xFF)
                        } else {
                            (0x20, 0x20, 0x20)
                        }
                    }
                    // 斜条纹
                    4 => {
                        if ((x + y) / 24) % 2 == 0 {
                            (0x10, 0xE0, 0x10)
                        } else {
                            (0xE0, 0x10, 0x10)
                        }
                    }
                    // 移动的亮块 + 暗底
                    _ => {
                        if (140..260).contains(&x) && (80..200).contains(&y) {
                            (0xFF, 0xC0, 0x60)
                        } else {
                            (0x18, 0x18, 0x18)
                        }
                    }
                };
                pixels[off] = b;
                pixels[off + 1] = g;
                pixels[off + 2] = r;
                pixels[off + 3] = 0xFF;
            }
        }
        pixels
    }

    /// 在编码器所属 D3D11 设备上建一张 BGRA 纹理并整帧上传像素（纹理直通测试用）。
    fn upload_texture(
        encoder: &NvencEncoder<'_>,
        pixels: &[u8],
    ) -> (
        ID3D11Texture2D,
        windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    ) {
        let device = &encoder.device().device;
        let mut texture: Option<ID3D11Texture2D> = None;
        let desc = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC {
            Width: WIDTH,
            Height: HEIGHT,
            MipLevels: 1,
            ArraySize: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        unsafe {
            device
                .CreateTexture2D(&raw const desc, None, Some(&raw mut texture))
                .expect("CreateTexture2D 应成功");
        }
        let texture = texture.expect("CreateTexture2D 返回纹理");
        let context = encoder.device().context.clone();
        unsafe {
            context.UpdateSubresource(
                &texture,
                0,
                None,
                pixels.as_ptr().cast::<core::ffi::c_void>(),
                WIDTH * 4,
                0,
            );
        }
        (texture, context)
    }

    /// 真机主流程：异步 H.264 会话 → 连投 6 帧 → 依序 collect → 码流/关键帧/解码校验
    /// → 在飞时在线改码率（排空保序）。
    #[test]
    fn nvenc_async_pipeline_encodes_six_frames_on_real_hardware() {
        if !parse_async_switch(std::env::var("RUST_TUNNEL_NVENC_ASYNC").ok().as_deref()) {
            eprintln!("跳过：RUST_TUNNEL_NVENC_ASYNC 显式关闭了异步流水（=0/off/false）");
            return;
        }
        let Some(mut encoder) = open_encoder(true) else {
            return;
        };
        assert!(
            encoder.is_async_enabled(),
            "真实 NVIDIA 机器上异步编码应启用（能力查询 + 事件注册 + 槽位池全部成功）"
        );
        let initial: AsyncEncodeStats = encoder.async_stats();
        assert!(initial.async_enabled);
        assert_eq!(initial.max_in_flight, ASYNC_MAX_IN_FLIGHT);
        assert_eq!(initial.in_flight, 0);
        assert_eq!(encoder.in_flight(), 0);
        assert!(!initial.fell_back);

        // ── 连投 6 帧 ──
        let frames: Vec<Vec<u8>> = (0..FRAMES).map(pattern_frame).collect();
        let mut tickets: Vec<EncodeTicket> = Vec::with_capacity(FRAMES);
        let mut submit_us: Vec<u128> = Vec::with_capacity(FRAMES);
        let submit_started = Instant::now();
        for (i, frame) in frames.iter().enumerate() {
            let force_keyframe = i == 0 || i == 3;
            let started = Instant::now();
            let ticket = encoder
                .submit_bgra_async(frame, force_keyframe)
                .unwrap_or_else(|err| panic!("第 {i} 帧异步提交失败: {err}"));
            submit_us.push(started.elapsed().as_micros());
            assert_eq!(ticket.seq(), i as u64, "票据顺序号应单调递增");
            tickets.push(ticket);
        }
        let submit_total = submit_started.elapsed();
        assert_eq!(encoder.in_flight(), FRAMES, "6 帧提交后应全部待取");
        let mid = encoder.async_stats();
        assert_eq!(mid.submitted, FRAMES as u64);
        assert_eq!(mid.collected, 0);
        assert!(
            mid.in_flight <= ASYNC_MAX_IN_FLIGHT && mid.in_flight >= 1,
            "在飞深度应落在 1..={ASYNC_MAX_IN_FLIGHT}，实际 {}",
            mid.in_flight
        );

        // ── 依序 collect 6 帧（每帧 ≤5 s 超时）──
        let mut packets = Vec::with_capacity(FRAMES);
        let mut collect_us: Vec<u128> = Vec::with_capacity(FRAMES);
        for i in 0..FRAMES {
            let started = Instant::now();
            let packet = encoder
                .collect_one(COLLECT_TIMEOUT)
                .unwrap_or_else(|err| panic!("第 {i} 帧收集失败/超时: {err}"))
                .unwrap_or_else(|| panic!("第 {i} 帧应有输出"));
            collect_us.push(started.elapsed().as_micros());
            packets.push(packet);
        }
        assert_eq!(encoder.in_flight(), 0, "收集完 6 帧后队列应清空");
        assert!(encoder.try_collect().expect("空队 try_collect").is_none());
        assert!(encoder
            .collect_one(COLLECT_TIMEOUT)
            .expect("空队 collect_one")
            .is_none());
        let end = encoder.async_stats();
        assert!(end.async_enabled);
        assert!(!end.fell_back, "真机异步不应回退同步");
        assert_eq!(end.submitted, FRAMES as u64);
        assert_eq!(end.collected, FRAMES as u64);
        assert_eq!(tickets.len(), FRAMES);

        // ── 码流断言 ──
        for (i, packet) in packets.iter().enumerate() {
            assert!(packet.data.len() > 4, "第 {i} 帧码流不应为空");
            assert!(packet.payload_len() > 0);
            let declared = u32::from_be_bytes([
                packet.data[0],
                packet.data[1],
                packet.data[2],
                packet.data[3],
            ]) as usize;
            assert_eq!(
                declared + 4,
                packet.data.len(),
                "第 {i} 帧长度前缀应与负载一致"
            );
        }
        assert!(packets[0].keyframe, "第 0 帧（起始 IDR）必须是关键帧");
        assert!(packets[3].keyframe, "force_keyframe 的第 3 帧必须是关键帧");
        for i in 1..FRAMES {
            assert_ne!(
                packets[i].data,
                packets[i - 1].data,
                "第 {i} 帧与前一帧图案不同，码流不应相同"
            );
        }

        // ── 真解码首关键帧（软件 MFT）──
        let mut decoder = MfVideoDecoder::new_software(WIDTH, HEIGHT)
            .expect("系统 H.264 软件解码器（MSH264DecoderMFT）应可用");
        let decoded = decoder
            .decode(&packets[0].data)
            .unwrap_or_else(|err| panic!("解码首关键帧失败: {err}"));
        let frame = decoded.unwrap_or_else(|| panic!("软件解码首关键帧未产出画面"));
        assert_eq!((frame.width, frame.height), (WIDTH, HEIGHT));
        assert_eq!(frame.rgba.len(), (WIDTH * HEIGHT * 4) as usize);
        let max_channel = frame
            .rgba
            .chunks_exact(4)
            .flat_map(|px| [px[0], px[1], px[2]])
            .max()
            .unwrap_or(0);
        assert!(max_channel > 32, "解码画面不应全黑（max={max_channel}）");
        let bright_pixels = frame
            .rgba
            .chunks_exact(4)
            .filter(|px| px[0] > 16 || px[1] > 16 || px[2] > 16)
            .count();
        assert!(
            bright_pixels > frame.rgba.len() / 4 / 2,
            "解码画面应至少一半像素非黑（实际 {bright_pixels}）"
        );

        // ── 在飞时在线改码率：先排空在飞帧（转 Ready、保序不丢帧）再重配置 ──
        let t1 = encoder
            .submit_bgra_async(&frames[1], false)
            .expect("重配置前提交第 1 帧");
        let t2 = encoder
            .submit_bgra_async(&frames[2], false)
            .expect("重配置前提交第 2 帧");
        assert_eq!(t2.seq(), t1.seq() + 1);
        assert!(encoder.async_stats().in_flight >= 1);
        encoder
            .set_bitrate(3000)
            .expect("在飞时 set_bitrate 应排空后重配置成功");
        assert_eq!(
            encoder.in_flight(),
            2,
            "排空成 Ready 后两帧仍待取（不丢帧）"
        );
        assert_eq!(encoder.async_stats().in_flight, 0);
        let a = encoder
            .collect_one(COLLECT_TIMEOUT)
            .expect("取排空帧 1")
            .expect("排空帧 1 应有输出");
        let b = encoder
            .collect_one(COLLECT_TIMEOUT)
            .expect("取排空帧 2")
            .expect("排空帧 2 应有输出");
        assert!(!a.data.is_empty() && !b.data.is_empty());
        encoder.set_fps(60).expect("空闲时 set_fps 应成功");
        assert_eq!(encoder.fps(), 60);
        assert_eq!(encoder.in_flight(), 0);

        eprintln!(
            "NVENC 真机异步测试通过：{FRAMES} 帧全部返回；submit 合计 {submit_total:?}（逐帧 µs {submit_us:?}）；collect µs {collect_us:?}；payload 字节 {:?}；首帧软解 {}x{} max={max_channel} bright={bright_pixels}",
            packets.iter().map(|p| p.payload_len()).collect::<Vec<_>>(),
            frame.width,
            frame.height,
        );
    }

    /// 真机纹理直通异步：注册借出 → 在飞期间重复提交被拒 → collect 后解映射归还缓存可复用。
    #[test]
    fn nvenc_async_texture_passthrough_defers_unmap_until_collected() {
        if !parse_async_switch(std::env::var("RUST_TUNNEL_NVENC_ASYNC").ok().as_deref()) {
            eprintln!("跳过：RUST_TUNNEL_NVENC_ASYNC 显式关闭了异步流水（=0/off/false）");
            return;
        }
        let Some(mut encoder) = open_encoder(true) else {
            return;
        };
        assert!(encoder.is_async_enabled(), "真机异步应启用");

        let f0 = pattern_frame(0);
        let f1 = pattern_frame(2);
        let f2 = pattern_frame(4);
        let (tex0, ctx) = upload_texture(&encoder, &f0);
        let (tex1, _) = upload_texture(&encoder, &f1);
        let (tex2, _) = upload_texture(&encoder, &f2);

        // 同帧在飞期间再次提交同一张纹理必须被拒绝（驱动仍在读它，禁止改写/重复映射）。
        let t0 = encoder
            .submit_texture_async(&tex0, true)
            .expect("纹理直通提交 1");
        let dup = encoder.submit_texture_async(&tex0, false);
        assert!(
            matches!(dup, Err(crate::WinVideoError::Nvenc(_))),
            "在飞纹理重复提交应返回错误，实际 {dup:?}"
        );
        let t1 = encoder
            .submit_texture_async(&tex1, false)
            .expect("纹理直通提交 2");
        let t2 = encoder
            .submit_texture_async(&tex2, false)
            .expect("纹理直通提交 3");
        assert_eq!((t0.seq(), t1.seq(), t2.seq()), (0, 1, 2));
        assert!(encoder.in_flight() >= 1);

        let mut out = Vec::new();
        let mut packets = Vec::new();
        for i in 0..3 {
            let kf = encoder
                .collect_one_into(COLLECT_TIMEOUT, &mut out)
                .unwrap_or_else(|err| panic!("纹理直通第 {i} 帧收集失败: {err}"))
                .unwrap_or_else(|| panic!("纹理直通第 {i} 帧应有输出"));
            if i == 0 {
                assert!(kf, "首帧应为关键帧");
            }
            assert!(out.len() > 4);
            packets.push(out.clone());
        }
        assert_eq!(encoder.in_flight(), 0);
        assert_ne!(packets[0], packets[1]);
        assert_ne!(packets[1], packets[2]);

        // collect 后纹理已解映射归还 direct 缓存：同一张纹理可再次提交（复用注册）。
        let _ = ctx;
        let t3 = encoder
            .submit_texture_async(&tex0, false)
            .expect("collect 后同一纹理应可复用（注册归还缓存）");
        assert_eq!(t3.seq(), 3);
        let pkt = encoder
            .collect_one(COLLECT_TIMEOUT)
            .expect("复用提交收集")
            .expect("复用提交应有输出");
        assert!(pkt.payload_len() > 0);
        assert_eq!(encoder.in_flight(), 0);

        eprintln!(
            "NVENC 真机异步纹理直通测试通过：3 帧 + 复用提交 1 帧；payload 字节 {:?} + {}",
            packets.iter().map(|p| p.len() - 4).collect::<Vec<_>>(),
            pkt.payload_len()
        );
    }

    /// 异步启用的会话上，老同步 API（`encode_bgra`/`encode_pixels_into`/`encode_texture*`）
    /// 行为保持不变；与异步提交混用时先排空在飞帧（保序、不丢帧）。
    #[test]
    fn nvenc_sync_api_still_works_on_async_session() {
        if !parse_async_switch(std::env::var("RUST_TUNNEL_NVENC_ASYNC").ok().as_deref()) {
            eprintln!("跳过：RUST_TUNNEL_NVENC_ASYNC 显式关闭了异步流水（=0/off/false）");
            return;
        }
        let Some(mut encoder) = open_encoder(true) else {
            return;
        };
        assert!(encoder.is_async_enabled(), "真机异步应启用");
        let f0 = pattern_frame(0);
        let f1 = pattern_frame(1);
        let f2 = pattern_frame(2);

        // 1) 纯同步：异步会话上 encoding 仍返回完整关键帧。
        let p0 = encoder
            .encode_bgra(&f0, true)
            .expect("异步会话上的同步 encode_bgra");
        assert!(p0.keyframe && p0.payload_len() > 0);
        assert_eq!(encoder.in_flight(), 0, "同步 API 不进异步待取队列");

        // 2) 同步复用缓冲。
        let mut dst = Vec::with_capacity(64 * 1024);
        let keyframe = encoder
            .encode_pixels_into(&f1, false, &mut dst)
            .expect("异步会话上的同步 encode_pixels_into");
        let _ = keyframe;
        assert!(dst.len() > 4);

        // 3) 混用：异步提交后在飞时调用同步编码 → 先排空在飞帧到 Ready，不丢帧。
        let ticket = encoder
            .submit_bgra_async(&f1, false)
            .expect("混用前异步提交");
        assert!(encoder.async_stats().in_flight >= 1);
        let sync_packet = encoder
            .encode_pixels(&f2, true)
            .expect("在飞时同步编码（应先排空在飞异步帧）");
        assert!(sync_packet.keyframe && sync_packet.payload_len() > 0);
        assert_eq!(encoder.in_flight(), 1, "排空的异步帧仍待 collect（不丢帧）");
        assert_eq!(encoder.async_stats().in_flight, 0);
        let async_packet = encoder
            .try_collect()
            .expect("取排空异步帧")
            .expect("排空成 Ready 的异步帧应立即可取");
        assert!(async_packet.payload_len() > 0);
        assert_eq!(ticket.seq(), 0);
        assert_eq!(encoder.in_flight(), 0);

        // 4) 同步纹理直通在异步会话上也正常。
        let (tex, _ctx) = upload_texture(&encoder, &f0);
        let tex_packet = encoder
            .encode_texture(&tex, true)
            .expect("异步会话上的同步 encode_texture");
        assert!(tex_packet.keyframe && tex_packet.payload_len() > 0);
        assert_eq!(encoder.in_flight(), 0);

        eprintln!(
            "NVENC 真机测试通过：异步会话上同步 API（encode_bgra / encode_pixels_into / encode_texture）正常，混用保序不丢帧；payload 字节 {} / {} / {}",
            p0.payload_len(),
            sync_packet.payload_len(),
            tex_packet.payload_len()
        );
    }

    /// `want_async = false`（等价默认路径）走同步回退路径：
    /// 状态标志正确、旧同步 API 正常、两段式 API 退化为同步编码进 Ready 队列。
    #[test]
    fn nvenc_sync_fallback_path_works_on_real_hardware() {
        let Some(mut encoder) = open_encoder(false) else {
            return;
        };
        assert!(
            !encoder.is_async_enabled(),
            "显式关闭异步时不得启用硬件异步"
        );
        let stats = encoder.async_stats();
        assert!(!stats.async_enabled);
        assert_eq!(stats.in_flight, 0);
        assert_eq!(stats.max_in_flight, ASYNC_MAX_IN_FLIGHT);

        // 老同步 API 照常工作。
        let frame0 = pattern_frame(0);
        let frame1 = pattern_frame(1);
        let pkt0 = encoder.encode_bgra(&frame0, true).expect("同步编码第 0 帧");
        assert!(pkt0.keyframe);
        assert!(pkt0.payload_len() > 0);
        let mut reused = Vec::with_capacity(64 * 1024);
        let keyframe = encoder
            .encode_pixels_into(&frame1, false, &mut reused)
            .expect("同步编码第 1 帧（复用缓冲）");
        assert!(!reused.is_empty());
        let _ = keyframe;

        // 回退模式下 submit_*/collect_* 仍可用：submit 同步编码 → Ready → collect 立即可取。
        let ticket = encoder
            .submit_bgra_async(&frame0, true)
            .expect("回退模式 submit_bgra_async");
        assert_eq!(ticket.seq(), 0);
        assert_eq!(encoder.in_flight(), 1);
        let collected = encoder
            .try_collect()
            .expect("回退模式 try_collect")
            .expect("Ready 帧应立即可取");
        assert!(collected.keyframe);
        assert!(collected.payload_len() > 0);
        assert_eq!(encoder.in_flight(), 0);
        assert!(encoder.try_collect().expect("空队").is_none());

        // 回退模式下重新配置也正常。
        encoder.set_bitrate(3000).expect("回退模式 set_bitrate");
        encoder.set_fps(60).expect("回退模式 set_fps");
        assert_eq!(encoder.fps(), 60);
        let pkt = encoder
            .encode_bgra(&frame1, false)
            .expect("重配置后同步编码");
        assert!(pkt.payload_len() > 0);

        eprintln!(
            "NVENC 真机同步回退路径测试通过（is_async_enabled=false，同步/两段式 API 均可用）"
        );
    }

    /// 慢链路关键帧预算（真机 4K@10 Mbps）：任何 `force_idr` 都临时放宽 intra QP 到 48，
    /// 输出后恢复为 `qpInterP - 2`；非关键帧不动。
    #[test]
    fn slow_link_keyframe_budget_relaxes_intra_qp_on_real_hardware() {
        let api: &'static NvencApi = match NvencApi::load() {
            Ok(api) => Box::leak(Box::new(api)),
            Err(err) => {
                eprintln!("跳过真机慢链路关键帧预算测试：驱动不可用（{err}）");
                return;
            }
        };
        let d3d = match d3d11::create_nvidia() {
            Ok(d3d) => Arc::new(d3d),
            Err(err) => {
                eprintln!("跳过真机慢链路关键帧预算测试：无可用 NVIDIA 适配器（{err}）");
                return;
            }
        };
        // 4K @ 30 fps / 10 Mbps：300 ms 预算 3 Mbit < 2 bit/px × 8.29 MP = 16.6 Mbit。
        let config = EncoderConfig::new(3840, 2160, 30, 10_000)
            .expect("4K 测试配置参数合法")
            .with_input_format(InputFormat::Bgra)
            .with_codec(CodecKind::H264);
        let mut encoder = match NvencEncoder::new_with_async_preference(api, d3d, config, true) {
            Ok(encoder) => encoder,
            Err(err) => {
                eprintln!("跳过真机慢链路关键帧预算测试：无法创建 4K 会话（{err}）");
                return;
            }
        };
        eprintln!(
            "慢链路预算真机：intra_refresh={} qp_inter={} qp_intra={}",
            encoder.intra_refresh_enabled(),
            encoder.config.rcParams.maxQP.qpInterP,
            encoder.config.rcParams.maxQP.qpIntra
        );
        // 首帧按启动放宽规则直接是 48。
        assert_eq!(
            encoder.config.rcParams.maxQP.qpIntra, 48,
            "4K 首帧 intra 上限应为 48"
        );
        assert!(encoder.intra_relaxed);

        let frame = vec![0x40u8; (3840 * 2160 * 4) as usize];
        let read_caps = |enc: &NvencEncoder<'_>| {
            (
                enc.config.rcParams.maxQP.qpInterP,
                enc.config.rcParams.maxQP.qpIntra,
            )
        };

        // 帧 1（IDR）：提交 → 收集；收集后恢复常规 intra。
        encoder
            .submit_bgra_async(&frame, true)
            .expect("首帧 IDR 提交");
        let pkt1 = encoder
            .collect_one(COLLECT_TIMEOUT)
            .expect("首帧 IDR 收集")
            .expect("首帧应有输出");
        assert!(pkt1.keyframe);
        let (inter, intra) = read_caps(&encoder);
        assert!(
            intra <= inter.saturating_sub(2),
            "首帧输出后 intra 应恢复为 inter-2（inter={inter} intra={intra}）"
        );
        assert!(!encoder.intra_relaxed);

        // 帧 2（P 帧，不 force）：不得放宽。
        encoder.submit_bgra_async(&frame, false).expect("P 帧提交");
        let (_, intra_p) = read_caps(&encoder);
        assert!(
            intra_p <= 48 && !encoder.intra_relaxed,
            "非关键帧不得触发关键帧预算放宽"
        );
        let _ = encoder
            .collect_one(COLLECT_TIMEOUT)
            .expect("P 帧收集")
            .expect("P 帧应有输出");

        // 帧 3（强制 IDR）：提交时同步放宽到 48；输出后再次恢复。
        encoder
            .submit_bgra_async(&frame, true)
            .expect("第二个 IDR 提交");
        let (_, intra_relaxed) = read_caps(&encoder);
        assert_eq!(intra_relaxed, 48, "慢链路强制 IDR 提交后应放宽 intra 到 48");
        assert!(encoder.intra_relaxed);
        let pkt3 = encoder
            .collect_one(COLLECT_TIMEOUT)
            .expect("第二个 IDR 收集")
            .expect("第二个 IDR 应有输出");
        assert!(pkt3.keyframe, "force_idr 输出必须是关键帧");
        let (inter3, intra3) = read_caps(&encoder);
        assert!(
            intra3 <= inter3.saturating_sub(2),
            "第二个 IDR 输出后 intra 应恢复（inter={inter3} intra={intra3}）"
        );
        assert!(!encoder.intra_relaxed);
        eprintln!(
            "慢链路关键帧预算真机测试通过：idr1={}KB idr3={}KB intra_restored={intra3} (inter={inter3})",
            pkt1.payload_len() / 1024,
            pkt3.payload_len() / 1024
        );
    }

    /// 真机压力回归（`#[ignore]`，需真 NVIDIA 卡；`RUST_TUNNEL_NVENC_ASYNC=0` 可切同步对照）：
    /// 4K H.265 高熵大帧 + 每 ~7 帧一次在线码率/帧率重配置的异步流水。
    ///
    /// 旧实现（所有在飞帧共用一个完成事件 + 收集循环每 ≤2 ms **提前**调用
    /// `nvEncLockBitstream(doNotWait=1)` 探测输出）在 RTX 5070 Ti / 驱动 621.24 上
    /// **2–5 秒内必现**「输出永久 LOCK_BUSY」：3 个在飞帧相继卡死 → 500 ms 超时 →
    /// `Drop` 再等 2 s 排空 → 重建编码器 ≈ **3.5 s 冻结**；关掉重配置也约 19 s 命中。
    /// 修复后（每输出槽独立事件 + 先等事件置位再 lock）同一负载全程零超时。
    ///
    /// ```text
    /// cargo test -p rust-tunnel-win-video --lib \
    ///     nvenc_async_4k_h265_reconfig_stress -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "真机压力回归：4K H.265 异步 + 高频在线重配置，需真 NVIDIA 卡 --ignored 手动跑"]
    fn nvenc_async_4k_h265_reconfig_stress_on_real_hardware() {
        const W: u32 = 3840;
        const H: u32 = 2160;
        const FRAMES: usize = 600;
        let Ok(api) = NvencApi::load() else {
            eprintln!("跳过：NVENC 驱动不可用");
            return;
        };
        let api: &'static NvencApi = Box::leak(Box::new(api));
        let Ok(d3d) = d3d11::create_nvidia() else {
            eprintln!("跳过：无可用 NVIDIA 适配器");
            return;
        };
        let config = EncoderConfig::new(W, H, 120, 6600)
            .expect("4K H.265 编码参数合法")
            .with_input_format(InputFormat::Bgra)
            .with_codec(CodecKind::H265);
        let Ok(mut encoder) =
            NvencEncoder::new_with_async_preference(api, Arc::new(d3d), config, true)
        else {
            eprintln!("跳过：无法创建 NVENC H.265 会话");
            return;
        };
        assert!(encoder.is_async_enabled(), "真机应启用异步流水");
        // 3 帧高熵噪声轮换（4K H.265 下每帧 160–350 KB 的大帧）。
        let mut frames = vec![vec![0u8; (W * H * 4) as usize]; 3];
        for (i, buf) in frames.iter_mut().enumerate() {
            let mut x = (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            for px in buf.chunks_exact_mut(4) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let v = x as u32;
                px[0] = (v & 0xff) as u8;
                px[1] = ((v >> 8) & 0xff) as u8;
                px[2] = ((v >> 16) & 0xff) as u8;
                px[3] = 0xff;
            }
        }
        let mut pending: std::collections::VecDeque<Instant> = std::collections::VecDeque::new();
        let mut total_bytes = 0usize;
        for i in 0..FRAMES {
            if i % 7 == 0 {
                // 模拟 QoS 闭环：~100–200 ms 一次在线重配置，码率 3.1↔6.6 Mbps、帧率 120↔60 来回跳。
                let low = (i / 7) % 2 == 0;
                let kbps = if low { 3100 } else { 6600 };
                let fps = if low { 60 } else { 120 };
                encoder.set_bitrate(kbps).unwrap_or_else(|err| {
                    panic!("第 {i} 帧 set_bitrate({kbps}) 失败（排空在飞帧超时）: {err}")
                });
                encoder.set_fps(fps).unwrap_or_else(|err| {
                    panic!("第 {i} 帧 set_fps({fps}) 失败（排空在飞帧超时）: {err}")
                });
            }
            encoder
                .submit_bgra_async(&frames[i % frames.len()], i == 0)
                .unwrap_or_else(|err| panic!("第 {i} 帧异步提交失败: {err}"));
            pending.push_back(Instant::now());
            let packet = encoder
                .collect_one(Duration::from_secs(2))
                .unwrap_or_else(|err| panic!("第 {i} 帧收集超时（异步输出卡死）: {err}"))
                .unwrap_or_else(|| panic!("第 {i} 帧应有输出"));
            pending.pop_front();
            total_bytes += packet.payload_len();
        }
        while !pending.is_empty() {
            let packet = encoder
                .collect_one(Duration::from_secs(2))
                .unwrap_or_else(|err| panic!("尾帧收集超时（异步输出卡死）: {err}"))
                .unwrap_or_else(|| panic!("尾帧应有输出"));
            pending.pop_front();
            total_bytes += packet.payload_len();
        }
        assert_eq!(encoder.in_flight(), 0, "全部收集后队列应清空");
        assert_eq!(encoder.async_stats().in_flight, 0, "不应残留在飞帧");
        assert!(!encoder.async_stats().fell_back, "真机异步不应回退同步");
        eprintln!(
            "4K H.265 异步 + 高频重配置压力回归通过：{FRAMES} 帧，平均 {} KB/帧，{} 次重配置",
            total_bytes / FRAMES / 1024,
            FRAMES / 7
        );
    }
}

/// 真机 4:4:4 硬件编解码测试：NVENC 4:4:4 编码（H.264 High 4:4:4 / HEVC RExT）与
/// Media Foundation HEVC 4:4:4 解码（AYUV → RGBA）。
///
/// 机器没有 NVENC 驱动/NVIDIA 适配器/HEVC 解码器时打印原因后跳过；有硬件时走完整流程。
#[cfg(all(test, windows))]
mod four_four_four_tests {
    use super::super::{EncoderConfig, InputFormat, NvencEncoder};
    use crate::codec::CodecKind;
    use crate::d3d11;
    use crate::decode::{H264HardwarePreference, H264OutputFormat, H264OutputMode, MfVideoDecoder};
    use crate::nvenc::NvencApi;
    use std::sync::Arc;

    const WIDTH: u32 = 320;
    const HEIGHT: u32 = 240;
    const FRAMES: u32 = 4;

    /// 串行化本模块的两个真机 NVENC 用例：并行测试线程过多时，驱动偶发在
    /// `nvEncOpenEncodeSessionEx` 返回 `NV_ENC_ERR_INVALID_VERSION`（同批已有多个
    /// GPU/MFT 用例同时在跑）；这里只让本模块的两个用例互斥，不改动其它测试。
    static NVENC_444_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 取本模块的串行化锁（毒化后仍继续，避免一个失败连带掩盖另一个）。
    fn lock_tests() -> std::sync::MutexGuard<'static, ()> {
        NVENC_444_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 打开 NVENC 会话；并行跑整包测试时驱动偶发 `NV_ENC_ERR_INVALID_VERSION`，短暂重试。
    fn open_session_retry(
        api: &'static NvencApi,
        d3d: &Arc<d3d11::D3d11>,
    ) -> Option<crate::nvenc::NvencSession<'static>> {
        for attempt in 0..10 {
            match api.open_session(d3d) {
                Ok(session) => return Some(session),
                Err(err) => {
                    eprintln!("[444 测试] open_session 第 {} 次失败：{err}", attempt + 1);
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
        }
        None
    }

    /// 创建 4:4:4 编码器；对同一驱动的并发竞态做短暂重试（仅测试夹具）。
    fn create_444_encoder(
        api: &'static NvencApi,
        d3d: &Arc<d3d11::D3d11>,
        kind: CodecKind,
    ) -> Option<NvencEncoder<'static>> {
        let config = EncoderConfig::new(WIDTH, HEIGHT, 30, 1500)
            .expect("配置合法")
            .with_codec(kind)
            .with_input_format(InputFormat::Bgra)
            .with_four_four_four(true);
        for attempt in 0..10 {
            match NvencEncoder::new(api, Arc::clone(d3d), config) {
                Ok(encoder) => return Some(encoder),
                Err(err) => {
                    eprintln!(
                        "[444 测试] {kind:?} 4:4:4 编码器第 {} 次创建失败：{err}",
                        attempt + 1
                    );
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
        }
        None
    }

    /// 载入 NVENC 并建 NVIDIA 设备；不可用时返回 `None`。
    fn load_api() -> Option<(&'static NvencApi, Arc<d3d11::D3d11>)> {
        let api: &'static NvencApi = match NvencApi::load() {
            Ok(api) => Box::leak(Box::new(api)),
            Err(err) => {
                eprintln!("跳过 4:4:4 真机测试：NVENC 驱动不可用（{err}）");
                return None;
            }
        };
        match d3d11::create_nvidia() {
            Ok(d3d) => Some((api, Arc::new(d3d))),
            Err(err) => {
                eprintln!("跳过 4:4:4 真机测试：无可用 NVIDIA 适配器（{err}）");
                None
            }
        }
    }

    /// 四色测试图（BGRA）：上 1/4 白、下 1/4 黑、中左蓝、中右红。
    fn color_bars() -> Vec<u8> {
        let mut pixels = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let i = ((y * WIDTH + x) * 4) as usize;
                let (b, g, r) = if y < HEIGHT / 4 {
                    (255, 255, 255)
                } else if y >= HEIGHT * 3 / 4 {
                    (0, 0, 0)
                } else if x < WIDTH / 2 {
                    // 中左：纯蓝（BGRA: B=255）。
                    (255, 0, 0)
                } else {
                    // 中右：纯红（BGRA: R=255）。
                    (0, 0, 255)
                };
                pixels[i] = b;
                pixels[i + 1] = g;
                pixels[i + 2] = r;
                pixels[i + 3] = 255;
            }
        }
        pixels
    }

    /// 取第一个 H.264 SPS（NAL 类型 7）的 RBSP（去掉起始码、NAL 头与防竞争字节）。
    fn h264_sps_rbsp(annex_b: &[u8]) -> Option<Vec<u8>> {
        let start_code = |at: usize| -> Option<usize> {
            let b = annex_b.get(at..at + 4)?;
            if b == [0, 0, 0, 1] {
                Some(4)
            } else if annex_b.get(at..at + 3)? == [0, 0, 1] {
                Some(3)
            } else {
                None
            }
        };
        let mut i = 0usize;
        while i + 4 < annex_b.len() {
            let Some(code_len) = start_code(i) else {
                i += 1;
                continue;
            };
            let header_at = i + code_len;
            let header = *annex_b.get(header_at)?;
            if header & 0x1F != 7 {
                i = header_at;
                continue;
            }
            let payload_start = header_at + 1;
            let mut payload_end = annex_b.len();
            let mut j = payload_start;
            while j + 3 <= annex_b.len() {
                if start_code(j).is_some() {
                    payload_end = j;
                    break;
                }
                j += 1;
            }
            // 去防竞争字节：00 00 03 -> 00 00。
            let mut rbsp = Vec::with_capacity(payload_end - payload_start);
            let mut k = payload_start;
            while k < payload_end {
                if k + 2 < payload_end
                    && annex_b[k] == 0
                    && annex_b[k + 1] == 0
                    && annex_b[k + 2] == 3
                {
                    rbsp.push(0);
                    rbsp.push(0);
                    k += 3;
                } else {
                    rbsp.push(annex_b[k]);
                    k += 1;
                }
            }
            return Some(rbsp);
        }
        None
    }

    /// 最小 Exp-Golomb 位读取器（只服务 SPS 头几个字段）。
    struct Bits<'a> {
        data: &'a [u8],
        bit: usize,
    }

    impl<'a> Bits<'a> {
        fn new(data: &'a [u8]) -> Self {
            Self { data, bit: 0 }
        }

        fn u(&mut self, count: u32) -> Option<u32> {
            let mut value = 0u32;
            for _ in 0..count {
                let byte = *self.data.get(self.bit / 8)?;
                let bit = (byte >> (7 - (self.bit % 8))) & 1;
                value = (value << 1) | u32::from(bit);
                self.bit += 1;
            }
            Some(value)
        }

        fn ue(&mut self) -> Option<u32> {
            let mut zeros = 0u32;
            while self.u(1)? == 0 {
                zeros = zeros.checked_add(1)?;
                if zeros > 31 {
                    return None;
                }
            }
            let suffix = if zeros == 0 { 0 } else { self.u(zeros)? };
            Some(((1u32 << zeros) - 1).checked_add(suffix)?)
        }
    }

    #[test]
    fn nvenc_h264_444_sps_declares_high_444_and_chroma_3_on_real_hardware() {
        let _guard = lock_tests();
        let Some((api, d3d)) = load_api() else {
            return;
        };
        let Some(session) = open_session_retry(api, &d3d) else {
            eprintln!("跳过 H.264 4:4:4 真机测试：NVENC 会话创建失败");
            return;
        };
        let supported = api.supports_444(&session, CodecKind::H264);
        drop(session);
        if !supported {
            eprintln!("跳过 H.264 4:4:4 真机测试：驱动不支持");
            return;
        }
        let Some(mut encoder) = create_444_encoder(api, &d3d, CodecKind::H264) else {
            eprintln!("跳过 H.264 4:4:4 真机测试：编码器创建失败");
            return;
        };
        assert!(encoder.four_four_four());
        encoder.upload_bgra(&color_bars()).expect("上传测试图");
        let packet = encoder.encode(true).expect("编码 IDR");
        assert!(packet.keyframe, "首帧应为关键帧");
        let rbsp = h264_sps_rbsp(&packet.data).expect("码流应含 SPS");
        let mut bits = Bits::new(&rbsp);
        assert_eq!(
            bits.u(8),
            Some(244),
            "profile_idc 应为 High 4:4:4 Predictive(244)"
        );
        let _constraints = bits.u(8);
        let _level = bits.u(8);
        let _sps_id = bits.ue();
        assert_eq!(bits.ue(), Some(3), "SPS chroma_format_idc 应为 3（4:4:4）");
    }

    #[test]
    fn nvenc_hevc_444_bitstream_decodes_to_rgba_on_real_hardware() {
        let _guard = lock_tests();
        let Some((api, d3d)) = load_api() else {
            return;
        };
        let Some(session) = open_session_retry(api, &d3d) else {
            eprintln!("跳过 HEVC 4:4:4 真机测试：NVENC 会话创建失败");
            return;
        };
        let supported = api.supports_444(&session, CodecKind::H265);
        drop(session);
        if !supported {
            eprintln!("跳过 HEVC 4:4:4 真机测试：驱动不支持");
            return;
        }
        let Some(mut encoder) = create_444_encoder(api, &d3d, CodecKind::H265) else {
            eprintln!("跳过 HEVC 4:4:4 真机测试：编码器创建失败");
            return;
        };
        let bars = color_bars();
        let mut packets = Vec::new();
        for frame in 0..FRAMES {
            encoder.upload_bgra(&bars).expect("上传测试图");
            let packet = encoder.encode(frame == 0).expect("编码 4:4:4 帧");
            assert_eq!(packet.keyframe, frame == 0, "只有首帧是关键帧");
            assert!(packet.payload_len() > 0, "4:4:4 帧不应为空");
            packets.push(packet.data);
        }
        // 本机内置 4:4:4 探测码流应能解出画面（与客户端控制器能力声明一致）。
        assert!(
            crate::decode::probe_hevc_444_decode(),
            "HEVC 4:4:4 能解码时 probe_hevc_444_decode 应返回 true"
        );

        for preference in [
            H264HardwarePreference::Software,
            H264HardwarePreference::Auto,
        ] {
            for mode in [
                H264OutputMode::Rgba,
                H264OutputMode::Nv12,
                H264OutputMode::GpuShared,
            ] {
                let Ok(mut decoder) = MfVideoDecoder::new_with_codec_preference_and_output(
                    WIDTH,
                    HEIGHT,
                    CodecKind::H265,
                    preference,
                    mode,
                ) else {
                    eprintln!("跳过 HEVC 4:4:4 解码测试：本机没有可用的 HEVC 解码器");
                    return;
                };
                let mut last = None;
                for packet in &packets {
                    if let Some(frame) = decoder.decode(packet).expect("HEVC 4:4:4 解码") {
                        last = Some(frame);
                    }
                }
                let frame = last.expect("4 帧 HEVC 4:4:4 应解出至少一帧");
                assert_eq!((frame.width, frame.height), (WIDTH, HEIGHT));
                assert_eq!(frame.rgba.len(), (WIDTH * HEIGHT * 4) as usize);
                assert!(frame.nv12.is_none(), "4:4:4 不能压成 NV12");
                assert!(frame.gpu.is_none(), "4:4:4 走 CPU RGBA 输出");
                assert_eq!(
                    decoder.negotiated().2,
                    H264OutputFormat::Ayuv,
                    "4:4:4 码流应协商到 AYUV 输出并在内部转 RGBA"
                );
                let pixel = |x: u32, y: u32| -> [u8; 4] {
                    let i = ((y * WIDTH + x) * 4) as usize;
                    [
                        frame.rgba[i],
                        frame.rgba[i + 1],
                        frame.rgba[i + 2],
                        frame.rgba[i + 3],
                    ]
                };
                let blue = pixel(WIDTH / 4, HEIGHT / 2);
                let red = pixel(WIDTH * 3 / 4, HEIGHT / 2);
                let white = pixel(8, 8);
                let black = pixel(8, HEIGHT - 8);
                assert!(
                    blue[2] > 235 && blue[0] < 20 && blue[1] < 20,
                    "蓝色色块解码偏差过大：{blue:?}（pref={preference:?} mode={mode:?}）"
                );
                assert!(
                    red[0] > 235 && red[2] < 20 && red[1] < 20,
                    "红色色块解码偏差过大：{red:?}（pref={preference:?} mode={mode:?}）"
                );
                assert!(
                    white[0] > 240 && white[1] > 240 && white[2] > 240,
                    "白色色块解码偏差过大：{white:?}"
                );
                assert!(
                    black[0] < 16 && black[1] < 16 && black[2] < 16,
                    "黑色色块解码偏差过大：{black:?}"
                );
            }
        }
    }
}
