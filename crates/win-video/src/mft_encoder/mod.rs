//! Media Foundation **硬件编码器**（Intel Quick Sync / NVIDIA / AMD），H.264 或 H.265。
//!
//! # 为什么需要这个后端
//!
//! Intel HD 630 没有 NVENC，现有路径会回退到 VP9 软件编码（实测 113 ms/帧）。
//! Windows 上 Intel 核显通过 Quick Sync Video 注册了硬件编码器 MFT（`MFVideoFormat_H264`，
//! 或 HEVC 的 `MFVideoFormat_HEVC` / `MFVideoFormat_HEVC_ES`）；本模块用
//! `MFTEnumEx(MFT_ENUM_FLAG_HARDWARE)` 找到它，把 RGBA/NV12 交给 GPU 编码，输出 Annex B 码流。
//!
//! # 输入/输出约定
//!
//! - 输入：`width × height` 的 **RGBA8**（与 remote 的采集侧一致），CPU 转
//!   NV12（BT.709 limited range，与 [`crate::nvenc`] / [`crate::decode`] 同一套常数）。
//! - 输出：[`EncodedPacket`]：`data` = **4 字节大端长度前缀 + Annex B**，与
//!   NVENC 后端逐字节同构；`keyframe` 由码流里的关键帧 NAL 判定（H.264 IDR / H.265
//!   IRAP）。MFT 若输出 AVCC，会先转成 Annex B。关键帧会自动确保带参数集。
//!
//! # 硬件路径只选硬件；软件 H.264 是显式回退
//!
//! [`MfVideoEncoder::new`] / [`MfVideoEncoder::new_codec`] **只枚举
//! `MFT_ENUM_FLAG_HARDWARE`**；一个都没有就返回错误，不会静默选择软件 MFT——那会把
//! 「硬件编码」变成「更慢的软件编码」，回退策略由上层显式决定。
//!
//! 没有硬件编码器时，上层可以调用 [`MfVideoEncoder::new_software`] 走 **Windows
//! 自带的同步软件 H.264 编码器 MFT**（`H264 Encoder MFT`，CLSID
//! `6CA50344-051A-4DED-9779-A43305165E35`，Win7+ 随系统提供）：纯 CPU 输入 NV12（不需要
//! D3D11 设备管理器，不绑定 `MFT_MESSAGE_SET_D3D_MANAGER`），输出 Annex B 标准 H.264
//! 4:2:0——两端都能硬解，比落到 VP9 4:4:4 软件编码（实测仅约 9 fps）快一个数量级。
//! 它与硬件路径共用同一套 RGBA→NV12 转换、媒体类型协商、码率/关键帧控制与 Annex B
//! 归一化，只有「枚举/选择 MFT + 不绑设备」这一段不同。
//!
//! # 运行期改码率/帧率
//!
//! 优先走 `ICodecAPI`（峰值受限 VBR + mean/max bitrate / frame rate）。不重建 MFT、
//! 不强制 IDR；MFT 不支持时返回明确错误，不假装成功。**码率控制默认用峰值受限 VBR
//! 而不是 CBR**：Intel QSV 的 CBR 会给静止画面插填充把码流灌到目标码率（实测
//! 1080p@30fps、目标 8 Mbps 时静止帧仍是 ~21.6 KB/帧），远程桌面一静止就白占链路。
//!
//! # 无限 GOP（不周期插 IDR）
//!
//! 初始化时把 `CODECAPI_AVEncMPVGOPSize` 设成 `0xFFFFFFFF`（并在输出类型上声明
//! `MF_MT_MAX_KEYFRAME_SPACING` 兜底），见 [`configure_gop`]。QSV MFT 的默认 GOP 是 ~120 帧
//! （本机实测 82–128 帧一张 IDR，与墙钟无关），1080p 单张 ~500 KB、**4K 单张 3–4 MB**；
//! 引擎本身已按需发 IDR（首帧 / `RequestKeyframe` / 切显示器·画质 / 几何变化）+ 10 s 周期
//! 兜底，NVENC 侧还有 intra refresh。留着默认 GOP 只会给「网络稳定」的会话平添每 2–5 秒一次
//! 的 3–4 MB 尖峰（压测实测 IDR 占出码 30–32%）。显式强制关键帧（`AVEncVideoForceKeyFrame`）
//! 与首个 IDR 不受影响。属性支持度按尽力而为处理：设不进去只记 `debug`，绝不因此让编码器
//! 创建失败。intra refresh（见下节）不改变这里的无限 GOP 行为。
//!
//! # 渐进式帧内刷新（intra-refresh / GDR）
//!
//! 与 NVENC 路径（`nvenc::encoder` 的 `INTRA_REFRESH_SECONDS = 1` / `intra_refresh_frames`）
//! 对齐：期望一轮刷新覆盖 `fps × 1` 帧（每秒刷完整屏一次），每帧刷新约 `1/fps` 画面
//! （见 [`intra_refresh`] 的纯函数，用于日志/观测/单测）。
//!
//! Windows CodecAPI 里对应的属性**只有** `CODECAPI_AVEncVideoGradualIntraRefresh`
//! （`codecapi.h` / `windows` 0.62 导出；并没有 `CODECAPI_AVEncVideoIntraRefresh`），且它只是
//! **布尔开关**，没有周期帧数/每帧比例参数，实际刷新节奏由厂商 MFT 决定。配置点在
//! [`configure_intra_refresh`]（硬件路径，在媒体类型协商前）：
//!
//! - **只对硬件 MFT 尝试**；软件 MFT（`H264 Encoder MFT`）按策略一律不启用——它虽对
//!   `IsSupported` / `SetValue(VT_UI4(1))` 返回成功，语义无保证，软件编码继续靠引擎的
//!   10 s 周期 IDR 兜底。
//! - 依次尝试 `VT_BOOL(VARIANT_TRUE)` 与 `VT_UI4(1)`；**只有 `SetValue` 成功且 `GetValue`
//!   回读为非零**才计为启用（[`MfVideoEncoder::intra_refresh_enabled`]）。任何失败都只记
//!   `debug`，绝不导致编码器创建失败。
//! - **不改无限 GOP**：`CODECAPI_AVEncMPVGOPSize` 恒为 `u32::MAX`（[`configure_gop`] 通过
//!   [`intra_refresh::gop_size_with_intra_refresh`] 取值），与 intra refresh、引擎侧 10 s
//!   周期 IDR 兜底三者互不覆盖。
//! - 本机实测（Intel Graphics 32.0.101.9033 + NVIDIA RTX 5070 Ti 32.0.16.2124）：
//!   - NVIDIA H.264/HEVC MFT：`IsSupported` 成功；`VT_UI4(1)` 写入 `S_OK` 且回读
//!     `VT_UI4(1)`（生效）；`VT_BOOL(-1)` 返回 `E_INVALIDARG`。
//!   - Intel QSV H.264 MFT：`IsSupported` 成功；`VT_BOOL(TRUE)` 返回 `S_OK` 但回读仍为 0；
//!     媒体类型协商后 `VT_UI4(1)` 也返回 `S_OK` 而回读仍为 0（未生效）；协商前
//!     `VT_UI4(1)` 返回 `E_INVALIDARG`。故本机 QSV `supports_intra_refresh() == true`、
//!     `intra_refresh_enabled() == false`，继续靠周期 IDR 兜底。
//!   - 软件 `H264 Encoder MFT`：`IsSupported` 成功、`VT_UI4(1)` 写入后回读 1，但按策略不启用。
//!   - `CODECAPI_AVEncVideoMaxKeyframeDistance` 在 NVIDIA / Intel MFT 上 `IsSupported` 均失败，
//!     未使用；也不臆造其他 GUID。

mod bitstream;
// 纯 RGBA→NV12 转换：补丁模式（`capture::patches`）复用它，故对 crate 内可见。
pub(crate) mod convert;
mod device;
mod intra_refresh;
mod mfplat;
mod video_processor;

use crate::capture::CapturedTexture;
use crate::codec::CodecKind;
use crate::d3d11;
use crate::nvenc::EncodedPacket;
use crate::WinVideoError;
use intra_refresh::IntraRefreshOutcome;
use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{Interface as _, GUID, PWSTR};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_TEXTURE2D_DESC};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_PeakConstrainedVBR,
    eAVEncH265VProfile_Main_420_8, CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonLowLatency,
    CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQuality,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncMaxFrameRate, CODECAPI_AVEncVideoForceKeyFrame,
    CODECAPI_AVEncVideoGradualIntraRefresh, CODECAPI_AVEncVideoMaxQP,
    CODECAPI_AVEncVideoOutputFrameRate, ICodecAPI, IMFActivate, IMFMediaEventGenerator,
    IMFMediaType, IMFSample, IMFTransform, METransformHaveOutput, METransformNeedInput,
    MFMediaType_Video, MFNominalRange_16_235, MFT_FRIENDLY_NAME_Attribute,
    MFT_TRANSFORM_CLSID_Attribute, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_HEVC_ES,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransFunc_709,
    MFVideoTransferMatrix_BT709, MFT_ENUM_FLAG_ALL, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_EVENT_FLAG_NO_WAIT,
    MF_E_NOTACCEPTING, MF_E_NO_EVENTS_AVAILABLE, MF_E_NO_MORE_TYPES,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MAX_KEYFRAME_SPACING, MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE,
    MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_I4, VT_UI4, VT_UI8};

/// Media Foundation 的时间基（100ns/秒）。
const HNS_PER_SECOND: i64 = 10_000_000;
/// 枚举输出类型的安全上限。
const MAX_OUTPUT_TYPES: u32 = 64;
/// 异步 MFT 等待事件的超时（避免驱动异常时永久阻塞编码线程）。
const EVENT_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
/// 异步事件轮询间隔。
///
/// 有意取亚毫秒值：进程启动时已用 `timeBeginPeriod(1)` 把定时器粒度降到 1 ms，
/// 但 500 µs 在未生效的机器上仍会按 1 ms 粒度休眠，不会更糟；配合
/// `METransformHaveOutput` 的到达节奏，比固定 1 ms 少一次多余休眠。
const EVENT_POLL_INTERVAL: Duration = Duration::from_micros(500);

/// 峰值受限 VBR 的平均码率占目标码率的百分比。
///
/// 目标码率（`EncodeRates::bitrate_kbps` / 档位上限）当作**峰值**：复杂画面可以打到
/// 它，静止/简单画面则明显低于它。远程桌面绝大多数时间属于后者。
const VBR_MEAN_PERCENT: u32 = 70;

/// 枚举到的一个 H.264 编码器 MFT。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderMftInfo {
    /// `MFT_FRIENDLY_NAME_Attribute`。
    pub name: String,
    /// `MFT_TRANSFORM_CLSID_Attribute` 的可读形式。
    pub clsid: String,
    /// 是否来自硬件枚举（`MFT_ENUM_FLAG_HARDWARE`）。
    pub hardware: bool,
}

/// 一个编码器实例（硬件 H.264/H.265，或软件 H.264）。
pub struct MfVideoEncoder {
    transform: IMFTransform,
    /// 编码器 MFT 绑定的 D3D11 设备与设备管理器；必须活到 MFT 销毁。
    ///
    /// 软件 H.264 编码器（[`MfVideoEncoder::new_software`]）是纯 CPU 变换器，既不绑定
    /// 设备管理器也不持有 D3D11 设备，此字段为 `None`。
    encode_device: Option<device::EncodeDevice>,
    /// 编码器暴露的 `ICodecAPI`；运行期改码率/帧率/强制关键帧都靠它。
    codec: Option<ICodecAPI>,
    /// 本编码器实例的编码标准。
    kind: CodecKind,
    /// 异步 MFT 的事件源（Intel QSV 是异步的）。
    events: Option<IMFMediaEventGenerator>,
    /// 上一次事件循环里 MFT 已经请求输入、但当时没有新样本可喂。
    needs_input: bool,
    name: String,
    clsid: String,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    /// 输出流是否由 MFT 自己分配样本。
    provides_samples: bool,
    /// 调用方需要提供的输出缓冲区大小。
    output_buffer_size: u32,
    /// 复用的 NV12 输入缓冲（CPU 路径）。
    nv12: Vec<u8>,
    /// GPU 路径的 BGRA→NV12 转换器；首次 `encode_texture` 时按输入尺寸懒建。
    video: Option<video_processor::Nv12Converter>,
    /// 输出媒体类型里带的 SPS/PPS（Annex B），必要时前置到关键帧。
    sequence_header: Vec<u8>,
    /// 硬件 MFT 是否声明支持 `CODECAPI_AVEncVideoGradualIntraRefresh`；软件路径恒 false。
    intra_refresh_supported: bool,
    /// intra refresh 的最终结论（只有 [`IntraRefreshOutcome::Enabled`] 表示写入并回读确认）。
    intra_refresh: IntraRefreshOutcome,
    next_pts: i64,
    frame_duration: i64,
    /// 最近一帧 `rgba_to_nv12` 的耗时（毫秒），仅供诊断。
    last_convert_ms: u32,
    /// 最近一帧 MFT 处理（建样本 + ProcessInput/ProcessOutput + Annex B 归一化）
    /// 的耗时（毫秒），仅供诊断。
    last_mft_ms: u32,
}

/// 旧名字：H.264 编码器（就是 [`MfVideoEncoder`]，`new` 默认建 H.264）。
pub type MftH264Encoder = MfVideoEncoder;

impl std::fmt::Debug for MfVideoEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MfVideoEncoder")
            .field("codec", &self.kind)
            .field("name", &self.name)
            .field("adapter", &self.adapter_name())
            .field("software", &self.is_software())
            .field("size", &(self.width, self.height))
            .field("fps", &self.fps)
            .field("bitrate_kbps", &self.bitrate_kbps)
            .field("intra_refresh", &self.intra_refresh)
            .finish_non_exhaustive()
    }
}

// SAFETY: `MfVideoEncoder` 独占持有进程内编码器 MFT 与它的 `ICodecAPI`；结构体
// 不实现 `Sync`，`encode_rgba`/`set_*` 都取 `&mut self`，所以同一时刻只有一个
// 线程访问 COM 对象。编码任务把它移进 `spawn_blocking` 后不会跨线程共享。
unsafe impl Send for MfVideoEncoder {}

/// 编译期断言：编码器必须能移进独占的编码线程。
const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<MfVideoEncoder>();
};

/// 系统自带软件 H.264 编码器 MFT 的 CLSID（`CLSID_CMSH264EncoderMFT`，Win7+ 随系统提供）。
///
/// 与 [`clsid`] 的输出同格式（大写、带连字符）。
pub const SOFTWARE_H264_ENCODER_CLSID: &str = "6CA50344-051A-4DED-9779-A43305165E35";

/// 枚举指定标准的硬件/全部编码器 MFT。
///
/// `hardware_only == true` 时只用 `MFT_ENUM_FLAG_HARDWARE`（生产硬件路径）；
/// `false` 时用 `MFT_ENUM_FLAG_ALL`，把硬件/软件 MFT 都列出来，并按硬件枚举结果
/// （CLSID 是否命中 `MFT_ENUM_FLAG_HARDWARE`）准确标注 [`EncoderMftInfo::hardware`]。
///
/// H.265 的输出 subtype 先试 `MFVideoFormat_HEVC`、再试 `MFVideoFormat_HEVC_ES`
/// （不同厂商注册的 subtype 不一致），并按 CLSID 去重。
///
/// # Errors
/// `mfplat.dll` 缺失 / 缺 `MFTEnumEx`、或枚举本身失败时返回 [`WinVideoError::Encode`]。
pub fn enumerate_encoders(
    codec: CodecKind,
    hardware_only: bool,
) -> Result<Vec<EncoderMftInfo>, WinVideoError> {
    ensure_com_initialized()?;
    let activates = enumerate_activates(codec, hardware_only)?;
    let hardware_ids: HashSet<String> = if hardware_only {
        HashSet::new()
    } else {
        enumerate_activates(codec, true)?
            .iter()
            .map(clsid)
            .collect()
    };
    Ok(activates
        .iter()
        .map(|activate| {
            let id = clsid(activate);
            let hardware = hardware_only || hardware_ids.contains(&id);
            EncoderMftInfo {
                name: friendly_name(activate),
                clsid: id,
                hardware,
            }
        })
        .collect())
}

/// 枚举 H.264 编码器 MFT（[`enumerate_encoders`] 的 H.264 包装）。
///
/// # Errors
/// 同 [`enumerate_encoders`]。
pub fn enumerate_h264_encoders(hardware_only: bool) -> Result<Vec<EncoderMftInfo>, WinVideoError> {
    enumerate_encoders(CodecKind::H264, hardware_only)
}

/// 枚举**软件** H.264 编码器 MFT（排除硬件 MFT，Windows 自带同步软件编码器排在最前）。
///
/// 供上层做**廉价探测**：只枚举、不激活。用 `MFT_ENUM_FLAG_SYNCMFT` 过滤出同步 MFT
/// （[`MfVideoEncoder::new_software`] 的 CPU 同步路径只能驱动同步 MFT），再用硬件枚举
/// 结果排除硬件 MFT（个别硬件编码器也可能注册成同步）。结果按
/// [`software_encoder_rank`] 排序。
///
/// # Errors
/// 同 [`enumerate_encoders`]。
pub fn enumerate_software_h264_encoders() -> Result<Vec<EncoderMftInfo>, WinVideoError> {
    ensure_com_initialized()?;
    let activates = enumerate_software_activates(CodecKind::H264)?;
    Ok(activates
        .iter()
        .map(|activate| EncoderMftInfo {
            name: friendly_name(activate),
            clsid: clsid(activate),
            hardware: false,
        })
        .collect())
}

/// 枚举可作为 CPU 同步软件编码器候选的 MFT 激活对象（排除硬件 MFT，已按优先级排序）。
fn enumerate_software_activates(codec: CodecKind) -> Result<Vec<IMFActivate>, WinVideoError> {
    ensure_com_initialized()?;
    mfplat::ensure_started()?;
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    // 只列同步 MFT：异步软件 MFT（如 `Microsoft AVC DX12 Encoder`）需要 D3D12 表面或
    // 事件模型，CPU 同步路径驱动不了，枚举阶段就排除。
    let flags = u32::try_from(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0).unwrap_or(0);
    let hardware_ids: HashSet<String> = enumerate_activates(codec, true)?
        .iter()
        .map(clsid)
        .collect();
    let mut activates = Vec::new();
    let mut seen = HashSet::new();
    for subtype in encoder_output_subtypes(codec) {
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: *subtype,
        };
        for activate in mfplat::enumerate_encoders(flags, &input, &output)? {
            let id = clsid(&activate);
            if hardware_ids.contains(&id) || !seen.insert(id) {
                continue;
            }
            activates.push(activate);
        }
    }
    activates
        .sort_by_key(|activate| software_encoder_rank(&friendly_name(activate), &clsid(activate)));
    Ok(activates)
}

/// 软件编码器候选的优先级（越小越优先）。
///
/// `0` = Windows 自带 `H264 Encoder MFT`（实测唯一能稳定 CPU 同步编码的软件 MFT）；
/// `1` = 其它同步软件 MFT（逐个尝试）；`2` = 已知需要 D3D12 表面的 `Microsoft AVC DX12 Encoder`。
fn software_encoder_rank(name: &str, clsid_text: &str) -> u8 {
    let lowered = name.to_lowercase();
    if clsid_text.eq_ignore_ascii_case(SOFTWARE_H264_ENCODER_CLSID)
        || lowered.contains("h264 encoder mft")
    {
        0
    } else if lowered.contains("dx12") {
        2
    } else {
        1
    }
}

/// 某个标准在编码器 MFT 上的输出 subtype 候选（按尝试顺序）。
fn encoder_output_subtypes(codec: CodecKind) -> &'static [GUID] {
    match codec {
        CodecKind::H264 => &[MFVideoFormat_H264],
        CodecKind::H265 => &[MFVideoFormat_HEVC, MFVideoFormat_HEVC_ES],
    }
}

/// 按过滤条件枚举编码器激活对象（H.265 会合并两个输出 subtype 并按 CLSID 去重）。
fn enumerate_activates(
    codec: CodecKind,
    hardware_only: bool,
) -> Result<Vec<IMFActivate>, WinVideoError> {
    ensure_com_initialized()?;
    mfplat::ensure_started()?;
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let base = if hardware_only {
        MFT_ENUM_FLAG_HARDWARE.0
    } else {
        MFT_ENUM_FLAG_ALL.0
    };
    let flags = u32::try_from(base | MFT_ENUM_FLAG_SORTANDFILTER.0).unwrap_or(0);

    let subtypes = encoder_output_subtypes(codec);
    let mut activates = Vec::new();
    let mut seen = HashSet::new();
    for subtype in subtypes {
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: *subtype,
        };
        for activate in mfplat::enumerate_encoders(flags, &input, &output)? {
            // 同一个 MFT 可能同时注册 HEVC 与 HEVC_ES，按 CLSID 去重。
            let id = clsid(&activate);
            if seen.insert(id) {
                activates.push(activate);
            }
        }
    }
    Ok(activates)
}

/// 读取激活对象的友好名称（`CoTaskMemAlloc` 分配，读完释放）。
fn friendly_name(activate: &IMFActivate) -> String {
    let mut name = PWSTR::null();
    let mut length = 0u32;
    // SAFETY: `name` / `length` 指向本栈帧；成功时字符串由 CoTaskMemAlloc 分配。
    let result = unsafe {
        activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &raw mut name, &raw mut length)
    };
    if result.is_err() || name.is_null() {
        return "（无名称）".to_owned();
    }
    // SAFETY: 成功路径保证 `name` 是以 NUL 结尾的 UTF-16 字符串。
    let text = unsafe { name.to_string() }.unwrap_or_default();
    // SAFETY: 与 GetAllocatedString 配对，释放 CoTaskMemAlloc 分配的内存。
    unsafe { CoTaskMemFree(Some(name.0.cast::<c_void>().cast_const())) };
    text
}

/// 读取激活对象的 CLSID。
fn clsid(activate: &IMFActivate) -> String {
    // SAFETY: `activate` 有效；失败时返回占位字符串。
    match unsafe { activate.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) } {
        Ok(guid) => format!("{guid:?}"),
        Err(_) => "（未知 CLSID）".to_owned(),
    }
}

impl MfVideoEncoder {
    /// 创建并初始化一个硬件 H.264 编码器（旧接口，行为不变）。
    ///
    /// 优先选择名称含 `Intel` / `Quick Sync` 的 MFT，其次任意硬件 H.264 编码器。
    ///
    /// # Errors
    /// 尺寸/帧率/码率非法、没有硬件 H.264 编码器 MFT、激活失败、媒体类型被
    /// 拒绝或 Media Foundation 初始化失败时返回 [`WinVideoError::Encode`]。
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, WinVideoError> {
        Self::new_codec(width, height, fps, bitrate_kbps, CodecKind::H264)
    }

    /// 创建指定标准（H.264 / H.265）的硬件编码器。
    ///
    /// # Errors
    /// 参数非法、没有对应标准的硬件编码器 MFT、激活/媒体类型协商失败时返回
    /// [`WinVideoError::Encode`]。
    pub fn new_codec(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        codec: CodecKind,
    ) -> Result<Self, WinVideoError> {
        validate_config(width, height, fps, bitrate_kbps)?;
        ensure_com_initialized()?;
        let encode_device = device::create()?;
        Self::with_device(encode_device, codec, width, height, fps, bitrate_kbps)
    }

    /// 用调用方提供的 D3D11 设备创建硬件 H.264 编码器（旧接口，行为不变）。
    ///
    /// GPU 纹理路径（[`MfVideoEncoder::encode_texture`]）**必须**走这个构造函数：
    /// 采集纹理与编码器 MFT 的设备管理器必须处在同一个设备上（调用方可用
    /// 采集源的 [`CaptureSource::device`](crate::capture::CaptureSource::device)）。
    /// 传入的 `device` 会被 `Arc` 共享，不会重建或替换。
    ///
    /// # Errors
    /// 参数非法、没有硬件 H.264 编码器 MFT、设备管理器创建/绑定失败、媒体类型
    /// 被拒绝时返回 [`WinVideoError::Encode`]。
    pub fn new_with_device(
        device: Arc<d3d11::D3d11>,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, WinVideoError> {
        Self::new_with_device_codec(device, width, height, fps, bitrate_kbps, CodecKind::H264)
    }

    /// 用调用方提供的 D3D11 设备创建指定标准的硬件编码器。
    ///
    /// # Errors
    /// 同 [`Self::new_with_device`]（按 `codec` 选择 MFT）。
    pub fn new_with_device_codec(
        device: Arc<d3d11::D3d11>,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        codec: CodecKind,
    ) -> Result<Self, WinVideoError> {
        validate_config(width, height, fps, bitrate_kbps)?;
        ensure_com_initialized()?;
        let encode_device = device::create_with_device(device)?;
        Self::with_device(encode_device, codec, width, height, fps, bitrate_kbps)
    }

    /// 创建硬件 H.265/HEVC 编码器（独立设备）。
    ///
    /// # Errors
    /// 同 [`Self::new_codec`]。
    pub fn new_hevc(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, WinVideoError> {
        Self::new_codec(width, height, fps, bitrate_kbps, CodecKind::H265)
    }

    /// 用调用方设备创建硬件 H.265/HEVC 编码器。
    ///
    /// # Errors
    /// 同 [`Self::new_with_device_codec`]。
    pub fn new_hevc_with_device(
        device: Arc<d3d11::D3d11>,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, WinVideoError> {
        Self::new_with_device_codec(device, width, height, fps, bitrate_kbps, CodecKind::H265)
    }

    /// 创建 **Windows 自带软件 H.264 编码器**（CPU 输入 NV12，不需要 D3D11 设备）。
    ///
    /// # 什么时候用
    ///
    /// 本机没有 NVENC、也没有可用的硬件编码器 MFT 时，上层（client-gui）用这条路径
    /// 回退到**软件 H.264 4:2:0**，而不是落到 VP9 4:4:4 软件编码（实测仅约 9 fps）。
    /// 输出的仍是标准 H.264，两端都能硬解。
    ///
    /// # 可用的 MFT
    ///
    /// 只枚举**同步软件** MFT（`MFT_ENUM_FLAG_SYNCMFT`）并排除硬件 MFT，按
    /// [`software_encoder_rank`] 排序后逐个尝试：Windows 自带的 `H264 Encoder MFT`
    /// （CLSID [`SOFTWARE_H264_ENCODER_CLSID`]）排在最前。异步软件 MFT（例如需要
    /// D3D12 表面的 `Microsoft AVC DX12 Encoder`）被跳过——本路径是同步 CPU 输入。
    /// 不绑定 D3D11 设备管理器（发了 `MFT_MESSAGE_SET_D3D_MANAGER` 反而会失败）。
    ///
    /// # 与硬件路径的差异
    ///
    /// - 只能 H.264（软件 MFT 不提供 HEVC 编码）；
    /// - 没有 GPU 纹理路径：[`Self::encode_texture`] 返回错误，只能 [`Self::encode_rgba`]；
    /// - `set_bitrate` 实测在线生效且**不插 IDR**；`set_fps` 由 `ICodecAPI` 尽力而为，
    ///   不支持时返回明确错误（上层按现有 Intel MFT 口径保留逻辑帧率）。
    ///
    /// # Errors
    /// 参数非法、没有可用的同步软件 H.264 编码器 MFT、激活/媒体类型协商失败时返回
    /// [`WinVideoError::Encode`]。
    pub fn new_software(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, WinVideoError> {
        validate_config(width, height, fps, bitrate_kbps)?;
        ensure_com_initialized()?;
        let activates = enumerate_software_activates(CodecKind::H264)?;
        if activates.is_empty() {
            return Err(WinVideoError::Encode(
                "没有可用的软件 H.264 编码器 MFT（需要 Windows 自带的 H264 Encoder MFT）"
                    .to_owned(),
            ));
        }
        let mut errors = Vec::new();
        for activate in activates {
            let name = friendly_name(&activate);
            match Self::init(
                &activate,
                None,
                CodecKind::H264,
                width,
                height,
                fps,
                bitrate_kbps,
            ) {
                Ok(encoder) => return Ok(encoder),
                Err(err) => errors.push(format!("{name}: {err}")),
            }
        }
        Err(WinVideoError::Encode(format!(
            "软件 H.264 编码器初始化失败（{}）",
            errors.join("；")
        )))
    }

    /// 硬件路径入口：枚举/选择硬件 MFT、绑定 D3D11 设备管理器、协商媒体类型。
    fn with_device(
        encode_device: device::EncodeDevice,
        codec: CodecKind,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, WinVideoError> {
        ensure_com_initialized()?;
        let activates = enumerate_activates(codec, true)?;
        if activates.is_empty() {
            return Err(WinVideoError::Encode(format!(
                "没有可用的硬件 {} 编码器 MFT（需要 Intel QSV/NVIDIA/AMD 硬件编码器）",
                codec.label()
            )));
        }
        Self::init(
            select_preferred(&activates),
            Some(encode_device),
            codec,
            width,
            height,
            fps,
            bitrate_kbps,
        )
    }

    /// 公共初始化：激活 MFT、（硬件路径）绑定设备管理器、协商媒体类型并启动流。
    ///
    /// 硬件 MFT 走异步事件模型（Intel QSV）；软件 MFT 只允许同步 MFT——异步软件 MFT
    /// 直接报错，让 [`Self::new_software`] 尝试下一个候选。
    fn init(
        activate: &IMFActivate,
        encode_device: Option<device::EncodeDevice>,
        codec: CodecKind,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, WinVideoError> {
        let name = friendly_name(activate);
        let clsid = clsid(activate);
        // SAFETY: `activate` 是有效的 IMFActivate，激活出 IMFTransform。
        let transform: IMFTransform = unsafe { activate.ActivateObject() }
            .map_err(|err| encode_err("IMFActivate::ActivateObject", &err))?;
        let is_async = is_async_transform(&transform)?;
        let hardware = encode_device.is_some();
        if !hardware && is_async {
            return Err(WinVideoError::Encode(format!(
                "软件 MFT {name} 是异步 MFT，不支持 CPU 同步编码路径"
            )));
        }
        if let Some(encode_device) = &encode_device {
            // 硬件 MFT 需要 D3D11 设备管理器；必须在媒体类型之前绑定。
            // 软件 MFT 是纯 CPU 变换器，不能也不需要绑定。
            device::bind(encode_device, &transform)?;
        }

        // Intel QSV 是异步 MFT：必须走 METransformNeedInput/HaveOutput 事件模型。
        let events =
            if is_async {
                Some(transform.cast::<IMFMediaEventGenerator>().map_err(|err| {
                    encode_err("IMFMediaEventGenerator（异步 MFT 缺少事件源）", &err)
                })?)
            } else {
                None
            };

        let codec_api = transform.cast::<ICodecAPI>().ok();
        let mut intra_refresh_supported = false;
        let mut intra_refresh = IntraRefreshOutcome::Unsupported;
        if let Some(codec_api) = &codec_api {
            // intra refresh 先于默认参数配置：只写自己的属性，不改无限 GOP（见 configure_gop）。
            let refresh = configure_intra_refresh(codec_api, fps, hardware);
            intra_refresh_supported = refresh.supported;
            intra_refresh = refresh.outcome;
            configure_codec_defaults(
                codec_api,
                bitrate_kbps.saturating_mul(1000),
                fps,
                width,
                height,
                intra_refresh,
            );
        }

        configure_media_types(&transform, codec, width, height, fps, bitrate_kbps)?;

        // SAFETY: 媒体类型已设置；启动消息只影响 MFT 内部状态。
        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|err| encode_err("MFT_MESSAGE_NOTIFY_BEGIN_STREAMING", &err))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|err| encode_err("MFT_MESSAGE_NOTIFY_START_OF_STREAM", &err))?;
        }

        let sequence_header = read_sequence_header(&transform);
        let (provides_samples, output_buffer_size) = output_stream_info(&transform, width, height)?;

        tracing::info!(
            codec = codec.label(),
            mft = %name,
            clsid = %clsid,
            hardware,
            size = %format!("{width}x{height}"),
            fps,
            bitrate_kbps,
            intra_refresh_supported,
            intra_refresh = intra_refresh.is_enabled(),
            intra_refresh_frames = intra_refresh.period_frames(),
            "Media Foundation {}编码器已就绪",
            if hardware { "硬件" } else { "软件" }
        );

        Ok(Self {
            transform,
            encode_device,
            codec: codec_api,
            kind: codec,
            events,
            needs_input: false,
            name,
            clsid,
            width,
            height,
            fps,
            bitrate_kbps,
            provides_samples,
            output_buffer_size,
            nv12: Vec::new(),
            video: None,
            sequence_header,
            intra_refresh_supported,
            intra_refresh,
            next_pts: 0,
            frame_duration: HNS_PER_SECOND / i64::from(fps),
            last_convert_ms: 0,
            last_mft_ms: 0,
        })
    }

    /// 本编码器实例的编码标准。
    #[must_use]
    pub fn codec(&self) -> CodecKind {
        self.kind
    }

    /// 是否是**软件**编码器（[`Self::new_software`] 创建，CPU 输入、无 D3D11 设备）。
    #[must_use]
    pub fn is_software(&self) -> bool {
        self.encode_device.is_none()
    }

    /// 编码尺寸 `(width, height)`。
    #[must_use]
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// 当前目标码率（kbps）。
    #[must_use]
    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps
    }

    /// 当前目标帧率。
    #[must_use]
    pub fn fps(&self) -> u32 {
        self.fps
    }

    /// 实际使用的 MFT 友好名称。
    #[must_use]
    pub fn mft_name(&self) -> &str {
        &self.name
    }

    /// 实际使用的 MFT CLSID（可读形式）。
    #[must_use]
    pub fn mft_clsid(&self) -> &str {
        &self.clsid
    }

    /// 实际绑定的 D3D11 适配器名；软件编码器（无 D3D11 设备）返回 `"CPU"`。
    #[must_use]
    pub fn adapter_name(&self) -> &str {
        self.encode_device.as_ref().map_or("CPU", |encode_device| {
            encode_device.device.adapter.name.as_str()
        })
    }

    /// 最近一帧 RGBA→NV12 转换的耗时，单位毫秒。
    ///
    /// CPU 路径是 `convert::rgba_to_nv12` 的耗时；GPU 路径
    /// （[`MfVideoEncoder::encode_texture`]）是 `VideoProcessorBlt`（含首次
    /// 建转换器的开销）的耗时。只用于诊断，取整到毫秒。
    #[must_use]
    pub fn last_convert_ms(&self) -> u32 {
        self.last_convert_ms
    }

    /// 最近一帧 MFT 处理的耗时，单位毫秒。
    ///
    /// 覆盖建输入样本、`ProcessInput`/`ProcessOutput` 与 Annex B 归一化；同为
    /// 诊断读数，取整到毫秒。
    #[must_use]
    pub fn last_mft_ms(&self) -> u32 {
        self.last_mft_ms
    }

    /// 编码器是否**声明支持**渐进式帧内刷新（`CODECAPI_AVEncVideoGradualIntraRefresh`）。
    ///
    /// 仅硬件 MFT 且 `ICodecAPI::IsSupported` 成功时为 `true`；软件 MFT 路径按策略不启用，
    /// 恒为 `false`。声明支持不等于实际生效，是否生效看 [`Self::intra_refresh_enabled`]。
    #[must_use]
    pub fn supports_intra_refresh(&self) -> bool {
        self.intra_refresh_supported
    }

    /// 本次实例是否**真的启用**了 intra refresh（`SetValue` 成功且 `GetValue` 回读确认）。
    ///
    /// 为 `false` 时参考帧刷新由引擎的 10 s 周期 IDR 兜底；无限 GOP 策略不受影响。
    #[must_use]
    pub fn intra_refresh_enabled(&self) -> bool {
        self.intra_refresh.is_enabled()
    }

    /// 已启用 intra refresh 时一轮刷新覆盖的帧数（与 NVENC 对齐的 1 秒周期：`fps × 1`）。
    ///
    /// 未启用时为 0。MFT 侧属性只是布尔开关、没有周期参数，本值是与 NVENC 对齐的**期望**
    /// 周期（用于日志/观测），实际刷新节奏以厂商 MFT 为准。
    #[must_use]
    pub fn intra_refresh_period_frames(&self) -> u32 {
        self.intra_refresh.period_frames()
    }

    /// 编码一帧 RGBA8。
    ///
    /// `force_keyframe == true` 时必须产出 IDR + SPS/PPS；若编码器不支持强制
    /// 关键帧或实际输出不是 IDR，返回错误（不静默降级）。
    ///
    /// **可能返回空的 `data`**：部分硬件编码器有一帧流水线延迟，本次调用喂进去
    /// 的帧会在下一次 `encode_rgba` 才吐出来。调用方应跳过空包（它的 `keyframe`
    /// 为 false，且 `data` 为空）。
    ///
    /// # Errors
    /// RGBA 长度不足、码率/帧率非法、`ICodecAPI` 强制关键帧失败、MFT 处理失败
    /// 或码流格式无法识别时返回 [`WinVideoError::Encode`]。
    pub fn encode_rgba(
        &mut self,
        rgba: &[u8],
        force_keyframe: bool,
    ) -> Result<EncodedPacket, WinVideoError> {
        // 编码任务可能在线程池线程上运行：COM 初始化是线程局部的。
        ensure_com_initialized()?;
        let convert_started = Instant::now();
        convert::rgba_to_nv12(rgba, self.width, self.height, &mut self.nv12)?;
        self.last_convert_ms = elapsed_ms(convert_started);

        let sample = self.build_input_sample()?;
        self.process_sample(sample, force_keyframe)
    }

    /// 编码一帧**采集纹理**（GPU 路径）。
    ///
    /// 输入纹理必须是 BGRA8、且与编码器在**同一个 D3D11 设备**上（`Arc::ptr_eq`）。
    /// 内部用 D3D11 VideoProcessor 把它转换/缩放成 NV12（BT.709 limited），再用
    /// `MFCreateDXGISurfaceBuffer` 包成样本喂给 MFT；全程不经过 CPU 内存。
    ///
    /// 与 [`MfVideoEncoder::encode_rgba`] 共享关键帧请求、异步事件循环、Annex B
    /// 归一化与空包语义。
    ///
    /// # Errors
    /// 纹理格式/尺寸非法、设备不一致、VideoProcessor 初始化或 Blt 失败、GPU
    /// 表面缓冲创建失败、MFT 处理失败时返回 [`WinVideoError::Encode`]。任何 GPU
    /// 环节失败都**不会**静默回退 CPU——回退由上层决定。软件编码器没有 D3D11 设备，
    /// 调用本方法一律返回错误（只能走 [`Self::encode_rgba`]）。
    pub fn encode_texture(
        &mut self,
        frame: &CapturedTexture,
        force_keyframe: bool,
    ) -> Result<EncodedPacket, WinVideoError> {
        ensure_com_initialized()?;
        let Some(encode_device) = self.encode_device.as_ref() else {
            return Err(WinVideoError::Encode(
                "软件 H.264 编码器没有绑定 D3D11 设备，只能编码 CPU 帧".to_owned(),
            ));
        };
        if !Arc::ptr_eq(&frame.device, &encode_device.device) {
            return Err(WinVideoError::Encode(format!(
                "采集纹理与编码器不在同一个 D3D11 设备上（采集 {} vs 编码 {}）",
                frame.device.adapter.name, encode_device.device.adapter.name
            )));
        }
        if frame.width == 0 || frame.height == 0 {
            return Err(WinVideoError::Encode(format!(
                "采集纹理尺寸不能为 0：{}x{}",
                frame.width, frame.height
            )));
        }

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `frame.texture` 是有效纹理；`desc` 指向本栈帧。
        unsafe { frame.texture.GetDesc(&raw mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        {
            return Err(WinVideoError::Encode(format!(
                "GPU 编码只接受 BGRA8 纹理，收到 {:?}",
                desc.Format
            )));
        }
        if desc.Width == 0 || desc.Height == 0 {
            return Err(WinVideoError::Encode(format!(
                "采集纹理描述尺寸非法：{}x{}",
                desc.Width, desc.Height
            )));
        }

        let key = (desc.Width, desc.Height, desc.Format);
        let needs_rebuild = self
            .video
            .as_ref()
            .is_none_or(|converter| converter.input_key() != key);
        let convert_started = Instant::now();
        if needs_rebuild {
            self.video = Some(video_processor::Nv12Converter::new(
                &encode_device.device,
                desc.Width,
                desc.Height,
                desc.Format,
                self.width,
                self.height,
                self.fps,
            )?);
        }
        let converter = self
            .video
            .as_mut()
            .ok_or_else(|| WinVideoError::Encode("VideoProcessor 未初始化".to_owned()))?;
        let nv12 = converter.convert(frame)?;
        self.last_convert_ms = elapsed_ms(convert_started);

        let sample = self.build_texture_sample(&nv12)?;
        self.process_sample(sample, force_keyframe)
    }

    /// 公共的「样本 → 码流」处理：关键帧请求、异步/同步事件循环、Annex B 归一化。
    fn process_sample(
        &mut self,
        sample: IMFSample,
        force_keyframe: bool,
    ) -> Result<EncodedPacket, WinVideoError> {
        if force_keyframe {
            self.request_keyframe()?;
        }

        let mft_started = Instant::now();
        let raw = if self.events.is_some() {
            self.encode_async(sample)?
        } else {
            self.encode_sync(&sample)?
        };

        let annex_b = bitstream::normalize_to_annex_b(&raw)?;
        self.last_mft_ms = elapsed_ms(mft_started);
        if annex_b.is_empty() {
            // 编码器还在缓冲；调用方跳过本帧。
            return Ok(EncodedPacket {
                data: Vec::new(),
                keyframe: false,
            });
        }
        if bitstream::has_parameter_sets(&annex_b, self.kind) {
            self.sequence_header = bitstream::parameter_sets(&annex_b, self.kind);
        }
        let keyframe = bitstream::has_keyframe(&annex_b, self.kind);
        let payload = if keyframe
            && !bitstream::has_parameter_sets(&annex_b, self.kind)
            && !self.sequence_header.is_empty()
        {
            let mut with_headers =
                Vec::with_capacity(self.sequence_header.len().saturating_add(annex_b.len()));
            with_headers.extend_from_slice(&self.sequence_header);
            with_headers.extend_from_slice(&annex_b);
            with_headers
        } else {
            annex_b
        };
        if force_keyframe && !keyframe {
            return Err(WinVideoError::Encode(format!(
                "请求了关键帧，但编码器输出里没有 {} 关键帧 NAL",
                self.kind.label()
            )));
        }

        let size = u32::try_from(payload.len())
            .map_err(|_| WinVideoError::Encode("编码包超过 4 GiB".to_owned()))?;
        let mut data = Vec::with_capacity(4 + payload.len());
        data.extend_from_slice(&size.to_be_bytes());
        data.extend_from_slice(&payload);
        Ok(EncodedPacket { data, keyframe })
    }

    /// 运行期修改目标码率，**不重建 MFT、不强制 IDR**。
    ///
    /// **只改均值**（`CODECAPI_AVEncCommonMeanBitRate`），不再重设码率控制模式与峰值：
    /// 探针实测 Intel QSV 在运行期改模式/峰值会**强制插一个 IDR**，而 QoS 每秒都会动一次
    /// 码率——那正好变成「每秒一个关键帧」，是阶段 2/3 一直在消灭的带宽尖峰。峰值保持
    /// 会话创建时按档位设的上限，均值随闭环在它之下浮动。
    ///
    /// **VBV 缓冲大小同样不能在运行期改**：`encode_mft_probe` 实测，在 `set_bitrate`
    /// 之后再设 `CODECAPI_AVEncCommonBufferSize`，QSV 会给下一帧插一个 IDR
    /// （`keyframe=true`，违反「在线改码率不插 IDR」的契约）。所以缓冲只在构造时按
    /// 档位上限设一次；QoS 降码率后缓冲相对新码率会显得偏大，这是已知的取舍，
    /// 不能靠运行期缩小缓冲来修。
    ///
    /// # Errors
    /// MFT 未暴露 `ICodecAPI`、不支持 `CODECAPI_AVEncCommonMeanBitRate` 或
    /// `SetValue` 失败时返回 [`WinVideoError::Encode`]。
    pub fn set_bitrate(&mut self, kbps: u32) -> Result<(), WinVideoError> {
        if kbps == 0 {
            return Err(WinVideoError::Encode("码率不能为 0".to_owned()));
        }
        ensure_com_initialized()?;
        let codec = self.codec.as_ref().ok_or_else(|| {
            WinVideoError::Encode("MFT 未暴露 ICodecAPI，不支持运行期改码率".to_owned())
        })?;
        // SAFETY: `codec` 有效；`IsSupported` 只查询能力。
        if let Err(err) = unsafe { codec.IsSupported(&CODECAPI_AVEncCommonMeanBitRate) } {
            return Err(WinVideoError::Encode(format!(
                "编码器不支持运行期改码率（CODECAPI_AVEncCommonMeanBitRate）: {err}"
            )));
        }
        set_codec_u32(
            codec,
            &CODECAPI_AVEncCommonMeanBitRate,
            kbps.saturating_mul(1000),
        )
        .map_err(|err| WinVideoError::Encode(format!("设置目标码率失败: {err}")))?;
        self.bitrate_kbps = kbps;
        Ok(())
    }

    /// 运行期修改目标帧率，**不重建 MFT、不强制 IDR**。
    ///
    /// # Errors
    /// MFT 未暴露 `ICodecAPI`、不支持帧率属性或 `SetValue` 失败时返回
    /// [`WinVideoError::Encode`]（调用方据此决定是否重建编码器）。
    pub fn set_fps(&mut self, fps: u32) -> Result<(), WinVideoError> {
        if fps == 0 {
            return Err(WinVideoError::Encode("帧率不能为 0".to_owned()));
        }
        ensure_com_initialized()?;
        let codec = self.codec.as_ref().ok_or_else(|| {
            WinVideoError::Encode("MFT 未暴露 ICodecAPI，不支持运行期改帧率".to_owned())
        })?;
        let rate = (u64::from(fps) << 32) | 1;
        let mut last_error = None;
        let mut supported = false;
        let keys: [&GUID; 2] = [
            &CODECAPI_AVEncVideoOutputFrameRate,
            &CODECAPI_AVEncMaxFrameRate,
        ];
        for key in keys {
            // SAFETY: `codec` 有效；`IsSupported` 只查询能力。
            if unsafe { codec.IsSupported(key) }.is_err() {
                continue;
            }
            supported = true;
            match set_codec_u64(codec, key, rate) {
                Ok(()) => {
                    self.fps = fps;
                    self.frame_duration = HNS_PER_SECOND / i64::from(fps);
                    return Ok(());
                }
                Err(err) => last_error = Some(err),
            }
        }
        let detail =
            last_error.map_or_else(|| "没有可用的帧率属性".to_owned(), |err| err.to_string());
        Err(WinVideoError::Encode(format!(
            "编码器不支持运行期改帧率（supported={supported}）: {detail}"
        )))
    }

    /// 复用前清掉上一场会话残留的编码状态（**编码器复用池**用，见 `client-gui` 的
    /// `remote::encoder_reuse`）。
    ///
    /// # 异步 MFT：什么都不做（这是刻意的）
    ///
    /// QSV 是事件驱动的异步 MFT：`ProcessOutput` **只能**在 `METransformHaveOutput` 事件之后
    /// 调用。真机实测在队列为空时直接调 `ProcessOutput` 会返回 `E_UNEXPECTED (0x8000FFFF)`。
    /// 而引擎的 `encode_async` 在每次编码里已经把事件排空到 `MF_E_NO_EVENTS_AVAILABLE` 才返回，
    /// 所以会话结束时**不存在**残留输出或残留事件；这里再做任何「清空」动作只会破坏流状态。
    ///
    /// 同理**不发 `MFT_MESSAGE_COMMAND_FLUSH`**：实测 flush 之后即使补发
    /// `BEGIN_STREAMING` + `START_OF_STREAM`，QSV 也**不再产生 `METransformNeedInput`**，
    /// 复用后第一次编码会一直等到 `EVENT_WAIT_TIMEOUT`——复用池每场都会丢弃实例，等于没修。
    ///
    /// 复用后的第一帧由引擎强制 IDR（`crates/remote/src/controlled.rs` 的
    /// `force_keyframe = true`），编码器内部参考链从这一帧重新开始，与上一场 GOP 无关。
    ///
    /// # 同步 MFT：先把已产出的输出取走丢弃
    ///
    /// 同步 MFT 没有事件模型，`ProcessOutput` 可以无条件调用；把可能残留的输出丢掉，避免
    /// 新会话（新解码器）先收到一个解不出来的 P 帧。
    ///
    /// # Errors
    /// 同步路径取残留输出失败时返回错误；调用方应丢弃该实例、重新创建（复用池会这么做）。
    pub fn prepare_reuse(&mut self) -> Result<(), WinVideoError> {
        // 编码任务可能在线程池线程上运行：COM 初始化是线程局部的。
        ensure_com_initialized()?;
        if self.events.is_none() {
            let discarded = self.drain_output()?;
            if !discarded.is_empty() {
                tracing::debug!(
                    codec = self.kind.label(),
                    bytes = discarded.len(),
                    "丢弃上一场会话残留的编码输出（同步 MFT）"
                );
            }
        }
        Ok(())
    }

    /// 同步 MFT 路径（支持同步 ProcessInput/ProcessOutput 的实现）。
    fn encode_sync(&mut self, sample: &IMFSample) -> Result<Vec<u8>, WinVideoError> {
        let mut raw = Vec::new();
        // SAFETY: `transform` 有效且媒体类型已协商；`sample` 在调用期间存活。
        match unsafe { self.transform.ProcessInput(0, sample, 0) } {
            Ok(()) => {}
            Err(err) if err.code() == MF_E_NOTACCEPTING => {
                // 输入队列满：先排空已有输出，再重试一次。
                raw.extend_from_slice(&self.drain_output()?);
                // SAFETY: 同上次调用；`sample` 仍在本栈帧内。
                unsafe { self.transform.ProcessInput(0, sample, 0) }
                    .map_err(|retry| encode_err("ProcessInput（重试）", &retry))?;
            }
            Err(err) => return Err(encode_err("ProcessInput", &err)),
        }
        raw.extend_from_slice(&self.drain_output()?);
        Ok(raw)
    }

    /// 异步 MFT 路径（Intel QSV）：按 `METransformNeedInput` /
    /// `METransformHaveOutput` 事件驱动喂输入、取输出。
    fn encode_async(&mut self, sample: IMFSample) -> Result<Vec<u8>, WinVideoError> {
        let events = self
            .events
            .clone()
            .ok_or_else(|| WinVideoError::Encode("异步编码器缺少事件源".to_owned()))?;
        let mut pending = Some(sample);
        let mut raw = Vec::new();
        let deadline = Instant::now() + EVENT_WAIT_TIMEOUT;

        // 上一轮事件循环里 MFT 已经请求输入，但当时没有新样本；现在补上。
        if self.needs_input {
            if let Some(sample) = pending.take() {
                self.process_input(&sample)?;
                self.needs_input = false;
            }
        }

        loop {
            // SAFETY: `events` 有效；`GetEvent` 返回的事件对象由返回值持有。
            let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => event,
                Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    if !raw.is_empty() || Instant::now() >= deadline {
                        if raw.is_empty() {
                            return Err(WinVideoError::Encode(
                                "等待编码器事件超时（METransformNeedInput/HaveOutput）".to_owned(),
                            ));
                        }
                        break;
                    }
                    std::thread::sleep(EVENT_POLL_INTERVAL);
                    continue;
                }
                Err(err) => return Err(encode_err("IMFMediaEventGenerator::GetEvent", &err)),
            };
            // SAFETY: `event` 有效。
            let kind = unsafe { event.GetType() }
                .map_err(|err| encode_err("IMFMediaEvent::GetType", &err))?;
            let need_input = u32::try_from(METransformNeedInput.0).unwrap_or(0);
            let have_output = u32::try_from(METransformHaveOutput.0).unwrap_or(0);
            if kind == need_input {
                if let Some(sample) = pending.take() {
                    self.process_input(&sample)?;
                } else {
                    // 本次输入已经喂完，编码器还要更多（lookahead）；下次调用再补。
                    self.needs_input = true;
                    break;
                }
            } else if kind == have_output {
                raw.extend_from_slice(&self.process_output_one()?);
            }
            if !raw.is_empty() && pending.is_none() {
                break;
            }
        }
        Ok(raw)
    }

    /// 异步模式下按 `METransformNeedInput` 调用一次 ProcessInput。
    fn process_input(&self, sample: &IMFSample) -> Result<(), WinVideoError> {
        // SAFETY: `transform` 有效且 MFT 已请求输入；`sample` 在调用期间存活。
        unsafe { self.transform.ProcessInput(0, sample, 0) }
            .map_err(|err| encode_err("ProcessInput（异步）", &err))
    }

    /// 异步模式下按 `METransformHaveOutput` 取一次输出。
    fn process_output_one(&mut self) -> Result<Vec<u8>, WinVideoError> {
        let mut output = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(None),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        if !self.provides_samples {
            output.pSample = ManuallyDrop::new(Some(self.new_output_sample()?));
        }
        let mut status = 0u32;
        // SAFETY: `transform` 有效；`output` 是长度为 1 的输出数组，`status`
        // 指向本栈帧。pSample/pEvents 是 ManuallyDrop，稍后手动取出释放。
        let result = unsafe {
            self.transform
                .ProcessOutput(0, std::slice::from_mut(&mut output), &raw mut status)
        };
        // SAFETY: 无论成功失败都要取出来释放引用计数。
        let produced = unsafe { ManuallyDrop::take(&mut output.pSample) };
        let events = unsafe { ManuallyDrop::take(&mut output.pEvents) };
        drop(events);
        match result {
            Ok(()) => produced.map_or_else(|| Ok(Vec::new()), |sample| sample_bytes(&sample)),
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(Vec::new()),
            Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                self.renegotiate_output()?;
                Ok(Vec::new())
            }
            Err(err) => Err(encode_err("ProcessOutput（异步）", &err)),
        }
    }

    /// 通过 `ICodecAPI` 请求下一帧为 IDR。
    fn request_keyframe(&self) -> Result<(), WinVideoError> {
        let codec = self.codec.as_ref().ok_or_else(|| {
            WinVideoError::Encode("MFT 未暴露 ICodecAPI，无法强制关键帧".to_owned())
        })?;
        // SAFETY: `codec` 有效；只查询能力。
        if let Err(err) = unsafe { codec.IsSupported(&CODECAPI_AVEncVideoForceKeyFrame) } {
            return Err(WinVideoError::Encode(format!(
                "编码器不支持强制关键帧（CODECAPI_AVEncVideoForceKeyFrame）: {err}"
            )));
        }
        set_codec_u32(codec, &CODECAPI_AVEncVideoForceKeyFrame, 1)
            .map_err(|err| WinVideoError::Encode(format!("强制关键帧失败: {err}")))
    }

    /// 把当前 NV12 缓冲包装成带时间戳的输入样本。
    fn build_input_sample(&mut self) -> Result<IMFSample, WinVideoError> {
        let length = u32::try_from(self.nv12.len())
            .map_err(|_| WinVideoError::Encode("NV12 缓冲区超过 4 GiB".to_owned()))?;
        let buffer = mfplat::create_memory_buffer(length)?;
        let mut destination: *mut u8 = ptr::null_mut();
        // SAFETY: `destination` 指向本栈帧；`buffer` 在调用期间有效。
        unsafe { buffer.Lock(&raw mut destination, None, None) }
            .map_err(|err| encode_err("IMFMediaBuffer::Lock（输入）", &err))?;
        if destination.is_null() {
            let _ = unsafe { buffer.Unlock() };
            return Err(WinVideoError::Encode("输入缓冲区指针为空".to_owned()));
        }
        // SAFETY: Lock 保证目标至少可写 `length` 字节；源/目标不重叠。
        unsafe {
            ptr::copy_nonoverlapping(self.nv12.as_ptr(), destination, self.nv12.len());
        }
        // SAFETY: 与上面的 Lock 配对。
        unsafe { buffer.Unlock() }
            .map_err(|err| encode_err("IMFMediaBuffer::Unlock（输入）", &err))?;
        // SAFETY: `buffer` 有效；长度不超过最大值。
        unsafe { buffer.SetCurrentLength(length) }
            .map_err(|err| encode_err("IMFMediaBuffer::SetCurrentLength", &err))?;

        let sample = mfplat::create_sample()?;
        // SAFETY: 两个 COM 对象都在本函数内有效；AddBuffer 增加引用计数。
        unsafe { sample.AddBuffer(&buffer) }
            .map_err(|err| encode_err("IMFSample::AddBuffer", &err))?;
        self.stamp_sample(&sample)?;
        Ok(sample)
    }

    /// 把 GPU 表面缓冲包成带时间戳的输入样本（GPU 路径）。
    fn build_texture_sample(
        &mut self,
        texture: &ID3D11Texture2D,
    ) -> Result<IMFSample, WinVideoError> {
        // NV12 是线性可寻址的 2D 子资源，`bottom_up_when_linear = false`。
        let buffer = mfplat::create_dxgi_surface_buffer(texture, 0, false)?;
        let sample = mfplat::create_sample()?;
        // SAFETY: 两个 COM 对象都在本函数内有效；AddBuffer 增加引用计数。
        unsafe { sample.AddBuffer(&buffer) }
            .map_err(|err| encode_err("IMFSample::AddBuffer（GPU 输入）", &err))?;
        self.stamp_sample(&sample)?;
        Ok(sample)
    }

    /// 设置样本时间戳并推进时间轴（CPU/GPU 两条路径共用，保证节奏一致）。
    fn stamp_sample(&mut self, sample: &IMFSample) -> Result<(), WinVideoError> {
        // SAFETY: `sample` 有效；时间戳只影响码流时间轴。
        unsafe {
            sample
                .SetSampleTime(self.next_pts)
                .map_err(|err| encode_err("IMFSample::SetSampleTime", &err))?;
            sample
                .SetSampleDuration(self.frame_duration)
                .map_err(|err| encode_err("IMFSample::SetSampleDuration", &err))?;
        }
        self.next_pts = self.next_pts.saturating_add(self.frame_duration);
        Ok(())
    }

    /// 循环取走 MFT 已产生的全部输出样本，返回拼接后的原始码流。
    fn drain_output(&mut self) -> Result<Vec<u8>, WinVideoError> {
        let mut bytes = Vec::new();
        loop {
            let mut output = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            if !self.provides_samples {
                output.pSample = ManuallyDrop::new(Some(self.new_output_sample()?));
            }
            let mut status = 0u32;
            // SAFETY: `transform` 有效；`output` 是长度为 1 的输出数组，`status`
            // 指向本栈帧。pSample/pEvents 是 ManuallyDrop，稍后手动取出释放。
            let result = unsafe {
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut output), &raw mut status)
            };
            // SAFETY: 无论成功失败都要取出来释放引用计数。
            let produced = unsafe { ManuallyDrop::take(&mut output.pSample) };
            let events = unsafe { ManuallyDrop::take(&mut output.pEvents) };
            drop(events);

            match result {
                Ok(()) => {
                    if let Some(sample) = produced {
                        bytes.extend_from_slice(&sample_bytes(&sample)?);
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(bytes),
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.renegotiate_output()?;
                }
                Err(err) => return Err(encode_err("ProcessOutput", &err)),
            }
        }
    }

    /// 创建一个符合当前输出流要求的样本。
    fn new_output_sample(&self) -> Result<IMFSample, WinVideoError> {
        let buffer = mfplat::create_memory_buffer(self.output_buffer_size.max(1))?;
        let sample = mfplat::create_sample()?;
        // SAFETY: 两个 COM 对象都在本函数内有效；AddBuffer 增加引用计数。
        unsafe { sample.AddBuffer(&buffer) }
            .map_err(|err| encode_err("IMFSample::AddBuffer（输出）", &err))?;
        Ok(sample)
    }

    /// 处理 `MF_E_TRANSFORM_STREAM_CHANGE`：重新选一个当前标准的输出类型并刷新流信息。
    fn renegotiate_output(&mut self) -> Result<(), WinVideoError> {
        let media_type = select_output_type(&self.transform, self.kind)?;
        // SAFETY: `media_type` 来自本 MFT 的可用类型列表。
        unsafe { self.transform.SetOutputType(0, &media_type, 0) }
            .map_err(|err| encode_err("SetOutputType（流变更重协商）", &err))?;
        if let Some(header) = sequence_header_from_type(&media_type) {
            self.sequence_header = header;
        }
        let (provides_samples, output_buffer_size) =
            output_stream_info(&self.transform, self.width, self.height)?;
        self.provides_samples = provides_samples;
        self.output_buffer_size = output_buffer_size;
        Ok(())
    }
}

impl Drop for MfVideoEncoder {
    fn drop(&mut self) {
        // SAFETY: 只发送停止消息，失败无副作用。
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}

/// 校验编码参数。
fn validate_config(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
) -> Result<(), WinVideoError> {
    if width == 0 || height == 0 {
        return Err(WinVideoError::Encode(format!(
            "编码尺寸不能为 0：{width}x{height}"
        )));
    }
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(WinVideoError::Encode(format!(
            "4:2:0 编码要求宽高为偶数，收到 {width}x{height}"
        )));
    }
    if fps == 0 {
        return Err(WinVideoError::Encode("帧率不能为 0".to_owned()));
    }
    if bitrate_kbps == 0 {
        return Err(WinVideoError::Encode("码率不能为 0".to_owned()));
    }
    Ok(())
}

/// 优先 Intel / Quick Sync，其次列表里的第一个。
fn select_preferred(activates: &[IMFActivate]) -> &IMFActivate {
    activates
        .iter()
        .find(|activate| {
            let name = friendly_name(activate).to_lowercase();
            name.contains("intel") || name.contains("quick sync")
        })
        .unwrap_or(&activates[0])
}

/// 判断 MFT 是否是异步的（Intel QSV 是；异步必须走事件模型）。
fn is_async_transform(transform: &IMFTransform) -> Result<bool, WinVideoError> {
    // SAFETY: `transform` 有效；属性存储生命周期由 COM 引用计数维护。
    let attributes = unsafe { transform.GetAttributes() }
        .map_err(|err| encode_err("IMFTransform::GetAttributes", &err))?;
    // SAFETY: `attributes` 有效；`MF_TRANSFORM_ASYNC` 的约定类型是 UINT32。
    let is_async = unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0;
    if is_async {
        // 异步 MFT 默认是「锁定」的：不先解锁，连 MFT_MESSAGE_SET_D3D_MANAGER
        // 都会返回 MF_E_TRANSFORM_ASYNC_LOCKED。解锁不等于改成同步调用，
        // 之后仍然要按 METransformNeedInput/HaveOutput 事件模型驱动。
        // SAFETY: `attributes` 有效；必须在任何 ProcessMessage / 设置类型之前。
        unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }
            .map_err(|err| encode_err("MF_TRANSFORM_ASYNC_UNLOCK", &err))?;
    }
    // 低延迟只是尽力而为：不支持时按默认延迟编码。
    // SAFETY: `attributes` 有效。
    let _ = unsafe { attributes.SetUINT32(&MF_LOW_LATENCY, 1) };
    Ok(is_async)
}

/// VBV 缓冲涵盖的帧数（与 NVENC 路径同口径）。
///
/// 两帧太小：VBV 是**单帧比特上限**，而关键帧要编码整幅画面。60 fps 下两帧只有 33 ms
/// 的预算，内容上限收紧到 1.2 Mbps 时 1080p 的关键帧只剩约 5 KB，文本糊掉且静态画面
/// 不会自愈。六帧在 60 fps 下 100 ms、30 fps 下 200 ms，配合发送侧分块 pacing 足够。
const VBV_FRAMES: u32 = 6;

/// 单帧比特预算的**每像素上限**（2 bit/px，与 NVENC 路径同口径）。
///
/// VBV 同时是单帧上限。整页重绘（切标签/最大化窗口）想接近无损（QP ≈ 20）需要 1–2 bit/px；
/// 只按「6 帧码率」算时 4K/60fps/40 Mbps 只有 4 Mbit（≈0.5 bit/px），整页一换就被量化成
/// 一团。低带宽时由「0.35 秒码率」封顶，避免一帧吃掉半秒量级的链路时间（见 [`vbv_bits`]）。
const VBV_BITS_PER_PIXEL: u32 = 2;

/// 单帧比特预算的**时间上界**（千分比：350 = 0.35 秒码率，与 NVENC 路径同口径）。
///
/// VBV 同时是**单帧比特上限**，而一张 IDR 的写出时间直接决定它后面那些帧的排队延迟：
/// 10 Mbps 链路上 518 KB（旧口径「1 秒码率」）要写约 414 ms，0.35 秒封顶后是 437 KB /
/// 350 ms。真机上补丁模式每次进入都要重发一张基准 IDR（平均 223 KB、最大 417 KB），单帧
/// 时间下界越短，它堵住后续帧的时间越短。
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
/// 档位**与 QoS 降档后的会话——那些场景下「1 秒码率」的兜底会让单帧预算显得过宽。
const VBV_BURST_PERMILLE: u32 = 350;

/// `CODECAPI_AVEncCommonBufferSize` 的 VBV 缓冲大小（位）：
/// `max(`[`VBV_FRAMES`] 帧的码率, min(每像素 [`VBV_BITS_PER_PIXEL`], 0.35 秒码率)`)`，至少 1 位。
/// `fps == 0` 按 1 处理（避免除零）。
///
/// **单位是位，与 `MaxBitRate` / `MeanBitRate` 一致**：FFmpeg 的 `mfenc.c` 就是把
/// `AVCodecContext.rc_buffer_size`（位）原样写进 `CODECAPI_AVEncCommonBufferSize`
/// 的，不必除以 8。
///
/// 旧实现完全没设这个属性，驱动默认值允许很大的单帧突发：一帧就能吃掉半秒量级的
/// 链路时间，后续帧全被堵住（帧到达抖动 400–500 ms）。按 [`VBV_FRAMES`] 的口径设上限，
/// 再用 [`VBV_BURST_PERMILLE`] 卡住单帧的时间上界。
///
/// **MFT 只在创建时设一次**：`set_bitrate` 在运行期只能改均值，重设缓冲会强制插一个 IDR
/// （见 `set_bitrate` 的文档），所以 QoS 降档之后缓冲相对新码率会显得偏大——这是已知的
/// 取舍，也是本项收益在 MFT 路径上**只对会话创建时的档位**生效的原因。NVENC 不受此限：
/// 它在 `set_bitrate`/`set_fps` 里用 `nvEncReconfigureEncoder` 重算 VBV（不重建、不插 IDR）。
fn vbv_bits(bps: u32, fps: u32, width: u32, height: u32) -> u32 {
    let frames = (bps / fps.max(1)).saturating_mul(VBV_FRAMES);
    let pixels = width
        .saturating_mul(height)
        .saturating_mul(VBV_BITS_PER_PIXEL);
    // 单帧最多吃掉 0.35 秒的链路时间（见 [`VBV_BURST_PERMILLE`]）。先升到 u64：40–60 Mbps
    // 的 `bps × 350` 会越过 u32（40 M × 350 = 14 G），在 u32 里饱和会得到离谱的上界。
    let burst_cap =
        u32::try_from(u64::from(bps) * u64::from(VBV_BURST_PERMILLE) / 1000).unwrap_or(u32::MAX);
    frames.max(pixels.min(burst_cap.max(1))).max(1)
}

/// 设置码率控制：优先**峰值受限 VBR**，编码器不支持时回退 CBR。
///
/// # 为什么不是 CBR
///
/// 实测 Intel QSV（1080p@30fps、目标 8 Mbps）在**输入完全静止**时仍输出 21666 字节/帧
/// （≈5.2 Mbps）——CBR 会插入填充数据把码流灌到目标码率。远程桌面一静止，上行就被白占；
/// 改成峰值受限 VBR（均值 = 目标 × [`VBR_MEAN_PERCENT`]，峰值 = 目标）后，静止画面
/// 回落到 ~3 KB/帧，复杂画面仍可打到目标峰值。
///
/// # Errors
/// 连 CBR 的均值码率都设不进去时返回 [`WinVideoError::Encode`]（调用方按「编码器不可信、
/// 重建」处理）。
fn apply_rate_control(
    codec: &ICodecAPI,
    bitrate_bps: u32,
    fps: u32,
    width: u32,
    height: u32,
) -> Result<(), WinVideoError> {
    let vbr = u32::try_from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0).unwrap_or(1);
    let mean = bitrate_bps.saturating_mul(VBR_MEAN_PERCENT) / 100;
    // 逐项确认：有些 MFT 只认模式、不认峰值属性；任何一步失败都退回 CBR。
    // SAFETY: `codec` 有效；`IsSupported` 只查询能力。
    let peak_supported = unsafe { codec.IsSupported(&CODECAPI_AVEncCommonMaxBitRate) }.is_ok();
    let vbr_applied = peak_supported
        && set_codec_u32(codec, &CODECAPI_AVEncCommonRateControlMode, vbr).is_ok()
        && set_codec_u32(codec, &CODECAPI_AVEncCommonMaxBitRate, bitrate_bps).is_ok()
        && set_codec_u32(codec, &CODECAPI_AVEncCommonMeanBitRate, mean).is_ok();
    if vbr_applied {
        // VBV 缓冲大小是**可选**的收紧项：不少 MFT 不实现这个属性，设不进去时
        // 继续用驱动默认值即可，绝不因此把整个 VBR 回退成 CBR（那会让静止画面灌满上行）。
        let vbv = vbv_bits(bitrate_bps, fps, width, height);
        if let Err(err) = set_codec_u32(codec, &CODECAPI_AVEncCommonBufferSize, vbv) {
            tracing::debug!(%err, vbv, "编码器不支持设置 VBV 缓冲大小，沿用驱动默认值");
        }
        tracing::debug!(bitrate_bps, mean, vbv, "码率控制：峰值受限 VBR");
        return Ok(());
    }

    tracing::debug!("编码器不支持峰值受限 VBR，回退 CBR");
    let cbr = u32::try_from(eAVEncCommonRateControlMode_CBR.0).unwrap_or(0);
    set_codec_u32(codec, &CODECAPI_AVEncCommonRateControlMode, cbr)
        .map_err(|err| WinVideoError::Encode(format!("设置 CBR 失败: {err}")))?;
    set_codec_u32(codec, &CODECAPI_AVEncCommonMeanBitRate, bitrate_bps)
        .map_err(|err| WinVideoError::Encode(format!("设置目标码率失败: {err}")))?;
    Ok(())
}

/// 「无限 GOP」的约定值：`CODECAPI_AVEncMPVGOPSize` 与 `MF_MT_MAX_KEYFRAME_SPACING` 都接受
/// `0xFFFFFFFF`，含义是「不要按 GOP 周期插 IDR」（与 NVENC 路径的无限 GOP 对齐）。
///
/// 只在真机上才能验证硬件 MFT 是否接受这个值（COM 属性无法在单测里断言），单测只锁这个
/// 常量的语义。
const GOP_SIZE_INFINITE: u32 = u32::MAX;

/// [`configure_intra_refresh`] 的结论：声明支持度 + 实际启用结果。
#[derive(Debug, Clone, Copy)]
struct IntraRefreshConfig {
    /// 硬件 MFT 且 `ICodecAPI::IsSupported(CODECAPI_AVEncVideoGradualIntraRefresh)` 成功。
    supported: bool,
    /// 最终结论（[`IntraRefreshOutcome::Enabled`] 才表示写入并回读确认）。
    outcome: IntraRefreshOutcome,
}

/// 布尔属性的 `VARIANT` 编码方式：不同 MFT 对类型的要求不同。
#[derive(Debug, Clone, Copy)]
enum FlagEncoding {
    /// `VT_BOOL` + `VARIANT_TRUE`/`VARIANT_FALSE`。
    Bool,
    /// `VT_UI4` + `1`/`0`（实测 NVIDIA MFT 只认这个；`VT_BOOL` 返回 `E_INVALIDARG`）。
    UInt32,
}

/// 构造布尔开关的 `VARIANT`。
fn flag_variant(on: bool, encoding: FlagEncoding) -> VARIANT {
    let mut variant = VARIANT::default();
    // SAFETY: VARIANT 已零初始化；先写 vt 再写对应 union 成员。
    unsafe {
        match encoding {
            FlagEncoding::Bool => {
                (*variant.Anonymous.Anonymous).vt = VT_BOOL;
                (*variant.Anonymous.Anonymous).Anonymous.boolVal =
                    windows::Win32::Foundation::VARIANT_BOOL(if on { -1 } else { 0 });
            }
            FlagEncoding::UInt32 => {
                (*variant.Anonymous.Anonymous).vt = VT_UI4;
                (*variant.Anonymous.Anonymous).Anonymous.ulVal = u32::from(on);
            }
        }
    }
    variant
}

/// 把 `GetValue` 回来的 `VARIANT` 解释为布尔开关。
///
/// 只接受整数/布尔类型（`VT_BOOL` / `VT_UI4` / `VT_I4` / `VT_UI8`），其他类型返回
/// `None`（视为未知，不能据此判定已开启）。
fn codec_flag_from_variant(variant: &VARIANT) -> Option<bool> {
    // SAFETY: 先读 vt，仅在类型匹配时读取对应 union 成员。
    unsafe {
        let vt = (*variant.Anonymous.Anonymous).vt;
        match vt {
            VT_BOOL => Some((*variant.Anonymous.Anonymous).Anonymous.boolVal.0 != 0),
            VT_UI4 => Some((*variant.Anonymous.Anonymous).Anonymous.ulVal != 0),
            VT_I4 => Some((*variant.Anonymous.Anonymous).Anonymous.lVal != 0),
            VT_UI8 => Some((*variant.Anonymous.Anonymous).Anonymous.ullVal != 0),
            _ => None,
        }
    }
}

/// 把 `GetValue` 回来的整数类 `VARIANT` 解释为 `u32`（`VT_UI4` / `VT_I4` / `VT_UI8` /
/// `VT_BOOL`）；其他类型返回 `None`。
///
/// 用于 QP 上限这类 ULONG 属性的回读核对（QSV 的 `GetValue(AVEncVideoMaxQP)` 返回 `VT_UI4`）。
fn variant_u32(variant: &VARIANT) -> Option<u32> {
    // SAFETY: 先读 vt，仅在类型匹配时读取对应 union 成员。
    unsafe {
        let vt = (*variant.Anonymous.Anonymous).vt;
        match vt {
            VT_UI4 => Some((*variant.Anonymous.Anonymous).Anonymous.ulVal),
            VT_I4 => Some(u32::try_from((*variant.Anonymous.Anonymous).Anonymous.lVal).ok()?),
            VT_UI8 => u32::try_from((*variant.Anonymous.Anonymous).Anonymous.ullVal).ok(),
            VT_BOOL => Some(u32::from(
                (*variant.Anonymous.Anonymous).Anonymous.boolVal.0 != 0,
            )),
            _ => None,
        }
    }
}

/// 尝试把 `CODECAPI_AVEncVideoGradualIntraRefresh` 写成开启，并用 `GetValue` 回读校验。
///
/// 依次尝试 `VT_BOOL(VARIANT_TRUE)` → `VT_UI4(1)`。**只有 `SetValue` 返回成功且紧接着的
/// `GetValue` 回读为非零**才算 [`intra_refresh::EnableAttempt::Verified`]；写入成功但回读
/// 未开启时继续试下一种编码。注意不能只看 `SetValue` 的 HRESULT：本机 Intel QSV 在
/// 初始化前对 `VT_UI4(1)` 返回 `E_INVALIDARG` 却会把回读短暂改成 1、初始化后又对任意
/// 类型返回 `S_OK` 而回读恒为 0——所以「失败后不读回值、成功后才校验」是刻意顺序。
fn enable_gradual_intra_refresh(codec: &ICodecAPI) -> intra_refresh::EnableAttempt {
    let mut accepted = false;
    let mut last_error = None;
    for encoding in [FlagEncoding::Bool, FlagEncoding::UInt32] {
        let variant = flag_variant(true, encoding);
        // SAFETY: `codec` 有效；`variant` 的类型与 encoding 一致。
        match unsafe { codec.SetValue(&CODECAPI_AVEncVideoGradualIntraRefresh, &raw const variant) }
        {
            Ok(()) => {
                accepted = true;
                // SAFETY: `codec` 有效；只查询当前值。
                match unsafe { codec.GetValue(&CODECAPI_AVEncVideoGradualIntraRefresh) } {
                    Ok(current) => {
                        let enabled = codec_flag_from_variant(&current);
                        if enabled == Some(true) {
                            return intra_refresh::EnableAttempt::Verified;
                        }
                        tracing::debug!(
                            ?encoding,
                            readback_enabled = ?enabled,
                            "intra refresh 属性写入成功但回读未开启"
                        );
                    }
                    Err(err) => {
                        tracing::debug!(%err, ?encoding, "intra refresh 属性写入成功但回读失败");
                    }
                }
            }
            Err(err) => {
                tracing::debug!(%err, ?encoding, "intra refresh 属性 SetValue 被拒");
                last_error = Some(err);
            }
        }
    }
    if accepted {
        intra_refresh::EnableAttempt::Unverified
    } else {
        if let Some(err) = last_error {
            tracing::debug!(%err, "渐进式帧内刷新属性全部被拒");
        }
        intra_refresh::EnableAttempt::Rejected
    }
}

/// 尽力启用硬件 MFT 的渐进式帧内刷新（intra-refresh / GDR）。
///
/// # 策略（尽力而为，绝不拖垮编码器创建）
///
/// - **只对硬件 MFT 尝试**：软件 `H264 Encoder MFT` 虽声称支持、也接受 `VT_UI4(1)`，但
///   语义无保证；软件路径一律不启用，继续靠引擎 10 s 周期 IDR 兜底。
/// - `IsSupported` 失败 → 不支持；`SetValue` 被拒 → `NotApplied`；写入成功但回读未开启
///   （本机 Intel QSV 驱动即如此）→ `NotApplied`。失败只记 `debug`，不返回错误。
/// - 只写 `CODECAPI_AVEncVideoGradualIntraRefresh`，**不碰** `CODECAPI_AVEncMPVGOPSize`：
///   无限 GOP 由 [`configure_gop`] 单独设置，二者互不覆盖。
/// - 期望周期与 NVENC 对齐（`fps × 1` 帧刷完整屏、每帧约 `1/fps` 画面），但 MFT 属性只是
///   布尔开关、没有周期参数，实际刷新节奏以厂商 MFT 为准；周期/比例只用于日志与观测。
/// - 本机实测：NVIDIA H.264/HEVC MFT 接受 `VT_UI4(1)` 并回读 1（启用）；Intel QSV H.264
///   MFT `IsSupported` 成功但写入后回读恒为 0（未启用）；软件 MFT 按策略跳过。
fn configure_intra_refresh(codec: &ICodecAPI, fps: u32, hardware: bool) -> IntraRefreshConfig {
    if !hardware {
        tracing::debug!("软件 MFT 不启用 intra refresh，参考帧刷新由引擎 10 s 周期 IDR 兜底");
        return IntraRefreshConfig {
            supported: false,
            outcome: IntraRefreshOutcome::Unsupported,
        };
    }
    // SAFETY: `codec` 有效；`IsSupported` 只查询能力。
    if let Err(err) = unsafe { codec.IsSupported(&CODECAPI_AVEncVideoGradualIntraRefresh) } {
        tracing::debug!(
            %err,
            "编码器不支持渐进式帧内刷新（CODECAPI_AVEncVideoGradualIntraRefresh），\
             继续用 10 s 周期 IDR 兜底"
        );
        return IntraRefreshConfig {
            supported: false,
            outcome: IntraRefreshOutcome::Unsupported,
        };
    }
    let attempt = enable_gradual_intra_refresh(codec);
    let outcome = intra_refresh::refresh_policy(fps, hardware, true, attempt);
    if outcome.is_enabled() {
        tracing::debug!(
            period_frames = outcome.period_frames(),
            refresh_ratio_ppm = outcome.refresh_ratio_ppm(),
            "编码器已启用渐进式帧内刷新（期望 1 秒周期；实际节奏以厂商 MFT 为准）"
        );
    } else {
        tracing::debug!(?attempt, "渐进式帧内刷新未生效，继续用 10 s 周期 IDR 兜底");
    }
    IntraRefreshConfig {
        supported: true,
        outcome,
    }
}

/// 关闭编码器的**周期 IDR**（GOP = 无限）。
///
/// # 为什么必须关
///
/// QSV MFT 的默认 GOP 是 ~120 帧——本机压测实测 **82–128 帧一张 IDR，与墙钟无关**（原语生成
/// 场景里 0 次关键帧请求的 steady 会话同样每 ~117 帧一张）。1080p 单张 IDR ~500 KB，
/// **4K 单张 3–4 MB**。它和本工程的 IDR 策略完全重复：引擎已按需发 IDR（首帧 /
/// `RequestKeyframe` / 切显示器·画质 / 几何变化），另有 10 s 周期兜底，NVENC 侧还会用
/// intra refresh 自愈——却额外制造「网络完全稳定时每隔 2–5 秒一个 3–4 MB 尖峰」，
/// 在 8 Mbps 一类链路上就是一次 ~1 s 的排队。压测实测 IDR 占出码：1080p **30%**、
/// 4K/30 Mbps **32%**。
///
/// NVENC 路径早已是无限 GOP，这里是对齐。
///
/// 显式 IDR 不受影响：`CODECAPI_AVEncVideoForceKeyFrame`（[`MfVideoEncoder::force_keyframe`]）
/// 与 MFT 自身的首个 IDR 仍照常产生关键帧。
///
/// 支持度按「尽力而为」处理：`IsSupported` 不通过、或 `SetValue` 被拒都只记 `debug`，
/// 用驱动默认 GOP 继续——不能让一个带宽优化把编码器整体拖死。媒体类型侧的
/// `MF_MT_MAX_KEYFRAME_SPACING` 是同一语义的兜底（有些 MFT 只读输出类型）。
///
/// # 与 intra refresh 的关系
///
/// 二者**互不覆盖**：intra refresh（[`configure_intra_refresh`]）只写
/// `CODECAPI_AVEncVideoGradualIntraRefresh`，GOP 值始终由
/// [`intra_refresh::gop_size_with_intra_refresh`] 给出——无论 intra refresh 是否启用都是
/// `0xFFFFFFFF`（无限 GOP）。因此：
/// - intra refresh 生效时：参考帧由渐进刷新自愈，没有周期 IDR 尖峰，也不额外插 GOP IDR；
/// - intra refresh 未生效（软件 MFT / QSV 拒绝 / 不支持）时：仍靠引擎侧 10 s 周期 IDR 兜底。
fn configure_gop(codec: &ICodecAPI, intra_refresh: IntraRefreshOutcome) {
    let gop = intra_refresh::gop_size_with_intra_refresh(intra_refresh);
    // SAFETY: `codec` 有效；`IsSupported` 只查询能力。
    match unsafe { codec.IsSupported(&CODECAPI_AVEncMPVGOPSize) } {
        Ok(()) => match set_codec_u32(codec, &CODECAPI_AVEncMPVGOPSize, gop) {
            Ok(()) => tracing::debug!(
                gop,
                intra_refresh = intra_refresh.is_enabled(),
                "编码器 GOP：无限（不周期插 IDR）；intra refresh 不改变 GOP"
            ),
            Err(err) => tracing::debug!(
                %err,
                "编码器拒绝无限 GOP（AVEncMPVGOPSize），按驱动默认 GOP 继续；\
                 输出类型上的 MF_MT_MAX_KEYFRAME_SPACING 仍已声明无限"
            ),
        },
        Err(err) => tracing::debug!(
            %err,
            "编码器不支持 AVEncMPVGOPSize，GOP 仅由输出类型的 MF_MT_MAX_KEYFRAME_SPACING 声明"
        ),
    }
}

/// 设置编码器的默认参数（码率控制、低延迟、无 B 帧）；失败只记 debug。
///
/// `intra_refresh` 只用于让 [`configure_gop`] 记录/保持「无限 GOP 不被 intra refresh
/// 覆盖」的组合决策（见 [`intra_refresh::gop_size_with_intra_refresh`]）。
fn configure_codec_defaults(
    codec: &ICodecAPI,
    bitrate_bps: u32,
    fps: u32,
    width: u32,
    height: u32,
    intra_refresh: IntraRefreshOutcome,
) {
    if let Err(err) = apply_rate_control(codec, bitrate_bps, fps, width, height) {
        tracing::debug!(%err, "编码器拒绝码率控制参数，按 MFT 默认值继续");
    }
    // 无限 GOP：见 [`configure_gop`]。H.264 / H.265 同一个属性，不区分 codec；
    // intra refresh 与它互不覆盖（GOP 恒为无限）。
    configure_gop(codec, intra_refresh);
    // `AVEncCommonQuality` 是 0..100 的**质量优先**提示（越高越照顾画质）。硬件 MFT 默认
    // 往往落在「速度优先」一侧，桌面文本的高频细节（笔画边缘）会先被量化掉。取 70：
    // 明确偏向画质，又不到 100 那种可能明显增加编码耗时的程度。驱动不支持时只记 debug。
    let settings = [
        (&CODECAPI_AVEncCommonQuality, 70),
        (&CODECAPI_AVEncCommonLowLatency, 1),
        (&CODECAPI_AVEncMPVDefaultBPictureCount, 0),
    ];
    for (key, value) in settings {
        if let Err(err) = set_codec_u32(codec, key, value) {
            tracing::debug!(%err, "编码器拒绝默认参数，按 MFT 默认值继续");
        }
    }
    // **QP 上限（画质地板）**：与 NVENC 路径同一套思路——按质量下限编码，码率当预算。
    // 只给「最多多少 Mbps」时，码率控制会把预算摊到整幅画面，文字被平均掉；设 QP 上限
    // 后编码器必须为文字掏更多比特。注意 QSV 上 QP 地板优先于 VBV：`AVEncCommonBufferSize`
    // 的单帧上限压不住它，所以上限值本身必须兼顾整屏重绘的帧大小（见下）。
    //
    // **不能拿 `IsSupported` 当门槛**：Intel QSV H.264 MFT 实测对 `CODECAPI_AVEncVideoMaxQP`
    // 的 `IsSupported` 返回失败，但 `SetValue(20)` 成功且 `GetValue` 回读 20（真机生效）——
    // 按 `IsSupported` 跳过会让 QSV 停在驱动默认 `maxQP = 51`，整屏切换帧被码控量化到
    // QP 40+，文字糊 2–3 秒才靠 P 帧残差慢慢补回来（本机 1080p 探针实测）。故改为**总是
    // 尝试 SetValue + GetValue 回读核对**：回读得到且不等于目标才算未生效，只记 debug。
    //
    // **缺省值不是 NVENC 的 20，而是 [`crate::mft_max_qp`]（30）**：QSV 的
    // `AVEncVideoMaxQP` 运行期 SetValue 不生效（回读仍 20），不能像 NVENC 那样在整屏切换时
    // 临时放宽；而在 20 下 QSV 会为守住 QP 地板顶穿 VBV——整屏重绘每帧 0.9 MB（1080p）/
    // 3.7 MB（4K），被控端 `EncodeBudget` 令牌桶随即深欠账、编码前跳过后续帧，画面冻结。
    // 30 下同类帧缩到 0.1–0.2 MB 量级（1080p 文本页探针），静止清晰度损失与切换后恢复均 <1 s。
    let max_qp = crate::mft_max_qp();
    match set_codec_u32(codec, &CODECAPI_AVEncVideoMaxQP, max_qp) {
        Ok(()) => {
            let applied = unsafe { codec.GetValue(&CODECAPI_AVEncVideoMaxQP) }
                .ok()
                .and_then(|variant| variant_u32(&variant));
            if applied.is_some_and(|value| value != max_qp) {
                tracing::debug!(
                    max_qp,
                    applied = ?applied,
                    "编码器接受了 AVEncVideoMaxQP 但回读不一致，画质下限可能未生效"
                );
            }
        }
        Err(err) => {
            tracing::debug!(
                %err,
                max_qp,
                "编码器拒绝 QP 上限，画质下限仅靠 AVEncCommonQuality"
            );
        }
    }
}

/// 设置输入 NV12 / 输出（H.264 或 H.265）媒体类型。
///
/// 编码器通常要求先设输出再设输入；少数 MFT 相反，失败时交换顺序重试一次。
/// H.265 的输出 subtype 依次尝试 `MFVideoFormat_HEVC` / `MFVideoFormat_HEVC_ES`。
fn configure_media_types(
    transform: &IMFTransform,
    codec: CodecKind,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
) -> Result<(), WinVideoError> {
    let input = build_input_type(width, height, fps)?;
    let target_bps = bitrate_kbps.saturating_mul(1000);
    let mut errors = Vec::new();
    // 先带「无限 GOP」试一轮；整轮都失败再退回驱动默认 GOP 重试——**绝不能因为一个带宽
    // 优化让编码器创建失败**（那会静默回退 VP9，丢掉硬件路径）。
    for infinite_gop in [true, false] {
        for subtype in encoder_output_subtypes(codec) {
            let output =
                build_output_type(codec, width, height, fps, target_bps, subtype, infinite_gop)?;
            // SAFETY: 两个媒体类型与 transform 都有效。
            let output_first = unsafe {
                transform
                    .SetOutputType(0, &output, 0)
                    .and_then(|()| transform.SetInputType(0, &input, 0))
            };
            match output_first {
                Ok(()) => return Ok(()),
                Err(err) => errors.push(format!("输出优先: {err}")),
            }
            // SAFETY: 同上；改用输入优先的顺序重试。
            let input_first = unsafe {
                transform
                    .SetInputType(0, &input, 0)
                    .and_then(|()| transform.SetOutputType(0, &output, 0))
            };
            match input_first {
                Ok(()) => return Ok(()),
                Err(err) => errors.push(format!("输入优先: {err}")),
            }
        }
        if infinite_gop {
            tracing::debug!(
                "输出类型声明无限 GOP（MF_MT_MAX_KEYFRAME_SPACING）被拒，退回驱动默认 GOP 重试"
            );
        }
    }
    Err(WinVideoError::Encode(format!(
        "SetInput/OutputType({}, NV12) 失败（{}）",
        codec.label(),
        errors.join("；")
    )))
}

/// 构造输出媒体类型（`subtype` 由调用方按 codec 选定）。
///
/// H.265 额外声明 Main profile 与 BT.709 limited range 的颜色属性；这些属性是
/// **尽力而为**的——部分 MFT 只接受子集，设不进去时按驱动默认值继续。
fn build_output_type(
    codec: CodecKind,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    subtype: &GUID,
    infinite_gop: bool,
) -> Result<IMFMediaType, WinVideoError> {
    let media_type = mfplat::create_media_type()?;
    let progressive = u32::try_from(MFVideoInterlace_Progressive.0).unwrap_or_default();
    // SAFETY: `media_type` 有效；GUID 常数都是 `'static`。
    unsafe {
        media_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|err| encode_err("输出类型 MF_MT_MAJOR_TYPE", &err))?;
        media_type
            .SetGUID(&MF_MT_SUBTYPE, subtype)
            .map_err(|err| encode_err("输出类型 MF_MT_SUBTYPE", &err))?;
        media_type
            .SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)
            .map_err(|err| encode_err("输出类型 MF_MT_AVG_BITRATE", &err))?;
        media_type
            .SetUINT64(&MF_MT_FRAME_SIZE, pack_size(width, height))
            .map_err(|err| encode_err("输出类型 MF_MT_FRAME_SIZE", &err))?;
        media_type
            .SetUINT64(&MF_MT_FRAME_RATE, pack_ratio(fps, 1))
            .map_err(|err| encode_err("输出类型 MF_MT_FRAME_RATE", &err))?;
        media_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, progressive)
            .map_err(|err| encode_err("输出类型 MF_MT_INTERLACE_MODE", &err))?;
        media_type
            .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_ratio(1, 1))
            .map_err(|err| encode_err("输出类型 MF_MT_PIXEL_ASPECT_RATIO", &err))?;
    }
    if infinite_gop {
        // 无限 GOP（见 [`configure_gop`] 的文档）：媒体类型这一层是兜底——有些 MFT 只读输出
        // 类型、不认 `CODECAPI_AVEncMPVGOPSize`。`windows` 0.58 未导出
        // `MF_MT_MPEG2_KEYFRAME_RATE`，`MF_MT_MAX_KEYFRAME_SPACING`（单位：帧）是同一语义。
        // 设不进去只记 debug：调用方还有「整轮失败后不带该属性重试」的兜底。
        // SAFETY: `media_type` 有效。
        if let Err(err) =
            unsafe { media_type.SetUINT32(&MF_MT_MAX_KEYFRAME_SPACING, GOP_SIZE_INFINITE) }
        {
            tracing::debug!(%err, "编码器拒绝 MF_MT_MAX_KEYFRAME_SPACING，按默认 GOP 继续");
        }
    }
    if codec.is_hevc() {
        // H.265 Main profile（4:2:0 8-bit）。失败不致命：多数 MFT 从 subtype 自行推断。
        if let Ok(profile) = u32::try_from(eAVEncH265VProfile_Main_420_8.0) {
            // SAFETY: `media_type` 有效。
            if let Err(err) = unsafe { media_type.SetUINT32(&MF_MT_MPEG2_PROFILE, profile) } {
                tracing::debug!(%err, "编码器拒绝 MF_MT_MPEG2_PROFILE，按默认 profile 继续");
            }
        }
        // BT.709 limited range 标签（与 H.264 路径的 VUI 同口径）。
        let color = [
            (&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0),
            (&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0),
            (&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0),
            (&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0),
        ];
        for (key, value) in color {
            let Ok(value) = u32::try_from(value) else {
                continue;
            };
            // SAFETY: `media_type` 有效。
            if let Err(err) = unsafe { media_type.SetUINT32(key, value) } {
                tracing::debug!(%err, "编码器拒绝颜色属性，按默认颜色空间继续");
            }
        }
    }
    Ok(media_type)
}

/// 构造 NV12 输入媒体类型。
fn build_input_type(width: u32, height: u32, fps: u32) -> Result<IMFMediaType, WinVideoError> {
    let media_type = mfplat::create_media_type()?;
    let progressive = u32::try_from(MFVideoInterlace_Progressive.0).unwrap_or_default();
    // SAFETY: `media_type` 有效；GUID 常数都是 `'static`。
    unsafe {
        media_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|err| encode_err("输入类型 MF_MT_MAJOR_TYPE", &err))?;
        media_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|err| encode_err("输入类型 MF_MT_SUBTYPE", &err))?;
        media_type
            .SetUINT64(&MF_MT_FRAME_SIZE, pack_size(width, height))
            .map_err(|err| encode_err("输入类型 MF_MT_FRAME_SIZE", &err))?;
        media_type
            .SetUINT64(&MF_MT_FRAME_RATE, pack_ratio(fps, 1))
            .map_err(|err| encode_err("输入类型 MF_MT_FRAME_RATE", &err))?;
        media_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, progressive)
            .map_err(|err| encode_err("输入类型 MF_MT_INTERLACE_MODE", &err))?;
        media_type
            .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_ratio(1, 1))
            .map_err(|err| encode_err("输入类型 MF_MT_PIXEL_ASPECT_RATIO", &err))?;
    }
    Ok(media_type)
}

/// 从当前输出类型读取 (或枚举) SPS/PPS。
fn read_sequence_header(transform: &IMFTransform) -> Vec<u8> {
    // SAFETY: `transform` 有效；当前输出类型可能不可用，失败时回退 None。
    if let Ok(current) = unsafe { transform.GetOutputCurrentType(0) } {
        if let Some(header) = sequence_header_from_type(&current) {
            return header;
        }
    }
    Vec::new()
}

/// 读取媒体类型上的 `MF_MT_MPEG_SEQUENCE_HEADER`。
fn sequence_header_from_type(media_type: &IMFMediaType) -> Option<Vec<u8>> {
    // SAFETY: `media_type` 有效；blob 大小查询失败表示没有该属性。
    let size = unsafe { media_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }.ok()?;
    if size == 0 {
        return None;
    }
    let mut buffer = vec![0u8; usize::try_from(size).ok()?];
    let mut actual = 0u32;
    // SAFETY: `buffer` 指向本栈帧且长度与查询值一致。
    unsafe {
        media_type
            .GetBlob(
                &MF_MT_MPEG_SEQUENCE_HEADER,
                &mut buffer,
                Some(&raw mut actual),
            )
            .ok()?;
    }
    buffer.truncate(usize::try_from(actual).ok()?);
    if buffer.is_empty() {
        return None;
    }
    bitstream::normalize_to_annex_b(&buffer).ok()
}

/// 读取输出流信息：是否自供样本 + 最小缓冲区大小。
fn output_stream_info(
    transform: &IMFTransform,
    width: u32,
    height: u32,
) -> Result<(bool, u32), WinVideoError> {
    // SAFETY: `transform` 有效且输出流 0 存在。
    let info = unsafe { transform.GetOutputStreamInfo(0) }
        .map_err(|err| encode_err("GetOutputStreamInfo", &err))?;
    let provides_flag = u32::try_from(MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0).unwrap_or(0);
    let provides_samples = info.dwFlags & provides_flag != 0;
    let raw_frame = width
        .checked_mul(height)
        .ok_or_else(|| WinVideoError::Encode("输出尺寸溢出".to_owned()))?;
    Ok((provides_samples, info.cbSize.max(raw_frame).max(1)))
}

/// 从可用输出类型里挑当前标准的 subtype。
///
/// H.265 接受 `MFVideoFormat_HEVC` 与 `MFVideoFormat_HEVC_ES` 两种（不同厂商的
/// 注册方式不同）。
fn select_output_type(
    transform: &IMFTransform,
    codec: CodecKind,
) -> Result<IMFMediaType, WinVideoError> {
    let wanted = encoder_output_subtypes(codec);
    for index in 0..MAX_OUTPUT_TYPES {
        // SAFETY: `transform` 有效；索引递增直到 `MF_E_NO_MORE_TYPES`。
        let candidate = match unsafe { transform.GetOutputAvailableType(0, index) } {
            Ok(candidate) => candidate,
            Err(err) if err.code() == MF_E_NO_MORE_TYPES => break,
            Err(err) => return Err(encode_err("GetOutputAvailableType", &err)),
        };
        // SAFETY: `candidate` 有效。
        let subtype = unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) }.ok();
        if subtype.is_some_and(|subtype| wanted.contains(&subtype)) {
            return Ok(candidate);
        }
    }
    // SAFETY: 回退到当前输出类型。
    unsafe { transform.GetOutputCurrentType(0) }
        .map_err(|err| encode_err("GetOutputCurrentType", &err))
}

/// 读取样本的连续字节（编码后的 H.264 码流）。
fn sample_bytes(sample: &IMFSample) -> Result<Vec<u8>, WinVideoError> {
    // SAFETY: `sample` 有效；ConvertToContiguousBuffer 失败时退回第一个缓冲区。
    let buffer = match unsafe { sample.ConvertToContiguousBuffer() } {
        Ok(buffer) => buffer,
        Err(_) => unsafe { sample.GetBufferByIndex(0) }
            .map_err(|err| encode_err("IMFSample::GetBufferByIndex", &err))?,
    };
    let mut data: *mut u8 = ptr::null_mut();
    let mut length = 0u32;
    // SAFETY: `data` / `length` 指向本栈帧；`buffer` 在解锁前一直有效。
    unsafe { buffer.Lock(&raw mut data, None, Some(&raw mut length)) }
        .map_err(|err| encode_err("IMFMediaBuffer::Lock（输出）", &err))?;
    if data.is_null() {
        let _ = unsafe { buffer.Unlock() };
        return Err(WinVideoError::Encode("编码输出缓冲区为空指针".to_owned()));
    }
    let len = usize::try_from(length).unwrap_or(0);
    // SAFETY: Lock 保证从 `data` 起至少有 `length` 字节可读。
    let bytes = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
    // SAFETY: 与上面的 Lock 配对。
    unsafe { buffer.Unlock() }.map_err(|err| encode_err("IMFMediaBuffer::Unlock（输出）", &err))?;
    Ok(bytes)
}

/// 把 `u32` 写进 `ICodecAPI`（VT_UI4）。
fn set_codec_u32(codec: &ICodecAPI, key: &GUID, value: u32) -> windows::core::Result<()> {
    let mut variant = VARIANT::default();
    // SAFETY: VARIANT 已零初始化；先写 vt 再写对应 union 成员，不读取未初始化值。
    // 显式 `*` 解开 ManuallyDrop，避免它自动调用旧值析构。
    unsafe {
        (*variant.Anonymous.Anonymous).vt = VT_UI4;
        (*variant.Anonymous.Anonymous).Anonymous.ulVal = value;
    }
    // SAFETY: `codec` 有效；`variant` 指向本栈帧且类型与 key 的约定一致。
    unsafe { codec.SetValue(key, &raw const variant) }
}

/// 把 `u64` 写进 `ICodecAPI`（VT_UI8）。
fn set_codec_u64(codec: &ICodecAPI, key: &GUID, value: u64) -> windows::core::Result<()> {
    let mut variant = VARIANT::default();
    // SAFETY: VARIANT 已零初始化；先写 vt 再写对应 union 成员。
    // 显式 `*` 解开 ManuallyDrop，避免它自动调用旧值析构。
    unsafe {
        (*variant.Anonymous.Anonymous).vt = VT_UI8;
        (*variant.Anonymous.Anonymous).Anonymous.ullVal = value;
    }
    // SAFETY: `codec` 有效；`variant` 指向本栈帧且类型与 key 的约定一致。
    unsafe { codec.SetValue(key, &raw const variant) }
}

/// `MF_MT_FRAME_SIZE` 的打包：高 32 位宽、低 32 位高。
fn pack_size(width: u32, height: u32) -> u64 {
    (u64::from(width) << 32) | u64::from(height)
}

/// `MF_MT_FRAME_RATE` / `MF_MT_PIXEL_ASPECT_RATIO` 的打包。
fn pack_ratio(numerator: u32, denominator: u32) -> u64 {
    (u64::from(numerator) << 32) | u64::from(denominator)
}

/// 把从 `started` 到现在的耗时取整为毫秒（饱和到 `u32::MAX`）。
fn elapsed_ms(started: Instant) -> u32 {
    u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX)
}

/// 把 HRESULT 包成带上下文的编码错误。
fn encode_err(context: &str, error: &windows::core::Error) -> WinVideoError {
    WinVideoError::Encode(format!("{context} 失败: {error}"))
}

thread_local! {
    /// 当前线程是否已完成 COM 初始化。
    ///
    /// `MFTEnumEx` / `ActivateObject` / `ICodecAPI` 都是 COM 调用，而
    /// client-gui 的工厂探测与编码任务跑在不同线程上，两者都可能未初始化
    /// COM（`CO_E_NOTINITIALIZED`）。每个入口先确保 MTA。
    static COM_INITIALIZED: Cell<bool> = const { Cell::new(false) };
}

/// 线程级 COM 初始化（MTA）。已初始化或已有其他套间时视为成功。
fn ensure_com_initialized() -> Result<(), WinVideoError> {
    COM_INITIALIZED.with(|initialized| {
        if initialized.get() {
            return Ok(());
        }
        // SAFETY: `CoInitializeEx` 只影响当前线程；`None` 表示使用默认分配器。
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if result.is_ok() || result == RPC_E_CHANGED_MODE {
            initialized.set(true);
            Ok(())
        } else {
            Err(WinVideoError::Encode(format!(
                "CoInitializeEx 失败: {result:?}"
            )))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_size_and_ratio_pack() {
        assert_eq!(pack_size(1920, 1080), 0x0000_0780_0000_0438);
        assert_eq!(pack_ratio(60, 1), 0x0000_003C_0000_0001);
    }

    #[test]
    fn invalid_config_is_rejected() {
        assert!(validate_config(0, 720, 60, 4000).is_err());
        assert!(validate_config(1279, 720, 60, 4000).is_err());
        assert!(validate_config(1280, 720, 0, 4000).is_err());
        assert!(validate_config(1280, 720, 60, 0).is_err());
        assert!(validate_config(1280, 720, 60, 4000).is_ok());
    }

    /// VBV 取「六帧码率」与 `min(每像素 2 位, 0.35 秒码率)` 的较大者，与 NVENC 路径同口径。
    #[test]
    fn vbv_bits_gives_keyframes_headroom() {
        assert_eq!(vbv_bits(10_000_000, 30, 640, 360), 1_999_998);
        assert_eq!(vbv_bits(2_000_000, 15, 640, 360), 799_998);
        // 1080p、2 Mbps/15fps：每像素额度 4_147_200 位被 0.35 秒码率 700_000 位封顶，但
        // 「六帧码率」799_998 位更高 → 仍是它生效。
        assert_eq!(vbv_bits(2_000_000, 15, 1920, 1080), 799_998);
        // 4K、60 Mbps/60fps：每像素额度 16_588_800 位低于 0.35 秒码率 21_000_000 位，
        // 2 bit/px 仍是决定项（≈2 MB，整页重绘接近无损）。
        assert_eq!(vbv_bits(60_000_000, 60, 3840, 2160), 16_588_800);
        assert_eq!(VBV_FRAMES, 6);
        assert_eq!(VBV_BITS_PER_PIXEL, 2);
        assert_eq!(VBV_BURST_PERMILLE, 350);
    }

    /// 单帧预算的**时间上界**：低码率档位不再让一张 IDR 独占半秒以上的链路时间。
    #[test]
    fn vbv_bits_caps_single_frame_to_a_burst_window() {
        // 1080p/30fps/10 Mbps：2 bit/px 的 4_147_200 位（≈518 KB）被 0.35 秒码率
        // 3_500_000 位（437 500 字节）封顶。
        assert_eq!(vbv_bits(10_000_000, 30, 1920, 1080), 3_500_000);
        assert_eq!(vbv_bits(10_000_000, 30, 1920, 1080) / 8, 437_500);
        // 2 Mbps 档（1080p/30fps）：旧「1 秒码率」250 KB → 现在 700_000 位 = 87 500 字节。
        assert_eq!(vbv_bits(2_000_000, 30, 1920, 1080), 700_000);
        assert_eq!(vbv_bits(2_000_000, 30, 1920, 1080) / 8, 87_500);
        // 4K/60fps/40 Mbps：2 bit/px 的 2.07 MB 被封到 1.75 MB（1.69 bit/px），但「六帧
        // 码率」只有 4 Mbit，所以仍是像素口径在起作用。
        assert_eq!(vbv_bits(40_000_000, 60, 3840, 2160), 14_000_000);
        assert!(vbv_bits(40_000_000, 60, 3840, 2160) > 4_000_000);
    }

    /// 帧率为 0 时按 1 处理（不除零），极小码率也不返回 0。
    #[test]
    fn vbv_bits_guards_zero() {
        assert_eq!(vbv_bits(1, 0, 0, 0), 6);
        assert_eq!(vbv_bits(0, 30, 0, 0), 1);
        assert!(vbv_bits(u32::MAX, 1, u32::MAX, u32::MAX) > 0);
    }

    /// 输出类型必须声明「无限 GOP」（`MF_MT_MAX_KEYFRAME_SPACING = u32::MAX`）。
    ///
    /// 硬件 MFT 是否真的接受 `CODECAPI_AVEncMPVGOPSize` 只能靠真机压测验证（COM 属性
    /// 设不进去在本机无法断言）；这里锁住我们能控制的那一半：媒体类型上的声明，以及
    /// 「默认 GOP 重试路径不残留半套参数」。
    #[allow(
        clippy::expect_used,
        reason = "单测：Media Foundation 初始化/类型构造失败就应当立刻带着原因失败"
    )]
    #[test]
    fn output_type_declares_infinite_gop() {
        mfplat::ensure_started().expect("本机应有 Media Foundation（mfplat.dll）");
        let infinite = build_output_type(
            CodecKind::H264,
            640,
            360,
            30,
            4_000_000,
            &MFVideoFormat_H264,
            true,
        )
        .expect("构造 H.264 输出类型");
        // SAFETY: `infinite` 有效。
        let spacing = unsafe { infinite.GetUINT32(&MF_MT_MAX_KEYFRAME_SPACING) }
            .expect("应能读回 MF_MT_MAX_KEYFRAME_SPACING");
        assert_eq!(spacing, GOP_SIZE_INFINITE);
        assert_eq!(GOP_SIZE_INFINITE, u32::MAX, "0xFFFFFFFF 是「无限」的约定值");

        let default_gop = build_output_type(
            CodecKind::H264,
            640,
            360,
            30,
            4_000_000,
            &MFVideoFormat_H264,
            false,
        )
        .expect("构造 H.264 输出类型（驱动默认 GOP）");
        // SAFETY: `default_gop` 有效；未设置的属性应读回错误。
        assert!(
            unsafe { default_gop.GetUINT32(&MF_MT_MAX_KEYFRAME_SPACING) }.is_err(),
            "重试路径不能再带无限 GOP 属性"
        );
    }

    /// 软件编码器候选排序：Windows 自带的 `H264 Encoder MFT` 必须排最前，
    /// DX12 异步编码器排最后，其它软件 MFT 居中；CLSID 判定大小写不敏感。
    #[test]
    fn software_encoder_rank_prefers_inbox_h264_mft() {
        assert_eq!(
            software_encoder_rank("H264 Encoder MFT", "（未知 CLSID）"),
            0,
            "系统自带 H264 Encoder MFT 按名字识别"
        );
        assert_eq!(
            software_encoder_rank("任意名字", SOFTWARE_H264_ENCODER_CLSID),
            0,
            "系统自带 H264 Encoder MFT 按 CLSID 识别"
        );
        assert_eq!(
            software_encoder_rank("任意名字", &SOFTWARE_H264_ENCODER_CLSID.to_lowercase()),
            0,
            "CLSID 比较应大小写不敏感"
        );
        assert_eq!(software_encoder_rank("Some Other H264 MFT", "{...}"), 1);
        assert_eq!(
            software_encoder_rank("Microsoft AVC DX12 Encoder", "（未知 CLSID）"),
            2,
            "DX12 异步编码器排最后"
        );
        // CLSID 命中优先于名字规则。
        assert_eq!(
            software_encoder_rank("DX12 weird name", SOFTWARE_H264_ENCODER_CLSID),
            0
        );
    }

    /// `ICodecAPI::GetValue` 回读的 `VARIANT` 解释：布尔/整数类型均可，其他类型与零值
    /// 都不算开启（QSV 回读 `VT_UI4(0)` 判为未生效的依据）。
    #[test]
    fn codec_flag_variant_roundtrip_and_unknown_types() {
        for (encoding, label) in [
            (FlagEncoding::Bool, "VT_BOOL"),
            (FlagEncoding::UInt32, "VT_UI4"),
        ] {
            let on = flag_variant(true, encoding);
            let off = flag_variant(false, encoding);
            assert_eq!(codec_flag_from_variant(&on), Some(true), "{label} 开");
            assert_eq!(codec_flag_from_variant(&off), Some(false), "{label} 关");
        }
        assert_eq!(
            codec_flag_from_variant(&VARIANT::default()),
            None,
            "VT_EMPTY 视为未知类型"
        );
        let mut i4 = VARIANT::default();
        // SAFETY: VARIANT 已零初始化；写 vt 与 VT_I4 成员。
        unsafe {
            (*i4.Anonymous.Anonymous).vt = VT_I4;
            (*i4.Anonymous.Anonymous).Anonymous.lVal = -1;
        }
        assert_eq!(codec_flag_from_variant(&i4), Some(true), "VT_I4 非零为开");
        let mut ui8 = VARIANT::default();
        // SAFETY: VARIANT 已零初始化；写 vt 与 VT_UI8 成员。
        unsafe {
            (*ui8.Anonymous.Anonymous).vt = VT_UI8;
            (*ui8.Anonymous.Anonymous).Anonymous.ullVal = 0;
        }
        assert_eq!(codec_flag_from_variant(&ui8), Some(false), "VT_UI8 零为关");
    }

    /// `variant_u32`：QP 上限回读的 `VARIANT` 解释（`VT_UI4` / `VT_I4` / `VT_UI8` / `VT_BOOL`），
    /// 负数/溢出/未知类型返回 `None`。
    #[test]
    fn variant_u32_reads_integer_and_bool_variants() {
        let mut ui4 = VARIANT::default();
        // SAFETY: VARIANT 已零初始化；写 vt 与 VT_UI4 成员。
        unsafe {
            (*ui4.Anonymous.Anonymous).vt = VT_UI4;
            (*ui4.Anonymous.Anonymous).Anonymous.ulVal = 20;
        }
        assert_eq!(variant_u32(&ui4), Some(20), "QSV 回读 maxQP 是 VT_UI4");
        let mut i4 = VARIANT::default();
        // SAFETY: 同上，写 VT_I4。
        unsafe {
            (*i4.Anonymous.Anonymous).vt = VT_I4;
            (*i4.Anonymous.Anonymous).Anonymous.lVal = -1;
        }
        assert_eq!(variant_u32(&i4), None, "负值不转成 u32");
        let mut ui8 = VARIANT::default();
        // SAFETY: 同上，写 VT_UI8。
        unsafe {
            (*ui8.Anonymous.Anonymous).vt = VT_UI8;
            (*ui8.Anonymous.Anonymous).Anonymous.ullVal = 51;
        }
        assert_eq!(variant_u32(&ui8), Some(51));
        let mut boolean = VARIANT::default();
        // SAFETY: 同上，写 VT_BOOL。
        unsafe {
            (*boolean.Anonymous.Anonymous).vt = VT_BOOL;
            (*boolean.Anonymous.Anonymous).Anonymous.boolVal =
                windows::Win32::Foundation::VARIANT_BOOL(-1);
        }
        assert_eq!(variant_u32(&boolean), Some(1));
        assert_eq!(variant_u32(&VARIANT::default()), None, "VT_EMPTY 未知类型");
    }

    /// 真实 MFT 的 intra-refresh 能力探测：只打印实测结论（不依赖具体厂商支持），
    /// 只断言跨厂商都成立的不变量（声明/启用/周期的一致性、软件路径恒不启用）。
    #[test]
    fn mft_intra_refresh_probe_reports_support_without_vendor_assertions() {
        if let Err(err) = mfplat::ensure_started() {
            eprintln!("跳过：Media Foundation 不可用 {err}");
            return;
        }
        if let Ok(activates) = enumerate_activates(CodecKind::H264, true) {
            for activate in &activates {
                let name = friendly_name(activate);
                let Ok(transform) = (unsafe { activate.ActivateObject::<IMFTransform>() }) else {
                    eprintln!("[intra-refresh 探测] {name}: 激活失败，跳过");
                    continue;
                };
                let Some(codec) = transform.cast::<ICodecAPI>().ok() else {
                    eprintln!("[intra-refresh 探测] {name}: 未暴露 ICodecAPI");
                    continue;
                };
                // SAFETY: `codec` 有效；只读查询。
                let supported =
                    unsafe { codec.IsSupported(&CODECAPI_AVEncVideoGradualIntraRefresh) }.is_ok();
                // SAFETY: 同上。
                let current = unsafe { codec.GetValue(&CODECAPI_AVEncVideoGradualIntraRefresh) }
                    .ok()
                    .and_then(|variant| codec_flag_from_variant(&variant));
                eprintln!(
                    "[intra-refresh 探测] 硬件 MFT {name}: IsSupported={supported} GetValue={current:?}"
                );
            }
        }
        match MfVideoEncoder::new(640, 360, 30, 2000) {
            Ok(encoder) => {
                eprintln!(
                    "[intra-refresh 探测] MfVideoEncoder::new -> {}: supports={} enabled={} period_frames={}",
                    encoder.mft_name(),
                    encoder.supports_intra_refresh(),
                    encoder.intra_refresh_enabled(),
                    encoder.intra_refresh_period_frames()
                );
                if encoder.intra_refresh_enabled() {
                    assert!(encoder.supports_intra_refresh(), "实际启用必然先声明支持");
                    assert_eq!(
                        encoder.intra_refresh_period_frames(),
                        encoder
                            .fps()
                            .saturating_mul(intra_refresh::INTRA_REFRESH_SECONDS),
                        "启用时期望周期与 NVENC 对齐：fps × 1 秒"
                    );
                } else {
                    assert_eq!(
                        encoder.intra_refresh_period_frames(),
                        0,
                        "未启用时周期应为 0"
                    );
                }
            }
            Err(err) => eprintln!("[intra-refresh 探测] 本机无可用硬件编码器，跳过：{err}"),
        }
        if let Ok(encoder) = MfVideoEncoder::new_software(640, 360, 30, 2000) {
            eprintln!(
                "[intra-refresh 探测] 软件编码器 {}: supports={} enabled={} period_frames={}",
                encoder.mft_name(),
                encoder.supports_intra_refresh(),
                encoder.intra_refresh_enabled(),
                encoder.intra_refresh_period_frames()
            );
            assert!(
                !encoder.supports_intra_refresh(),
                "软件 MFT 虽可能声称支持，但按策略不启用"
            );
            assert!(!encoder.intra_refresh_enabled());
            assert_eq!(encoder.intra_refresh_period_frames(), 0);
        }
    }

    /// 生成一帧带渐变的 RGBA（纯色会让编码器退化）。
    fn synthetic_rgba(width: u32, height: u32, frame: u8) -> Vec<u8> {
        let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);
        for y in 0..height {
            for x in 0..width {
                rgba.push(u8::try_from((x * 3 + u32::from(frame) * 7) % 256).unwrap_or(0));
                rgba.push(u8::try_from((y * 5 + u32::from(frame) * 3) % 256).unwrap_or(0));
                rgba.push(u8::try_from((x + y + u32::from(frame) * 11) % 256).unwrap_or(0));
                rgba.push(255);
            }
        }
        rgba
    }

    /// 真机验证（Windows 自带同步软件 MFT）：`new_software` 走 CPU 输入 NV12、无 D3D11
    /// 设备，输出 Annex B；首帧即关键帧 + SPS/PPS，强制关键帧生效，在线改码率不插 IDR，
    /// 复用前清空后仍能强制关键帧。
    ///
    /// 没有同步软件 H.264 编码器 MFT 的机器（精简系统）会打印跳过原因并返回。
    #[test]
    fn software_h264_encoder_encodes_annex_b_and_reconfigures() {
        // 参数校验不依赖本机是否装了软件 MFT。
        assert!(MfVideoEncoder::new_software(0, 360, 30, 2000).is_err());
        assert!(MfVideoEncoder::new_software(640, 361, 30, 2000).is_err());

        let listed = match enumerate_software_h264_encoders() {
            Ok(list) => list,
            Err(err) => {
                eprintln!("跳过：软件 H.264 编码器枚举失败 {err}");
                return;
            }
        };
        if listed.is_empty() {
            eprintln!("跳过：本机没有同步软件 H.264 编码器 MFT");
            return;
        }
        assert_eq!(
            listed[0].clsid, SOFTWARE_H264_ENCODER_CLSID,
            "系统自带 H264 Encoder MFT 应排在最前"
        );
        assert!(!listed[0].hardware, "软件枚举不得混入硬件 MFT");

        let mut encoder =
            MfVideoEncoder::new_software(640, 360, 30, 2000).expect("软件 H.264 编码器应能创建");
        assert!(encoder.is_software());
        assert_eq!(encoder.adapter_name(), "CPU");
        assert_eq!(encoder.codec(), CodecKind::H264);
        assert_eq!(encoder.dimensions(), (640, 360));
        assert_eq!(encoder.bitrate_kbps(), 2000);
        assert_eq!(encoder.fps(), 30);
        // 软件 MFT 按策略不启用 intra refresh（继续靠 10 s 周期 IDR 兜底）。
        assert!(
            !encoder.supports_intra_refresh(),
            "软件路径按策略不声明/不启用 intra refresh"
        );
        assert!(!encoder.intra_refresh_enabled());
        assert_eq!(encoder.intra_refresh_period_frames(), 0);

        // 1) 首帧强制关键帧：非空、Annex B、IDR + SPS/PPS、4 字节长度前缀自洽。
        let first = encoder
            .encode_rgba(&synthetic_rgba(640, 360, 0), true)
            .expect("软件 H.264 首帧编码");
        assert!(first.keyframe, "首帧应为关键帧");
        let payload = first.data.get(4..).expect("应带 4 字节大端长度前缀");
        assert_eq!(
            payload.len(),
            first.data.get(..4).map_or(0, |prefix| {
                u32::from_be_bytes([prefix[0], prefix[1], prefix[2], prefix[3]]) as usize
            }),
            "长度前缀应等于负载长度"
        );
        assert!(
            payload.starts_with(&[0, 0, 0, 1]) || payload.starts_with(&[0, 0, 1]),
            "输出应为 Annex B"
        );
        assert!(bitstream::has_keyframe(payload, CodecKind::H264));
        assert!(bitstream::has_parameter_sets(payload, CodecKind::H264));

        // 2) 后续普通帧是非关键帧 P 帧。
        let second = encoder
            .encode_rgba(&synthetic_rgba(640, 360, 1), false)
            .expect("P 帧编码");
        assert!(!second.keyframe, "第二帧不应是关键帧");
        assert!(!second.data.is_empty());

        // 3) 中途强制关键帧必须产出 IDR（且带参数集）。
        let forced = encoder
            .encode_rgba(&synthetic_rgba(640, 360, 2), true)
            .expect("强制关键帧");
        assert!(forced.keyframe, "强制关键帧应产出 IDR");
        let forced_payload = forced.data.get(4..).unwrap_or_default();
        assert!(bitstream::has_parameter_sets(
            forced_payload,
            CodecKind::H264
        ));

        // 4) 在线改码率：不重建、不插 IDR。
        encoder
            .set_bitrate(1200)
            .expect("软件 MFT 支持在线改码率（ICodecAPI）");
        assert_eq!(encoder.bitrate_kbps(), 1200);
        let after_bitrate = encoder
            .encode_rgba(&synthetic_rgba(640, 360, 3), false)
            .expect("改码率后编码");
        assert!(
            !after_bitrate.keyframe,
            "在线改码率不得插入 IDR（实测系统软件 MFT 不插）"
        );

        // 5) 在线改帧率：尽力而为。支持时不插 IDR；不支持时返回明确错误（上层保留逻辑帧率）。
        match encoder.set_fps(15) {
            Ok(()) => {
                assert_eq!(encoder.fps(), 15);
                let after_fps = encoder
                    .encode_rgba(&synthetic_rgba(640, 360, 4), false)
                    .expect("改帧率后编码");
                assert!(!after_fps.keyframe, "在线改帧率不得插入 IDR");
            }
            Err(err) => {
                assert_eq!(encoder.fps(), 30, "改帧率失败时保持原帧率");
                eprintln!("软件 MFT 不支持在线改帧率（由上层保留逻辑帧率）：{err}");
            }
        }

        // 6) 复用前清空（同步 MFT 排空残留输出），下一场首帧强制关键帧照常可用。
        encoder.prepare_reuse().expect("同步 MFT 复用清空");
        let reused_first = encoder
            .encode_rgba(&synthetic_rgba(640, 360, 5), true)
            .expect("复用后首帧");
        assert!(reused_first.keyframe, "复用后的首帧强制关键帧应生效");
    }
}
