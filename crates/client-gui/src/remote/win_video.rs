//! Windows GUI 路径的硬件采集与 H.264 / H.265 硬编解码适配。
//!
//! # 分工
//!
//! - **采集**：优先用 `rust-tunnel-win-video` 的 WGC/DXGI（自顶向下 BGRA，
//!   4K 实测约 20 ms/帧），失败时**逐帧回退**到既有的 xcap（GDI）。
//! - **编码**：NVENC / Intel-AMD 硬件 MFT，H.264 与 H.265/HEVC 各一个工厂。采集纹理与
//!   编码器**同设备**时直接注册给 NVENC（零拷贝，不落 CPU）：尺寸相等就原样直通，尺寸
//!   不等（4K 采集 → 1920 编码）先用同一块 GPU 上的 VideoProcessor 缩到编码尺寸再直通；
//!   只有跨设备（混合显卡）或直通在本会话失败过时才回读 BGRA，必要时 CPU 盒式下采样后上传。
//!   H.264 的工厂是**组合工厂**（[`H264EncoderFactory`]）：NVENC / 硬件 MFT 都不可用（或
//!   会话建立时创建失败）就回退到 Windows 自带的软件 `H264 Encoder MFT`（CPU 输入 NV12，
//!   4:2:0，两端都能硬解），不再直接落到 VP9 4:4:4 软件编码（实测仅约 9 fps）。H.265 仍
//!   只有硬件路径。
//! - **编码器复用**：硬件 **MFT** 编码器放在 [`super::encoder_reuse`] 的进程级单槽池里跨
//!   会话复用（Intel MFT 每实例化/销毁一次，驱动永久留下约 15 MB working set；实测数据见
//!   该模块文档）。键 = 编码标准 + 编码尺寸 + 编码器绑定的采集 D3D11 设备；NVENC 不累积
//!   泄漏、且适配器带会话级失败锁存，故不池化。软件 H.264 编码器用自己的单槽池
//!   （[`SoftwareH264EncoderFactory`]，键固定 `device = None`），与硬件池分开。
//! - **解码**：Media Foundation 的 `MSH264DecoderMFT` / `MSH265DecoderMFT`（控制器侧）。
//!   解码器工厂带进程级健康表（[`super::decoder_health`]）：`configure` 失败、请求 `Auto`
//!   却回退软件、DXVA 解码反复报错、或短时间内被控制器反复重建时，把 DXVA 记为降级并在
//!   冷却期内直接请求软件解码；冷却结束自动回到默认 DXVA 优先；软件也失败则清表回到默认。
//!
//! 平台能力探测在 [`factories`]：NVENC（DLL + NVIDIA 适配器）可用、或 NVENC
//! 不可用但硬件 MFT 可用时才注入对应标准的编码工厂。**H.264 额外带软件回退**：没有硬件、
//! 或硬件编码器在会话建立时创建失败，就落到 Windows 自带的软件 `H264 Encoder MFT`
//! （仍声明 H.264 能力，4:2:0 两端可硬解）；只有软硬件 H.264 都没有时该侧才保持 `None`，
//! 数据面协商回退（H.265 → H.264 → VP9）。**编码后端在 `create()` 时按采集适配器选路**
//! （见 [`choose_backend`]）：混合显卡下采集设备常是 Intel 核显，此时优先 QSV MFT
//! 才能复用同一块设备；无条件优先 NVENC 只会退化成跨设备回读。
//!
//! **实例模式（`--instance`）也复用这里**：`remote::win_hybrid` 在当前桌面为
//! `Default` 时用本模块的 WGC/DXGI + GPU 纹理直通；`Winlogon` / `Screen-saver`
//! 等安全桌面仍由 `win-platform` 的 GDI `BitBlt` 采集。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use rust_tunnel_remote::codec::{
    DecodeTimings, DeferredCollect, VideoDecoderApi, VideoDecoderFactory, VideoEncoderApi,
    VideoEncoderFactory,
};
use rust_tunnel_remote::screen::{
    CaptureInfo, CapturedPatches, CursorShape, DecoderInfo, EncoderInfo, ScreenPatch,
};
use rust_tunnel_remote::video::NATIVE_MAX_ENCODE_WIDTH;
use rust_tunnel_remote::{
    encode_dimensions, CodecId, DecodedNv12, DecodedVideoFrame, DisplayInfo, EncodedVideo,
    GpuFrame, RawFrame, RemoteError, RemoteResult, ScreenSource, MAX_ENCODE_WIDTH,
};
use rust_tunnel_win_video::capture::{self, BgraReadback, CaptureSource};
use rust_tunnel_win_video::codec::CodecKind;
use rust_tunnel_win_video::d3d11;
use rust_tunnel_win_video::decode::{
    DecodePhaseTimings, H264DecodePath, H264HardwarePreference, H264OutputMode, MfVideoDecoder,
};
use rust_tunnel_win_video::mft_encoder::{
    enumerate_encoders, enumerate_software_h264_encoders, MfVideoEncoder,
};
use rust_tunnel_win_video::nvenc::{EncoderConfig, InputFormat, NvencApi, NvencEncoder};
use rust_tunnel_win_video::pixels::{bgra_to_rgba, scale_bgra_to_rgba, scale_rgba_box};
use rust_tunnel_win_video::scale::{TextureScaler, OUTPUT_RING};
use rust_tunnel_win_video::WinVideoError;
use tracing::{debug, info, warn};

use super::decoder_health::{
    rank_decode_candidates, AdapterCandidate, DecodeBackend, DecodeCandidate, DecoderHealth,
    HealthEvent, ObservedPath,
};
use super::encoder_reuse::{EncoderKey, EncoderPool, PooledEncoder, ReusableEncoder};
use super::zero_copy;
use super::XcapScreen;

/// 已缓存采集源的重新校验间隔。
///
/// 缓存有效期内不再调 `xcap::Monitor::all()` 与 `capture::enumerate_monitors()`：
/// 两者每帧各枚举一次显示器，在老 CPU 上是可测开销。2 秒的迟滞对插拔显示器/
/// 改分辨率来说足够短，又足以让绝大多数帧走零枚举的快路径。
const SOURCE_RECHECK_INTERVAL: Duration = Duration::from_secs(2);

/// 全量重枚举的兜底间隔（`xcap::Monitor::all()` + `capture::enumerate_monitors()`）。
///
/// 2 秒一次的常规校验走缓存的 `HMONITOR` + `GetMonitorInfoW`（微秒级，见
/// [`capture::monitor_rect`]）；只有几何/句柄对不上（显示器插拔、改分辨率、拓扑变化）或
/// 距上次全量枚举超过本间隔时才做昂贵的全量枚举。此前每 2 秒都全量枚举，在 4K60 压测里
/// 表现为采集阶段每 2 秒一次的 16 ms 尖峰（cap max≈16 ms / p99 明显高于 p95）。
const SOURCE_FULL_RECHECK_INTERVAL: Duration = Duration::from_secs(30);

/// 采集源重建失败后的首次退避时长（之后指数翻倍，封顶 [`REOPEN_BACKOFF_MAX`]）。
///
/// 显示器关屏期间每次 `open_best` 都要等首帧超时（2 秒）才失败；不设退避的话每拍
/// 采集都会阻塞两秒，采集线程会被彻底拖住，显示器回来后的恢复也会被拖慢。
const REOPEN_BACKOFF_BASE: Duration = Duration::from_millis(500);

/// 采集源重建退避的上限：显示器重新打开后最迟约 2 秒内会再次尝试打开。
const REOPEN_BACKOFF_MAX: Duration = Duration::from_secs(2);

/// 某个显示器采集源重建失败的退避状态。
#[derive(Debug, Clone, Copy)]
struct ReopenBackoff {
    /// 下一次允许尝试重建的时刻。
    retry_at: Instant,
    /// 连续失败次数（用于指数退避）。
    failures: u32,
}

/// `with_source` 内部的采集失败分类。
///
/// 区分两类错误的唯一目的是恢复策略不同：显示链路中断（显示器关屏/拔掉）是
/// **可恢复**的，必须丢掉失效的采集源、退避重建，期间冻结上一帧且**绝不能**据此
/// 永久禁用 GPU 路径；其它错误沿用既有处理（回退 CPU / 禁用 GPU）。
enum SourceError {
    /// 显示链路中断 / 显示器不可用（含 WGC 采集停滞）。
    DisplayLost(String),
    /// 其它硬件采集失败。
    Other(String),
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DisplayLost(msg) | Self::Other(msg) => f.write_str(msg),
        }
    }
}

/// 把 win-video 的采集错误分成「显示链路中断（可恢复）」与「其它故障」。
///
/// [`WinVideoError::DisplayStalled`] 是 WGC 连续 1.5 秒拿不到新帧：WGC 在静止桌面上
/// 也按合成器节奏持续产帧，所以这只可能是显示器关屏/断开或捕获会话失效。
fn map_source_error(err: WinVideoError, what: &str) -> SourceError {
    match err {
        WinVideoError::DisplayStalled(detail) => {
            SourceError::DisplayLost(format!("{what}停滞: {detail}"))
        }
        other => SourceError::Other(format!("{what}失败: {other}")),
    }
}

/// 一个已打开的硬件采集源及其对应的显示器几何。
struct CachedSource {
    /// WGC 或 DXGI 采集源。
    source: Box<dyn CaptureSource>,
    /// 打开时的虚拟桌面几何；几何变化时丢弃重开。
    geometry: Geometry,
    /// 最近一次完成枚举/几何校验的时刻（缓存有效期从这里算）。
    checked_at: Instant,
    /// 最近一次全量枚举（xcap + win-video `enumerate_monitors`）的时刻。
    ///
    /// 常规 2 秒校验只用缓存的 `hmonitor` 调 `GetMonitorInfoW`；本时刻用于兜底触发全量
    /// 重枚举（见 [`SOURCE_FULL_RECHECK_INTERVAL`]）。
    full_checked_at: Instant,
    /// 打开采集源时的 `HMONITOR`（win-video 的 `MonitorInfo::hmonitor` 指针值）。
    ///
    /// 常规校验用它做 `GetMonitorInfoW`：句柄失效（返回 `None`）或矩形变化时回退全量枚举。
    hmonitor: isize,
    /// 打开采集源时 win-video `enumerate_monitors` 给出的显示器矩形（与 `GetMonitorInfoW`
    /// 同一个 Win32 API / DPI 上下文，因此可与 `monitor_rect` 直接比较）。
    ///
    /// **不能拿上面的 `geometry` 比**：`geometry` 来自 `xcap::Monitor` 的像素口径；在未声明
    /// DPI 感知等场景下 xcap 与 Win32 的缩放口径可能不同，误判成「几何变化」会在每 2 秒
    /// 校验时回退全量枚举（实测该路径一次可卡 150 ms+，表现为采集周期尖峰）。
    hardware_rect: (i32, i32, u32, u32),
    /// 上次汇入 [`WinVideoScreen::no_new_frame`] 的源内计数。
    ///
    /// [`CaptureSource::stats`] 只反映**当前这个采集源实例**的累计值，采集源重建后
    /// 会从 0 开始；这里记住已汇出的水位，只把增量加到进程级计数上，总量因此不会倒退。
    reported_no_new_frame: u64,
}

/// 显示器的虚拟桌面几何（物理像素）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Geometry {
    /// 左边界。
    left: i32,
    /// 上边界。
    top: i32,
    /// 宽度。
    width: u32,
    /// 高度。
    height: u32,
}

/// 进程级 GPU 采集/编码上下文。
///
/// **为什么是进程级**：采集源（`WinVideoScreen`）与编码器工厂（`MftEncoderFactory`）
/// 由不同的构造路径创建，签名不适合再传一个设备参数。采集成功后把设备记在这里，
/// MFT 工厂创建编码器时复用同一个 `Arc<D3d11>`——`encode_texture` 的
/// `Arc::ptr_eq` 校验要求采集纹理与编码器同设备。
///
/// `disabled` 是**单向开关**：任何一次 GPU 采集/编码失败都会永久禁用本进程的 GPU
/// 路径（回退 CPU），避免每帧都重试一次注定失败的操作。`RUST_TUNNEL_DISABLE_GPU_CAPTURE`
/// 在初始化时就把它置为 `true`。
struct GpuContext {
    /// 最近一次成功 GPU 采集所用的设备。
    device: Mutex<Option<Arc<d3d11::D3d11>>>,
    /// 是否已禁用 GPU 路径（进程级，单向）。
    disabled: AtomicBool,
    /// 禁用原因（只在第一次禁用时写入；供被控端遥测上报）。
    disable_reason: Mutex<Option<String>>,
    /// 是否已经打印过「GPU 路径已启用」日志（只打一次）。
    logged: AtomicBool,
    /// 编码器工厂最近一次能否接受 **GPU 纹理**（`MftAdapter::gpu`）。
    ///
    /// `false` = 当前会话的编码器按 CPU 输入创建（采集设备不是 Intel，或
    /// `new_with_device` 失败）。`ScreenSource` 必须在下一帧改交 CPU 帧——否则
    /// `MftAdapter::encode_frame` 的 `!self.gpu` 分支会拒绝 GPU 帧。
    /// 每次会话开始时由 `supports_gpu_capture()` 重置为 `true`（乐观重试）。
    encode_gpu_ok: AtomicBool,
}

impl GpuContext {
    /// 记录（或更新）采集设备。
    fn set_device(&self, device: Arc<d3d11::D3d11>) {
        *self.device.lock().unwrap_or_else(PoisonError::into_inner) = Some(device);
    }

    /// 取当前采集设备（未采过帧时为 `None`）。
    fn device(&self) -> Option<Arc<d3d11::D3d11>> {
        self.device
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 禁用 GPU 路径（幂等；只有第一次调用会 `warn!`）。
    ///
    /// **原因只在第一次写入**：`disabled` 是单向开关，第一个把路径关掉的原因才是
    /// 用户需要看到的那一个；后续失败多半是它的连带后果。
    fn disable(&self, reason: &str) {
        if !self.disabled.swap(true, Ordering::SeqCst) {
            *self
                .disable_reason
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(reason.to_owned());
            warn!("GPU 采集/编码已禁用，回退 CPU 路径：{reason}");
        }
    }

    /// GPU 路径是否已禁用。
    fn is_disabled(&self) -> bool {
        self.disabled.load(Ordering::SeqCst)
    }

    /// 当前会话的编码器能否接受 GPU 纹理（见 [`Self::encode_gpu_ok`]）。
    fn encode_gpu_ok(&self) -> bool {
        self.encode_gpu_ok.load(Ordering::SeqCst)
    }

    /// 记录编码器工厂的最新结论（创建编码器时写入）。
    fn set_encode_gpu_ok(&self, ok: bool) {
        self.encode_gpu_ok.store(ok, Ordering::SeqCst);
    }

    /// 禁用原因（未禁用时为 `None`）。
    fn disable_reason(&self) -> Option<String> {
        self.disable_reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 首次成功 GPU 采集时打印一条启用日志。
    fn log_enabled_once(&self, adapter: &str) {
        if !self.logged.swap(true, Ordering::SeqCst) {
            // GUI 日志层会丢 tracing 字段，故全部内联进消息文本。
            info!("GPU 零拷贝采集/编码已启用 adapter={adapter}");
        }
    }
}

/// 进程级 GPU 上下文（见 [`GpuContext`]）。
static GPU_CONTEXT: OnceLock<Arc<GpuContext>> = OnceLock::new();

/// 取（或首次构造）进程级 GPU 上下文。
fn gpu_context() -> &'static Arc<GpuContext> {
    GPU_CONTEXT.get_or_init(|| {
        // 现场诊断开关：置该环境变量即完全禁用 GPU 采集/编码（回退 CPU）。
        let env_disabled = std::env::var_os("RUST_TUNNEL_DISABLE_GPU_CAPTURE").is_some();
        if env_disabled {
            info!("RUST_TUNNEL_DISABLE_GPU_CAPTURE 已设置，GPU 采集/编码保持禁用");
        }
        Arc::new(GpuContext {
            device: Mutex::new(None),
            disabled: AtomicBool::new(env_disabled),
            disable_reason: Mutex::new(
                env_disabled.then(|| "RUST_TUNNEL_DISABLE_GPU_CAPTURE 已设置".to_owned()),
            ),
            logged: AtomicBool::new(false),
            encode_gpu_ok: AtomicBool::new(true),
        })
    })
}

/// 当前会话的编码器能否接受 GPU 纹理（供 `ScreenSource` 在采集侧判断）。
///
/// 只有 `MftEncoderFactory::create` 会把它置 `false`（非 Intel 采集设备、或
/// `new_with_device` 失败）；`supports_gpu_capture()` 在每次会话开始时重置为
/// `true`，让新会话有机会重新协商。
#[must_use]
pub(crate) fn encode_gpu_input_available() -> bool {
    gpu_context().encode_gpu_ok()
}

/// 引擎侧 [`RawFrame::gpu`] 的 Windows 载体：一张采集源纹理池里的 BGRA 纹理。
///
/// `frame.width/height`（逻辑编码尺寸）可能小于纹理的物理尺寸（4K 采集先按会话
/// 上限封顶：默认 1920，原生分辨率下就是 3840），故这里同时保留
/// `source_width/source_height` 供编码器缩放。
struct WinGpuFrame {
    /// 采集纹理（持有池槽位租约，直到整帧被丢弃）。
    texture: capture::CapturedTexture,
    /// 纹理的物理宽度。
    source_width: u32,
    /// 纹理的物理高度。
    source_height: u32,
}

impl GpuFrame for WinGpuFrame {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// 硬件优先、xcap 兜底的屏幕采集源。
///
/// `displays()` 刻意继续用 xcap：`DisplayInfo.id` 必须与 [`super::EnigoInput`]
/// 的坐标查询（同样来自 xcap）保持一致，否则多显示器下输入会整体错位。
pub struct WinVideoScreen {
    /// 每个显示器 id 对应的已打开采集源。
    sources: Mutex<HashMap<u32, CachedSource>>,
    /// 本会话的编码宽度上限（像素）。引擎在会话开始、codec 协商完成后设定：
    /// 默认 1920，硬件 H.264 + 原生分辨率时 3840（见 [`clamp_encode_width`]）。
    max_encode_width: AtomicU32,
    /// 最近一次采集/补丁请求的显示器 id（`u32::MAX` = 尚未采集过）。
    ///
    /// [`ScreenSource::capture_info`] 没有显示器参数，只能按「当前正在采的那台」
    /// 回答后端口径。
    last_display: AtomicU32,
    /// 硬件采集失败、回退 xcap 的累计次数（`CaptureInfo::fallbacks`）。
    xcap_fallbacks: AtomicU64,
    /// 「无新帧」的累计次数（`CaptureInfo::no_new_frame`，跨采集源重建累加）。
    no_new_frame: AtomicU64,
    /// `open_best` 最终落到 DXGI 的累计次数（`CaptureInfo::open_fallbacks`）。
    open_fallbacks: AtomicU64,
    /// 最近一次采集是否真的走了 **GPU 纹理路径**（`capture_gpu`/`capture_patches`）。
    ///
    /// 不能只看 `gpu_context().is_disabled()`：VP9 会话/未协商 H.264 时引擎走 CPU 采集
    /// （WGC 纹理回读到 BGRA），此时 GPU 能力可用但**没有零拷贝**，角标不能谎报 GPU。
    last_capture_was_gpu: AtomicBool,
    /// 最近一次采集的 `(后端, 适配器名)`。
    ///
    /// **独立于 `sources` 的一把小锁**：`sources` 在采集期间是**一直持有**的（`with_source`
    /// 把整次采集包在锁里）。`capture_info()` 从 async 心跳里调用，若去读 `sources` 就会
    /// 被一次 10ms 的采集阻塞；这里只在换显示器/重建采集源时更新，读侧永远不等采集。
    identity: Mutex<(String, String)>,
    /// 每个显示器采集源重建失败的退避状态（见 [`ReopenBackoff`]）。
    ///
    /// 独立于 `sources` 的小锁：只在打开/重建失败与成功时访问，不在每帧采集的快路径上。
    reopen: Mutex<HashMap<u32, ReopenBackoff>>,
    /// 每个显示器最近一次成功采集的帧（附缓存时刻），供显示链路中断期间冻结复用。
    ///
    /// 用途：显示器电源键关屏/断开期间采集源已失效，冻结返回上一帧让控制器画面停在
    /// 最后一帧（而不是每拍报错刷日志或黑屏）；显示器回来后新采集源出帧自动替换。
    /// 写入策略见 [`Self::remember_frame`]（GPU 帧克隆只增引用，CPU 帧限频拷贝）。
    last_frames: Mutex<HashMap<u32, (Instant, RawFrame)>>,
}

/// CPU 帧冻结快照的刷新间隔（见 [`WinVideoScreen::remember_frame`]）。
const CPU_FRAME_SNAPSHOT_INTERVAL: Duration = Duration::from_secs(1);

impl WinVideoScreen {
    /// 构造采集源（不预打开任何设备）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            sources: Mutex::new(HashMap::new()),
            max_encode_width: AtomicU32::new(MAX_ENCODE_WIDTH),
            last_display: AtomicU32::new(u32::MAX),
            xcap_fallbacks: AtomicU64::new(0),
            no_new_frame: AtomicU64::new(0),
            open_fallbacks: AtomicU64::new(0),
            last_capture_was_gpu: AtomicBool::new(false),
            identity: Mutex::new((String::new(), String::new())),
            reopen: Mutex::new(HashMap::new()),
            last_frames: Mutex::new(HashMap::new()),
        }
    }

    /// 显示器 `display_id` 当前是否允许尝试打开/重建采集源（退避期内返回 `false`）。
    fn reopen_allowed(&self, display_id: u32) -> bool {
        let map = self.reopen.lock().unwrap_or_else(PoisonError::into_inner);
        map.get(&display_id)
            .is_none_or(|state| Instant::now() >= state.retry_at)
    }

    /// 记一次采集源重建失败并推进退避（返回本次退避时长）。
    fn note_reopen_failure(&self, display_id: u32) {
        let mut map = self.reopen.lock().unwrap_or_else(PoisonError::into_inner);
        let state = map.entry(display_id).or_insert(ReopenBackoff {
            retry_at: Instant::now(),
            failures: 0,
        });
        state.failures = state.failures.saturating_add(1);
        let shift = state.failures.saturating_sub(1).min(4);
        let delay = REOPEN_BACKOFF_BASE
            .saturating_mul(1_u32 << shift)
            .min(REOPEN_BACKOFF_MAX);
        state.retry_at = Instant::now() + delay;
    }

    /// 采集源成功打开：清掉该显示器的重建退避。
    fn clear_reopen_failure(&self, display_id: u32) {
        self.reopen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&display_id);
    }

    /// 记住最近一帧成功采集的画面，供显示链路中断期间冻结复用。
    ///
    /// GPU 帧克隆只是多一个 `Arc` 引用（纹理 + 租约），每帧都可以更新；CPU 帧克隆
    /// 会复制整块 `rgba`（1080p 约 8 MB），按 [`CPU_FRAME_SNAPSHOT_INTERVAL`] 限频刷新，
    /// 避免正常采集路径上每帧多一次无谓的大内存拷贝。
    fn remember_frame(&self, display_id: u32, frame: &RawFrame) {
        let mut frames = self
            .last_frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let refresh = match frames.get(&display_id) {
            None => true,
            Some((at, cached)) => {
                frame.gpu.is_some()
                    || cached.gpu.is_some()
                    || at.elapsed() >= CPU_FRAME_SNAPSHOT_INTERVAL
            }
        };
        if refresh {
            frames.insert(display_id, (Instant::now(), frame.clone()));
        }
    }

    /// 显示链路中断期间的冻结帧：上一帧的克隆，但标记 `changed = false`，
    /// 编码循环据此跳过本拍（控制器画面停在最后一帧），值不变本身也会被去重。
    fn stale_frame(&self, display_id: u32) -> Option<RawFrame> {
        let frames = self
            .last_frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        frames.get(&display_id).map(|(_, frame)| {
            let mut frozen = frame.clone();
            frozen.display = display_id;
            frozen.changed = false;
            frozen.changed_permille = 0;
            frozen
        })
    }

    /// 显示链路中断时的统一处理：有上一帧就冻结返回，否则报可读错误。
    ///
    /// 冻结返回而不是每拍 `Err`：显示器关屏可能持续几分钟，每拍报错会让引擎日志
    /// 每秒刷几十行；返回 `changed = false` 的上一帧则与静止桌面完全同路径。
    fn frozen_or_error(&self, display_id: u32, msg: String) -> RemoteResult<RawFrame> {
        match self.stale_frame(display_id) {
            Some(frame) => Ok(frame),
            None => Err(RemoteError::Platform(msg)),
        }
    }

    /// 记录最近一次采集的后端与适配器（换显示器/重建采集源/xcap 回退时调用）。
    fn set_identity(&self, backend: String, adapter: String) {
        if let Ok(mut slot) = self.identity.lock() {
            *slot = (backend, adapter);
        }
    }

    /// 取最近一次采集的 `(后端, 适配器名)`；尚未采集时两者都是空串。
    fn identity(&self) -> (String, String) {
        self.identity
            .lock()
            .map_or_else(|e| e.into_inner().clone(), |slot| slot.clone())
    }

    /// 从采集源读一次后端/适配器并记进 [`Self::identity`]。
    ///
    /// 只在打开/切换采集源时调用，**不在每帧路径上**。
    fn record_source_identity(&self, source: &dyn CaptureSource) {
        let backend = source.backend().to_string();
        let adapter = source
            .device()
            .map_or_else(String::new, |device| device.adapter.name.clone());
        self.set_identity(backend, adapter);
    }

    /// 当前会话的编码宽度上限。
    fn max_encode_width(&self) -> u32 {
        self.max_encode_width.load(Ordering::Relaxed)
    }

    /// GPU 路径是否仍可用（**无副作用**）。
    ///
    /// 与 [`ScreenSource::supports_gpu_capture`] 的区别：后者是「会话开始，把
    /// `encode_gpu_ok` 重置为乐观值再回答」，只能每会话调一次；本方法只读进程级
    /// 禁用标志，可以逐拍轮询（见 `ScreenSource::gpu_capture_ready`）。
    ///
    /// 取 `&self` 是为了和 `ScreenSource` 上的其余能力判定保持同一套调用形态
    /// （调用方手里总是 `&WinVideoScreen`），实现本身不需要实例字段。
    #[expect(
        clippy::unused_self,
        reason = "按能力判定的调用形态保留 &self，与 ScreenSource 的 supports_* 一致"
    )]
    pub(crate) fn gpu_path_available(&self) -> bool {
        !gpu_context().is_disabled()
    }

    /// 在缓存/重建好的采集源上执行一次操作。
    ///
    /// 采集源缓存命中且校验未过期时**不枚举任何显示器**，直接调用；否则重新
    /// 枚举、比对几何，必要时重建采集源。操作失败会把缓存项移除，下一次调用
    /// 重新尝试打开（`open_best` 内部按 WGC → DXGI 顺序选择）；可恢复的显示链路
    /// 错误（[`SourceError::DisplayLost`]）还会进入退避，避免显示器关屏期间每拍
    /// 都阻塞在打开/首帧超时上，并保证显示器重新打开后能自动重建采集源。
    fn with_source<R>(
        &self,
        display_id: u32,
        action: impl FnOnce(&mut dyn CaptureSource) -> Result<R, SourceError>,
    ) -> Result<R, SourceError> {
        // 遥测口径是「当前正在采的显示器」：`capture_info()` 没有显示器参数。
        let previous_display = self.last_display.swap(display_id, Ordering::Relaxed);
        let mut sources = self.sources.lock().unwrap_or_else(PoisonError::into_inner);
        let has_source = sources.contains_key(&display_id);
        if !has_source && !self.reopen_allowed(display_id) {
            // 显示器还没回来（或采集源刚失效）：退避期内快速失败，不阻塞采集线程。
            return Err(SourceError::DisplayLost(format!(
                "显示器 {display_id} 的采集源暂不可用（等待显示器恢复后自动重建）"
            )));
        }
        let cache_fresh = sources
            .get(&display_id)
            .is_some_and(|cached| cached.checked_at.elapsed() < SOURCE_RECHECK_INTERVAL);
        if !cache_fresh {
            self.refresh_cached_source(&mut sources, display_id)?;
        }
        // 切显示器时采集源可能直接命中缓存（refresh 不会跑），这里补一次身份更新。
        // 只在 id 变化时做，正常采集不额外加锁/克隆。
        if previous_display != display_id {
            if let Some(cached) = sources.get(&display_id) {
                self.record_source_identity(cached.source.as_ref());
            }
        }
        let result = match sources.get_mut(&display_id) {
            Some(cached) => action(cached.source.as_mut()),
            None => Err(SourceError::Other("硬件采集源缓存丢失".to_owned())),
        };
        // 先汇出采集源的增量再从缓存里删：错误路径丢掉缓存项时，这段计数不能跟着丢。
        if let Some(cached) = sources.get_mut(&display_id) {
            self.harvest_counters(cached);
        }
        if let Err(err) = &result {
            sources.remove(&display_id);
            // 显示链路中断（采集停滞/显示器消失）：失效的采集会话已不可用，下次重开
            // 也走退避，避免每拍都等 2 秒首帧超时；显示器回来后由退避到期的重试恢复。
            if matches!(err, SourceError::DisplayLost(_)) {
                self.note_reopen_failure(display_id);
            }
        }
        result
    }

    /// 把采集源自上次汇出以来的「无新帧」增量加到进程级累计值上。
    ///
    /// 采集源的计数是**每个实例各自**从 0 开始的（[`CaptureSource::stats`]），
    /// 重建会换一个新实例；靠水位求差才能让上报的累计值单调。
    fn harvest_counters(&self, cached: &mut CachedSource) {
        let total = cached.source.stats().no_new_frame;
        let delta = total.saturating_sub(cached.reported_no_new_frame);
        cached.reported_no_new_frame = total;
        if delta > 0 {
            self.no_new_frame.fetch_add(delta, Ordering::Relaxed);
        }
    }

    /// 丢弃所有已打开的采集源（WGC/DXGI 会话与纹理池），下次采集重新打开。
    ///
    /// 实例的混合采集在**离开 `Default` 桌面**（锁屏/屏保）时调用：WGC 的捕获项
    /// 与 DXGI 的 duplication 都绑定在当时的桌面/输出上，留在缓存里只会在解锁
    /// 回来时先失败一次。计数器与编码宽度上限刻意保留：它们是会话/进程级读数，
    /// 不随桌面切换归零。
    pub(crate) fn reset_capture_sources(&self) {
        let mut sources = self.sources.lock().unwrap_or_else(PoisonError::into_inner);
        sources.clear();
        self.last_display.store(u32::MAX, Ordering::Relaxed);
        self.last_capture_was_gpu.store(false, Ordering::Relaxed);
        // 冻结快照属于上一段桌面画面，不跨桌面保留；重建退避也一并复位，回到
        // Default 后第一拍就能立即尝试打开，而不是等上一轮的退避到期。
        self.last_frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.reopen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// 当前采集源的「后端名 + 采集 D3D11 适配器名」。
    ///
    /// 缓存里没有采集源时（本拍之前从未采过帧、或最近一次硬件采集失败走了 xcap）
    /// 只能给出回退结论：发生过 xcap 回退就报 `xcap` 且没有适配器可报。
    /// 尝试用硬件后端采集一帧 **CPU RGBA**；失败时由调用方回退 xcap。
    fn capture_hardware(&self, display_id: u32) -> RemoteResult<RawFrame> {
        let captured = match self.with_source(display_id, |source| {
            source
                .capture()
                .map_err(|err| map_source_error(err, "硬件采集"))
        }) {
            Ok(captured) => captured,
            Err(SourceError::DisplayLost(msg)) => return self.frozen_or_error(display_id, msg),
            Err(SourceError::Other(msg)) => return Err(RemoteError::Platform(msg)),
        };
        // **在采集层就按会话上限封顶**：4K 源若原样交给引擎，会先生成 33 MB
        // 的 RGBA、再做一次 memcmp 去重与下采样；这里一步 BGRA→目标尺寸 RGBA
        // 把中间缓冲直接压到上限尺寸（默认 1920×1080，原生分辨率下 3840）。
        // `rates.scale` 仍由引擎在这之后生效（例如「流畅」档在半分辨率上再乘 0.5）。
        let max_width = self.max_encode_width();
        let (dst_width, dst_height) =
            encode_dimensions(captured.width, captured.height, 1.0, max_width);
        let rgba = if (captured.width, captured.height) == (dst_width, dst_height) {
            bgra_to_rgba(&captured.bgra)
        } else {
            scale_bgra_to_rgba(
                &captured.bgra,
                captured.width,
                captured.height,
                dst_width,
                dst_height,
            )
            .map_err(|err| RemoteError::Platform(format!("采集下采样失败: {err}")))?
        };
        let frame = RawFrame {
            display: display_id,
            width: dst_width,
            height: dst_height,
            rgba,
            gpu: None,
            // 这是 WGC 的 CPU 读回路径，没有便宜的变化信号，交由引擎按 memcmp 去重。
            changed: true,
            // 面积未知 = 满帧：CPU 路径不参与按面积收紧码率。
            changed_permille: 1000,
        };
        self.remember_frame(display_id, &frame);
        Ok(frame)
    }

    /// 用硬件后端采集一帧 **GPU 纹理**（不落 CPU）。
    ///
    /// 逻辑尺寸与 CPU 路径一致：先按**会话上限**（默认
    /// [`MAX_ENCODE_WIDTH`]，原生分辨率下 [`NATIVE_MAX_ENCODE_WIDTH`]）封顶，
    /// `rates.scale` 稍后由引擎施加。任何一次失败都会**永久禁用**本进程的 GPU
    /// 路径并回退到 [`Self::capture`]（CPU），而不是每帧重试。
    ///
    /// 同时把采集层的**像素级**变化判断填进 [`RawFrame::changed`] 与变化面积
    /// [`RawFrame::changed_permille`]：前者决定是否跳过这一拍，后者供被控端按内容活跃度
    /// 收紧码率/帧率（CPU 路径仍靠 memcmp 去重，面积未知按满帧处理）。采集后端会先过滤
    /// 「没有新帧」的超时拍，再做 320×180 下采样 + 回读比较——只看「有没有新合成帧」不够，
    /// WGC 在静止桌面上仍按刷新节奏产帧。
    fn capture_gpu_frame(&self, display_id: u32) -> RemoteResult<RawFrame> {
        // 编码器工厂已明确只能 CPU 输入（非 Intel 采集设备 / GPU 输入创建失败）：
        // 再交 GPU 纹理会命中 `!self.gpu`。直接走 CPU 采集，别把进程级 GPU 关掉
        // （那会连 WGC 的 CPU 回读一起废掉）。
        if !encode_gpu_input_available() {
            return self.capture(display_id);
        }
        match self.capture_gpu_frame_inner(display_id) {
            Ok(frame) => Ok(frame),
            // 显示器关屏/断开是可恢复的显示链路问题，不是 GPU 路径故障：绝不禁用
            // GPU，有上一帧就冻结返回，显示器回来后由采集源重建自动恢复出帧。
            Err(SourceError::DisplayLost(msg)) => self.frozen_or_error(display_id, msg),
            Err(SourceError::Other(msg)) => {
                // GUI 会话的既有策略：一次真实失败就把进程级 GPU 路径永久关掉，
                // 但本会话继续有画面（回退 CPU 采集）。实例混合采集**不走**这里，
                // 见 `capture_gpu_strict`。
                gpu_context().disable(&msg);
                self.capture(display_id)
            }
        }
    }

    /// 只尝试一次 GPU 纹理采集，**不改**进程级禁用状态、也不自行回退 CPU。
    ///
    /// 实例（`--instance`）的混合采集专用：它会在锁屏/解锁、桌面切换期间反复
    /// 调用，一次失败（例如恰好跨在桌面切换窗口上）不该把整个进程的 GPU 路径
    /// 永久关掉。回退到 GDI `BitBlt` 由调用方决定（见 `remote::win_hybrid`）。
    pub(crate) fn capture_gpu_strict(&self, display_id: u32) -> RemoteResult<RawFrame> {
        match self.capture_gpu_frame_inner(display_id) {
            Ok(frame) => Ok(frame),
            // 与 GUI 路径一致：显示链路中断冻结上一帧（实例的 HybridScreen 收到
            // `Ok` 就不会再回退 BitBlt，避免显示器关屏期间每拍一条失败日志）；
            // 显示器恢复后由重建的采集源继续出帧。
            Err(SourceError::DisplayLost(msg)) => self.frozen_or_error(display_id, msg),
            Err(SourceError::Other(msg)) => Err(RemoteError::Platform(msg)),
        }
    }

    /// GPU 采集的成功路径（不含失败处理）。
    fn capture_gpu_frame_inner(&self, display_id: u32) -> Result<RawFrame, SourceError> {
        let (captured, change) = self.with_source(display_id, |source| {
            source
                .capture_texture_with_change()
                .map_err(|err| map_source_error(err, "GPU 采集"))
        })?;
        // 这次确实走的是 GPU 纹理路径：角标据此显示「采集 GPU」，而不是仅凭「能力可用」。
        self.last_capture_was_gpu.store(true, Ordering::Relaxed);
        let (source_width, source_height) = (captured.width, captured.height);
        gpu_context().set_device(Arc::clone(&captured.device));
        gpu_context().log_enabled_once(&captured.device.adapter.name);
        let (width, height) =
            encode_dimensions(source_width, source_height, 1.0, self.max_encode_width());
        let frame = RawFrame {
            display: display_id,
            width,
            height,
            rgba: Vec::new(),
            gpu: Some(Arc::new(WinGpuFrame {
                texture: captured,
                source_width,
                source_height,
            })),
            changed: change.changed,
            changed_permille: change.changed_permille,
        };
        self.remember_frame(display_id, &frame);
        Ok(frame)
    }
}

/// 重新枚举显示器与硬件采集目标；几何未变时只刷新 `checked_at`。
///
/// 只有几何真的变化（或缓存缺失）时才枚举硬件目标并重开采集源——枚举本身
/// 是这次优化的目标，不该在几何未变时白做。
///
/// **`open_best` 内部无法统计 WGC → DXGI 的回退**（它只返回最终 source），所以
/// 回退次数在这里按「最终后端是不是 DXGI」累计：`open_best` 恒定优先 WGC，
/// 落到 DXGI 就说明 WGC 打开失败过。
impl WinVideoScreen {
    /// 重新校验/重建指定显示器的采集源，并维护重建退避。
    ///
    /// 成功（含几何未变、无需重建）清掉退避；失败推进退避，下次尝试前先等退避到期。
    fn refresh_cached_source(
        &self,
        sources: &mut HashMap<u32, CachedSource>,
        display_id: u32,
    ) -> Result<(), SourceError> {
        match self.try_refresh_cached_source(sources, display_id) {
            Ok(()) => {
                self.clear_reopen_failure(display_id);
                Ok(())
            }
            Err(err) => {
                // 校验/重建失败的旧采集源不能再留在缓存里被后续帧直接使用
                // （否则 `with_source` 会认为缓存还在而绕过退避门禁）。
                if let Some(mut old) = sources.remove(&display_id) {
                    self.harvest_counters(&mut old);
                }
                self.note_reopen_failure(display_id);
                Err(err)
            }
        }
    }

    /// [`Self::refresh_cached_source`] 的实际重建逻辑（不含退避记账）。
    fn try_refresh_cached_source(
        &self,
        sources: &mut HashMap<u32, CachedSource>,
        display_id: u32,
    ) -> Result<(), SourceError> {
        // 廉价校验：缓存源还在、距上次全量枚举未超兜底间隔时，用缓存的 HMONITOR 问一次
        // `GetMonitorInfoW` 即可确认显示器仍在且几何未变（微秒级），避免每次 2 秒校验都调
        // 昂贵的 `xcap::Monitor::all()` + 逐字段几何读取 + `enumerate_monitors()`。句柄失效
        // 或矩形变化则落到下面的完整枚举。
        if let Some(cached) = sources.get_mut(&display_id) {
            if cached.full_checked_at.elapsed() < SOURCE_FULL_RECHECK_INTERVAL {
                if let Some(rect) = capture::monitor_rect(cached.hmonitor) {
                    if cached.hardware_rect == rect {
                        cached.checked_at = Instant::now();
                        return Ok(());
                    }
                }
            }
        }
        let monitors = xcap::Monitor::all()
            .map_err(|err| SourceError::DisplayLost(format!("枚举显示器失败: {err}")))?;
        // 目标显示器必须仍在枚举结果里：找不到就是被关屏/拔掉了。**不能**拿第一台
        // 顶替——多屏时会悄悄串到别的屏幕，单屏时也只会复用一个不存在的目标。
        let Some((index, monitor)) = monitors
            .iter()
            .enumerate()
            .find(|(_, monitor)| monitor.id().ok() == Some(display_id))
        else {
            return Err(SourceError::DisplayLost(format!(
                "显示器 {display_id} 已关闭或断开（当前枚举到 {} 台显示器）",
                monitors.len()
            )));
        };
        let geometry = Geometry {
            left: monitor
                .x()
                .map_err(|err| SourceError::DisplayLost(format!("读取显示器 X 失败: {err}")))?,
            top: monitor
                .y()
                .map_err(|err| SourceError::DisplayLost(format!("读取显示器 Y 失败: {err}")))?,
            width: monitor
                .width()
                .map_err(|err| SourceError::DisplayLost(format!("读取显示器宽度失败: {err}")))?,
            height: monitor
                .height()
                .map_err(|err| SourceError::DisplayLost(format!("读取显示器高度失败: {err}")))?,
        };

        let hardware = capture::enumerate_monitors()
            .map_err(|err| SourceError::DisplayLost(format!("枚举硬件显示器失败: {err}")))?;
        // 缓存几何未变：采集源继续可用，只把有效期往后推（同时刷新 HMONITOR 与全量校验
        // 水位，重插后句柄更换也能立刻跟上）。
        if let Some(cached) = sources.get_mut(&display_id) {
            if cached.geometry == geometry {
                cached.checked_at = Instant::now();
                cached.full_checked_at = Instant::now();
                if let Some(target) = hardware.iter().find(|candidate| {
                    candidate.left == geometry.left
                        && candidate.top == geometry.top
                        && candidate.width == geometry.width
                        && candidate.height == geometry.height
                }) {
                    cached.hmonitor = target.hmonitor.0 as isize;
                    cached.hardware_rect = (target.left, target.top, target.width, target.height);
                }
                return Ok(());
            }
        }

        // 两个枚举都来自 EnumDisplayMonitors，顺序一致；几何匹配优先，
        // 顺序索引兜底（DPI 感知模式不同可能让坐标取整略有差异）。
        let target = hardware
            .iter()
            .find(|candidate| {
                candidate.left == geometry.left
                    && candidate.top == geometry.top
                    && candidate.width == geometry.width
                    && candidate.height == geometry.height
            })
            .or_else(|| hardware.get(index))
            .ok_or_else(|| {
                SourceError::DisplayLost(format!("未找到与显示器 {display_id} 匹配的硬件采集目标"))
            })?;

        // 旧采集源在被替换前把剩余的「无新帧」增量汇出去，否则重建会把它吞掉。
        if let Some(mut old) = sources.remove(&display_id) {
            self.harvest_counters(&mut old);
        }
        let source = capture::open_best(target)
            .map_err(|err| SourceError::DisplayLost(format!("打开硬件采集源失败: {err}")))?;
        // `open_best` 恒定先试 WGC：最终是 DXGI 就说明这一轮发生了 WGC → DXGI 回退。
        if source.backend() == capture::CaptureBackend::Dxgi {
            self.open_fallbacks.fetch_add(1, Ordering::Relaxed);
        }
        self.record_source_identity(source.as_ref());
        debug!(display_id, backend = %source.backend(), "硬件采集源已打开");
        sources.insert(
            display_id,
            CachedSource {
                source,
                geometry,
                checked_at: Instant::now(),
                full_checked_at: Instant::now(),
                hmonitor: target.hmonitor.0 as isize,
                hardware_rect: (target.left, target.top, target.width, target.height),
                reported_no_new_frame: 0,
            },
        );
        Ok(())
    }
}

/// 把引擎给的编码宽度上限钳到 `[MAX_ENCODE_WIDTH, NATIVE_MAX_ENCODE_WIDTH]` 并对齐偶数。
///
/// 引擎目前只会传 1920 / 3840，这里仍做钳制：平台侧是**防御边界**。越界值（未来引擎
/// 传 8K、或某个调用方直接调 trait 方法）不该让采集层产出远超编码能力的纹理；
/// 下界 1920 则保证「传 0 / 垃圾值」不会把画面缩成 2 像素。两个边界都是偶数，`& !1`
/// 只影响中间值（保持 NV12 的 4:2:0 偶数约束）。
fn clamp_encode_width(width: u32) -> u32 {
    width.clamp(MAX_ENCODE_WIDTH, NATIVE_MAX_ENCODE_WIDTH) & !1
}

impl Default for WinVideoScreen {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenSource for WinVideoScreen {
    fn displays(&self) -> Vec<DisplayInfo> {
        // 与输入注入共用 xcap 的编号体系，见类型文档。
        XcapScreen.displays()
    }

    fn capture(&self, display_id: u32) -> RemoteResult<RawFrame> {
        // CPU 采集（含 GPU 失败后的兜底）：本帧没有零拷贝，角标不能报「采集 GPU」。
        self.last_capture_was_gpu.store(false, Ordering::Relaxed);
        match self.capture_hardware(display_id) {
            Ok(frame) => Ok(frame),
            Err(err) => {
                self.xcap_fallbacks.fetch_add(1, Ordering::Relaxed);
                self.set_identity("xcap".to_owned(), String::new());
                warn!(display_id, error = %err, "硬件采集不可用，回退 xcap");
                XcapScreen.capture(display_id)
            }
        }
    }

    /// 被控端遥测用的采集口径（后端、适配器、GPU 零拷贝状态与三个累计计数）。
    ///
    /// 后端取自**最近一次采集的显示器**当前缓存着的采集源（WGC / DXGI），缓存里
    /// 没有采集源但发生过 xcap 回退时如实报 `xcap`；适配器取该采集源的 D3D11 设备。
    /// `gpu_capture` 与 `gpu_disabled` 同源（`disabled` 是单向开关），禁用原因只在
    /// 第一次禁用时记录。
    fn capture_info(&self) -> CaptureInfo {
        let (backend, adapter) = self.identity();
        let context = gpu_context();
        CaptureInfo {
            backend,
            adapter,
            // 「最近这一帧真的走了 GPU 纹理」而不是「GPU 能力可用」：VP9 会话走 CPU 回读，
            // 此时后者会谎报 GPU（见 `last_capture_was_gpu` 的文档）。
            gpu_capture: self.last_capture_was_gpu.load(Ordering::Relaxed)
                && !context.is_disabled(),
            gpu_disabled: context.is_disabled(),
            gpu_disabled_reason: context.disable_reason().unwrap_or_default(),
            fallbacks: self.xcap_fallbacks.load(Ordering::Relaxed),
            no_new_frame: self.no_new_frame.load(Ordering::Relaxed),
            open_fallbacks: self.open_fallbacks.load(Ordering::Relaxed),
        }
    }

    /// 引擎在会话开始、codec 协商完成后设定本会话的编码宽度上限。
    ///
    /// 采集源据此把源帧一步缩到目标尺寸：默认 1920（4K 源缩 1080p），原生分辨率
    /// 硬件 H.264 时 3840（4K 源保持原尺寸 → NVENC 纹理直通有机会命中）。
    fn set_max_encode_width(&self, width: u32) {
        self.max_encode_width
            .store(clamp_encode_width(width), Ordering::Relaxed);
    }

    /// 远端光标形状（Windows GUI 会话）。
    ///
    /// 采集帧本身**不含光标**（WGC 光标捕获已关闭，避免双光标），故形状单独采样：
    /// `GetCursorInfo` 是常数时间调用，每拍采一次即可。读不到时返回 `None`。
    fn cursor_shape(&self) -> Option<CursorShape> {
        super::win_cursor::shape()
    }

    /// 会话结束：丢弃所有已打开的 WGC/DXGI 采集源。
    ///
    /// `sources` 是跨会话缓存的长生命周期字段；不在这里清掉的话，`GraphicsCaptureSession`
    /// 会随 `WinVideoScreen` 一直存活，会话关闭后 Windows 11 的捕获边框（「正在采集」）
    /// 不会消失。下次采集由 `with_source` 按需重开。
    fn release_capture(&self) {
        self.reset_capture_sources();
    }

    fn supports_gpu_capture(&self) -> bool {
        // 新会话：编码器还没创建，先乐观地认为它能接 GPU 纹理。若工厂随后发现
        // 只能 CPU 输入，会把 hint 置 false，采集侧下一帧立刻改交 CPU 帧。
        gpu_context().set_encode_gpu_ok(true);
        // 环境变量在 `gpu_context()` 初始化时已折算进 `disabled`。
        !gpu_context().is_disabled()
    }

    /// 会话中途能否升级到 GPU 采集（引擎逐拍轮询）。
    ///
    /// GUI 路径在会话开始时 `supports_gpu_capture` 已经乐观地打开了 GPU 采集，所以
    /// 这里通常只是重复回答；真正用得到它的是实例混合采集（它另有一层桌面/会话
    /// 锁存，见 `remote::win_hybrid`）。**绝不能**调 `supports_gpu_capture`——那会
    /// 逐拍重置 `encode_gpu_ok`，把编码任务的「只能 CPU 输入」结论冲掉。
    fn gpu_capture_ready(&self) -> bool {
        self.gpu_path_available() && encode_gpu_input_available()
    }

    fn capture_gpu(&self, display_id: u32) -> RemoteResult<RawFrame> {
        self.capture_gpu_frame(display_id)
    }

    fn supports_patches(&self) -> bool {
        // 补丁模式建立在 WGC/DXGI 的 GPU 纹理与变化网格上；GPU 路径被禁用（环境变量或
        // 一次真实的采集/编码失败）时它也不可用。
        !gpu_context().is_disabled()
    }

    /// 采集一帧并产出**脏矩形补丁**（编码尺寸坐标系，紧包 NV12）。
    ///
    /// 只有 H.264 且画面活跃度低时引擎才会调用。返回 `Ok(None)` 表示「本拍不适合补丁」：
    /// 采集失败、变化网格缺失（首帧/检测器不可用/超时复用了上一帧）、或矩形数/面积超限。
    /// **不在这里禁用 GPU 路径**——补丁提取只是优化，失败应当退回全帧视频，而不是把整个
    /// 硬件链路永久关掉。
    fn capture_patches(
        &self,
        display_id: u32,
        scale: f32,
        max_width: u32,
    ) -> RemoteResult<Option<CapturedPatches>> {
        let collected = self.with_source(display_id, |source| {
            source
                .capture_texture_with_dirty()
                .map_err(|err| map_source_error(err, "GPU 补丁采集"))
        });
        let (captured, report, grid) = match collected {
            Ok(result) => result,
            Err(err) => {
                // GUI 日志层会丢 tracing 字段，原因全部内联。
                debug!("脏矩形补丁采集失败，回退全帧：{err}");
                return Ok(None);
            }
        };
        // 补丁模式只在 GPU 纹理路径上启用，成功取到纹理就是一次真正的 GPU 采集。
        self.last_capture_was_gpu.store(true, Ordering::Relaxed);
        // 用**实际纹理尺寸**算目标编码尺寸：会话中途改分辨率也不会沿用陈旧尺寸。
        //
        // **必须与视频路径同一套双重换算**：`capture_gpu_frame` 先按 `max_width` 把源封顶
        // （`encode_dimensions(.., 1.0, ..)`），引擎随后再施加 `rates.scale`。若这里直接用
        // 原始纹理 × scale，4K + 非 1.0 缩放会得到 1920×1080，而视频路径得到 960×540 ——
        // 补丁尺寸就与控制端合成帧对不上（见 `controlled.rs` 的同名换算）。
        let (cap_width, cap_height) =
            encode_dimensions(captured.width, captured.height, 1.0, max_width);
        let (width, height) = encode_dimensions(cap_width, cap_height, scale, max_width);
        let Some(grid) = grid else {
            // 两种「没有网格」必须分开：
            // - `changed == false`：采集后端超时后复用了上一帧（DXGI 静止桌面很常见）。
            //   这不是检测器不可用，只是本拍没有新帧——给一个空补丁当保活，别把引擎
            //   踢回全帧模式。
            // - `changed == true`：首帧或检测器不可用，无法判断脏区，只能回退全帧。
            if !report.changed {
                return Ok(Some(CapturedPatches {
                    display: display_id,
                    width,
                    height,
                    changed_permille: 0,
                    rects: Vec::new(),
                }));
            }
            debug!("脏矩形补丁不可用（变化网格缺失），回退全帧");
            return Ok(None);
        };
        gpu_context().set_device(Arc::clone(&captured.device));
        gpu_context().log_enabled_once(&captured.device.adapter.name);
        let patches = match capture::extract_patches(
            &captured,
            &grid,
            width,
            height,
            &capture::PatchParams::default(),
        ) {
            Ok(Some(patches)) => patches,
            Ok(None) => {
                debug!("脏矩形补丁不适用（矩形数/面积超限或图集过高），回退全帧");
                return Ok(None);
            }
            Err(err) => {
                debug!("脏矩形补丁提取失败，回退全帧：{err}");
                return Ok(None);
            }
        };
        let rects = patches
            .into_iter()
            .map(|patch| ScreenPatch {
                x: patch.x,
                y: patch.y,
                width: patch.width,
                height: patch.height,
                nv12: patch.nv12,
            })
            .collect();
        Ok(Some(CapturedPatches {
            display: display_id,
            width,
            height,
            changed_permille: report.changed_permille,
            rects,
        }))
    }
}

// 编译期断言：引擎要求 `Arc<dyn ScreenSource>`，它隐含 `Send + Sync + 'static`。
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<WinVideoScreen>();
};

/// 构造硬件优先的 GUI 采集源。
#[must_use]
pub fn screen() -> WinVideoScreen {
    WinVideoScreen::new()
}

/// 把从 `started` 到现在的耗时取整为毫秒（饱和到 `u32::MAX`）。
fn elapsed_ms(started: Instant) -> u32 {
    u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX)
}

/// 进程级 NVENC API 只加载一次；`Box::leak` 让它活到进程结束，从而能给出
/// `&'static NvencApi`（编码器实例只借用函数表，不借用每次新建的设备）。
static NVENC_API: OnceLock<Option<SharedNvencApi>> = OnceLock::new();

/// 取（或首次加载）NVENC 函数表；没有 NVIDIA 驱动时返回 `None`。
fn nvenc_api() -> Option<SharedNvencApi> {
    *NVENC_API.get_or_init(|| match NvencApi::load() {
        Ok(api) => {
            info!(driver_api = ?api.driver_api_version(), "NVENC API 已加载");
            Some(SharedNvencApi(Box::leak(Box::new(api))))
        }
        Err(err) => {
            info!(error = %err, "NVENC 不可用，尝试 Intel/AMD 硬件 MFT");
            None
        }
    })
}

/// 进程级 NVENC 函数表的共享包装。
///
/// `NvencApi` 内部的函数表结构含驱动使用的裸指针，因此没有自动实现
/// `Sync`；但它创建后只读，具体会话状态都在每次 `create` 新建的
/// [`NvencEncoder`] 里，NVENC 本来就支持多线程各自持有会话。
#[derive(Debug, Clone, Copy)]
struct SharedNvencApi(&'static NvencApi);

// SAFETY: `SharedNvencApi` 只暴露 `&'static NvencApi` 的只读访问；函数表
// 在进程生命周期内不变，且每次编码会话都是独立的，不存在跨线程共享的可变
// 状态。NVENC 驱动接口本身允许多个线程同时持有各自的编码会话。
unsafe impl Send for SharedNvencApi {}
// SAFETY: 同上——只读函数表可以被多个线程同时读取。
unsafe impl Sync for SharedNvencApi {}

/// 一种硬件编码后端（编码标准由 [`HardwareEncoderFactory::codec`] 决定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    /// NVIDIA NVENC（4:2:0，输入可以复用 NVIDIA 采集设备）。
    Nvenc,
    /// Media Foundation 硬件编码 MFT（Intel QSV / AMD VCE 等）。
    Mft,
}

/// 按**采集适配器**决定候选编码后端（按优先级排列）。
///
/// # 为什么不能无条件优先 NVENC
///
/// 混合显卡（Intel 核显负责输出 + NVIDIA 独显）下，采集设备是显示器所接的
/// **Intel** 那块，而 NVENC 会话必须在 NVIDIA 设备上开。跨设备只能回读，
/// 恰好放弃了 Intel QSV「采集纹理 → VideoProcessor → MFT」同一设备的零拷贝
/// 路径。所以采集设备是 Intel/AMD 时先试 MFT；NVIDIA 采集设备、或纯 CPU
/// 路径（`None`，例如 xcap 回退）才先试 NVENC。
///
/// 返回值是**候选序列**而不是单一结论：`create()` 依次尝试，首选失败还能
/// 落到另一个后端，不至于把已经协商好的 H.264 会话直接打断。NVENC 可用但
/// 采集在 Intel、且 MFT 探测为假时，序列里仍有 NVENC（跨设备回读，画面正常）。
fn choose_backend(capture_vendor: Option<u32>, nvenc: bool, mft: bool) -> Vec<Backend> {
    let mut order = Vec::with_capacity(2);
    // Intel/AMD 采集设备：MFT 有机会复用采集设备（Intel 零拷贝，AMD 走 CPU 输入）。
    let prefer_mft = matches!(
        capture_vendor,
        Some(d3d11::VENDOR_INTEL | d3d11::VENDOR_AMD)
    );
    if prefer_mft && mft {
        order.push(Backend::Mft);
    }
    if nvenc {
        order.push(Backend::Nvenc);
    }
    if mft && !prefer_mft {
        order.push(Backend::Mft);
    }
    order
}

/// 进程级 MFT 编码器可用性（**懒探测**，按编码标准各缓存一份）。
///
/// `MfVideoEncoder::new_codec` 要枚举硬件 MFT、初始化 COM/Media Foundation，启动成本
/// 明显高于加载 NVENC 函数表。只有真正可能用到它——NVENC 不可用，或采集设备是
/// Intel/AMD——时才付这笔钱。探测结果在进程内缓存，失败不重试。
static MFT_AVAILABLE_H264: OnceLock<bool> = OnceLock::new();
static MFT_AVAILABLE_H265: OnceLock<bool> = OnceLock::new();

/// 取（或首次探测）某个编码标准的硬件编码 MFT 是否可用。
fn mft_available(codec: CodecKind) -> bool {
    let slot = match codec {
        CodecKind::H264 => &MFT_AVAILABLE_H264,
        CodecKind::H265 => &MFT_AVAILABLE_H265,
    };
    *slot.get_or_init(|| {
        let available = MftEncoderFactory { codec, pool: None }.probe();
        if available {
            info!("Intel/AMD 硬件 MFT {} 编码可用", codec.label());
        }
        available
    })
}

/// 进程启动时探测一次 NVENC：驱动 DLL 可加载 **且** 存在非软件 NVIDIA 适配器。
///
/// H.264 的能力由「驱动 + NVIDIA 适配器存在」代表；H.265 还要求实际创建一次 HEVC
/// 会话（见 [`nvenc_hevc_supported`]）。
fn nvenc_supported() -> Option<SharedNvencApi> {
    let api = nvenc_api()?;
    match d3d11::adapters() {
        Ok(adapters) if adapters.iter().any(d3d11::AdapterInfo::is_nvidia) => Some(api),
        Ok(_) => {
            info!("没有可用的 NVIDIA 适配器，NVENC 不参与 H.264 编码");
            None
        }
        Err(err) => {
            info!("枚举 DXGI 适配器失败，NVENC 不参与 H.264 编码：{err}");
            None
        }
    }
}

/// 进程级 HEVC 编码能力探测结果（一次，失败不重试）。
static NVENC_HEVC_PROBED: OnceLock<bool> = OnceLock::new();

/// 探测 NVENC 是否支持 HEVC 编码；返回函数表表示可用。
///
/// **只查驱动能力，不建编码器实例**：探测在进程启动时跑，一次「能不能用」的查询不值得
/// 为它真建一个 1280×720 的 HEVC 编码会话（`NvencEncoder::new` 会分配输入/输出缓冲并
/// 配置驱动侧编码器状态）。能力查询（`nvEncGetEncodeCaps`）按驱动签名要求一个**编码会话
/// 句柄**，所以这里只 `open_session` + `supports_codec`，不创建编码器。
///
/// 代价：极老 GPU 可能报告 HEVC caps 却在实际初始化时被驱动拒绝。那种情况下真正建编码器
/// 会失败，由引擎既有的运行时回退（`H.265 → H.264 → VP9`，见 `controlled.rs` 的
/// `EncodeFallback`）兜底，不会把会话打断。探测在专用线程上执行（D3D11/NVENC 初始化不占
/// 调用线程），失败**关闭**（不声明 H.265，数据面照旧 H.264）。
fn nvenc_hevc_supported() -> Option<SharedNvencApi> {
    let api = nvenc_api()?;
    match d3d11::adapters() {
        Ok(adapters) if adapters.iter().any(d3d11::AdapterInfo::is_nvidia) => {}
        Ok(_) => {
            info!("没有可用的 NVIDIA 适配器，NVENC 不参与 H.265 编码");
            return None;
        }
        Err(err) => {
            info!("枚举 DXGI 适配器失败，NVENC 不参与 H.265 编码：{err}");
            return None;
        }
    }
    let supported = *NVENC_HEVC_PROBED.get_or_init(|| {
        // 把整个 `SharedNvencApi` 绑成一个局部值再 move 进闭包：Rust 2021 的字段级捕获
        // 会只捕获 `api.0`（一个 `&NvencApi`），而 `&NvencApi: Send` 要求 `NvencApi: Sync`
        // （它含裸指针，不是）。整体捕获则用 `unsafe impl Send for SharedNvencApi`。
        let shared = api;
        let probe = std::thread::Builder::new()
            .name("nvenc-hevc-probe".to_owned())
            .spawn(move || -> bool {
                let api: SharedNvencApi = shared;
                let Ok(device) = d3d11::create_nvidia() else {
                    return false;
                };
                // 能力查询需要一个编码会话句柄，但不创建编码器、不分配码流缓冲。
                match api.0.open_session(&device) {
                    Ok(session) => api.0.supports_codec(&session, CodecKind::H265),
                    Err(err) => {
                        info!("NVENC HEVC 能力查询失败，不声明 H.265：{err}");
                        false
                    }
                }
            })
            .ok();
        match probe.map(std::thread::JoinHandle::join) {
            Some(Ok(ok)) => ok,
            Some(Err(_)) => {
                info!("NVENC HEVC 探测线程 panic，不声明 H.265");
                false
            }
            None => false,
        }
    });
    supported.then_some(api)
}

/// 进程级 NVENC HEVC 4:4:4 编码能力（一次，失败不重试）。
static NVENC_HEVC_444_PROBED: OnceLock<bool> = OnceLock::new();

/// 探测 NVENC 是否支持 HEVC 4:4:4 编码（`supports_444`：能力位 + RExT profile）。
///
/// 与 [`nvenc_hevc_supported`] 同样只开会话查能力、不创建编码器实例；探测在专用线程上跑。
fn nvenc_hevc_444_supported(api: Option<SharedNvencApi>) -> bool {
    let Some(api) = api else {
        return false;
    };
    *NVENC_HEVC_444_PROBED.get_or_init(|| {
        let shared = api;
        let probe = std::thread::Builder::new()
            .name("nvenc-hevc444-probe".to_owned())
            .spawn(move || -> bool {
                let api: SharedNvencApi = shared;
                let Ok(device) = d3d11::create_nvidia() else {
                    return false;
                };
                match api.0.open_session(&device) {
                    Ok(session) => api.0.supports_444(&session, CodecKind::H265),
                    Err(err) => {
                        info!("NVENC HEVC 4:4:4 能力查询失败，不声明 HEVC 4:4:4：{err}");
                        false
                    }
                }
            })
            .ok();
        let ok = match probe.map(std::thread::JoinHandle::join) {
            Some(Ok(ok)) => ok,
            Some(Err(_)) => {
                info!("NVENC HEVC 4:4:4 探测线程 panic，不声明 HEVC 4:4:4");
                false
            }
            None => false,
        };
        info!("NVENC HEVC 4:4:4 编码能力探测结果：{ok}");
        ok
    })
}

/// 统一的硬件编码器工厂：在 NVENC 与 MFT 之间按采集设备选路。
///
/// 取代原先「只要 NVENC 可用就无条件选 NVENC、否则才探测 MFT」的二选一，
/// 让混合显卡能落到与采集设备同设备的编码器。`api` 为 `None` 表示本进程
/// **没有可用于该标准的 NVENC**（此时只有 MFT 可作为后端）；`codec` 决定
/// 编码标准（H.264 / H.265），两种标准各有一个工厂。
#[derive(Debug)]
pub struct HardwareEncoderFactory {
    /// 进程级 NVENC 函数表（仅当该标准的 HEVC/H.264 探测通过时才有）。
    api: Option<SharedNvencApi>,
    /// 本工厂产出的编码标准。
    codec: CodecKind,
    /// 进程级 **MFT 编码器**单槽复用池（见 [`super::encoder_reuse`]）。
    ///
    /// **为什么只池化 MFT、不池化 NVENC**：Intel MFT 每实例化/销毁一次，驱动就永久留下
    /// 约 15 MB working set（实测，见 `encoder_reuse` 的模块文档），而 NVENC 多轮建/销
    /// 不累积；且 NVENC 适配器带会话级单向开关（纹理直通/缩放器失败锁存），把上一场的
    /// 失败状态带进下一场是**行为回归**，为省不存在的内存付这个代价不值得。
    ///
    /// 池挂在工厂上而不是全局 `static`：工厂由 `RemoteManagerConfig` 跨会话持有，生命周期
    /// 天然正确，单测也不会互相串扰。
    mft_pool: Arc<Mutex<EncoderPool>>,
}

impl HardwareEncoderFactory {
    /// 建一个硬件编码器工厂（每个编码标准一个）。
    fn new(api: Option<SharedNvencApi>, codec: CodecKind) -> Self {
        Self {
            api,
            codec,
            mft_pool: Arc::new(Mutex::new(EncoderPool::new())),
        }
    }

    /// 按指定后端创建编码器适配器。
    fn create_backend(
        &self,
        backend: Backend,
        capture: Option<&Arc<d3d11::D3d11>>,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        match backend {
            Backend::Nvenc => {
                self.create_nvenc(capture, width, height, target_bitrate_kbps, max_fps, false)
            }
            // MFT 走进程级复用池（Intel 每实例约 15 MB 驱动侧泄漏，见 `encoder_reuse`）。
            Backend::Mft => MftEncoderFactory {
                codec: self.codec,
                pool: Some(Arc::clone(&self.mft_pool)),
            }
            .create(width, height, target_bitrate_kbps, max_fps),
        }
    }

    /// 创建 NVENC 编码器适配器；`four_four_four` 时用 4:4:4 profile（仅 HEVC 协商）。
    fn create_nvenc(
        &self,
        capture: Option<&Arc<d3d11::D3d11>>,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
        four_four_four: bool,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        let api = self
            .api
            .ok_or_else(|| RemoteError::Encode("NVENC 不可用".to_owned()))?;
        if four_four_four && !nvenc_hevc_444_supported(Some(api)) {
            return Err(RemoteError::Encode(
                "NVENC 不支持 HEVC 4:4:4 编码".to_owned(),
            ));
        }
        // 采集设备是 NVIDIA 时**直接复用它**：回读变成设备内 CopyResource，
        // 也避免了第二块设备的显存/上下文开销。其它情况（Intel/AMD 采集、
        // 纯 CPU 路径）才新建一块 NVIDIA 设备，由回读器做跨适配器复制。
        let device = match capture {
            Some(device) if device.adapter.is_nvidia() => Arc::clone(device),
            _ => Arc::new(d3d11::create_nvidia().map_err(|err| {
                RemoteError::Encode(format!("创建 NVIDIA D3D11 设备失败: {err}"))
            })?),
        };
        let config = EncoderConfig::new(width, height, u32::from(max_fps), target_bitrate_kbps)
            .map_err(|err| {
                RemoteError::Encode(format!("{} 编码参数非法: {err}", self.codec.label()))
            })?
            // 回读出来的是 BGRA，而 `NV_ENC_BUFFER_FORMAT_ARGB` 在内存里
            // 就是 BGRA 字节序：直接上传，省掉一次整帧通道交换。
            .with_input_format(InputFormat::Bgra)
            .with_codec(self.codec)
            .with_four_four_four(four_four_four);
        let encoder = NvencEncoder::new(api.0, device, config).map_err(|err| {
            RemoteError::Encode(format!(
                "NVENC {} 编码器创建失败: {err}",
                self.codec.label()
            ))
        })?;
        Ok(Box::new(NvencAdapter {
            encoder,
            readback: BgraReadback::new(),
            scaler: None,
            scaler_unavailable: false,
            zero_copy_disabled: false,
            zero_copy_logged: false,
            deferred_queue: VecDeque::new(),
            collect_failures: 0,
        }))
    }
}

impl VideoEncoderFactory for HardwareEncoderFactory {
    fn codec(&self) -> CodecId {
        match self.codec {
            CodecKind::H264 => CodecId::H264,
            CodecKind::H265 => CodecId::H265,
        }
    }

    fn create(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        // 创建编码器时首帧采集通常已经发生，`device()` 就是「显示器所接的适配器」。
        let capture = if gpu_context().is_disabled() {
            None
        } else {
            gpu_context().device()
        };
        let capture_vendor = capture.as_ref().map(|device| device.adapter.vendor_id);
        let nvenc = self.api.is_some();
        // 懒探测：只有 NVENC 不可用、或采集在 Intel/AMD 时 MFT 才可能入选。
        let mft_needed = !nvenc
            || matches!(
                capture_vendor,
                Some(d3d11::VENDOR_INTEL | d3d11::VENDOR_AMD)
            );
        let mft = mft_needed && mft_available(self.codec);
        let codec_label = self.codec.label();
        let mut last_error = None;
        for backend in choose_backend(capture_vendor, nvenc, mft) {
            match self.create_backend(
                backend,
                capture.as_ref(),
                width,
                height,
                target_bitrate_kbps,
                max_fps,
            ) {
                Ok(encoder) => {
                    // GUI 日志层会丢 tracing 字段，原因全部内联。
                    info!(
                        "{codec_label} 硬件编码后端已选定 backend={backend:?} 采集厂商={capture_vendor:?} 尺寸={width}x{height}"
                    );
                    return Ok(encoder);
                }
                Err(err) => {
                    info!("{codec_label} 编码后端 {backend:?} 创建失败，尝试下一个：{err}");
                    last_error = Some(err);
                }
            }
        }
        // 候选里不含 MFT（懒探测未触发）时最后兜底一次：NVENC 创建失败不该
        // 直接打断已经协商好的会话。
        if !mft && mft_available(self.codec) {
            match self.create_backend(
                Backend::Mft,
                capture.as_ref(),
                width,
                height,
                target_bitrate_kbps,
                max_fps,
            ) {
                Ok(encoder) => {
                    info!("{codec_label} 编码后端回退到 MFT（采集厂商={capture_vendor:?}）");
                    return Ok(encoder);
                }
                Err(err) => last_error = Some(err),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            RemoteError::Encode(format!("没有可用的 {codec_label} 硬件编码后端"))
        }))
    }

    fn supports_h265_444(&self) -> bool {
        self.codec == CodecKind::H265 && nvenc_hevc_444_supported(self.api)
    }

    fn create_h265_444(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        if self.codec != CodecKind::H265 {
            return Err(RemoteError::Encode(
                "只有 H.265 编码器工厂才能创建 HEVC 4:4:4 编码器".to_owned(),
            ));
        }
        let capture = if gpu_context().is_disabled() {
            None
        } else {
            gpu_context().device()
        };
        self.create_nvenc(
            capture.as_ref(),
            width,
            height,
            target_bitrate_kbps,
            max_fps,
            true,
        )
    }
}

/// 探测本机 HEVC 解码器能否解码 4:4:4（内置 4:4:4 小码流实测）。
fn probe_hevc_444() -> bool {
    let probe = std::thread::Builder::new()
        .name("mft-444-probe".to_owned())
        .spawn(rust_tunnel_win_video::decode::probe_hevc_444_decode)
        .ok();
    let ok = match probe.map(std::thread::JoinHandle::join) {
        Some(Ok(ok)) => ok,
        Some(Err(_)) => {
            info!("HEVC 4:4:4 解码探测线程 panic，控制器不声明 HEVC 4:4:4");
            false
        }
        None => false,
    };
    info!("HEVC 4:4:4 解码能力探测结果：{ok}");
    ok
}

/// 是否可以用**同尺寸**零拷贝直通（把采集纹理直接交给 NVENC，`nvEncRegisterResource`）。
///
/// 三个条件缺一不可：
/// - **同设备**：注册给 NVENC 的资源必须与编码会话在同一块 D3D11 设备上；跨设备
///   注册会被驱动直接拒绝（混合显卡下采集常常落在 Intel 核显）。
/// - **尺寸相等**：NVENC 的 `inputWidth/Height` 只做左上角裁剪、**不缩放**。尺寸
///   不等时先走 [`TextureScaler`] 在 GPU 上缩到编码尺寸再直通（`NvencAdapter::
///   encode_frame` 的另一条分支）；本函数只判断「无需缩放」的同尺寸直通。
/// - **本会话未禁用直通**：注册/映射失败过一次就永久回退（单向开关），避免每帧
///   重试一次注定失败的驱动调用。
fn can_use_direct_texture(
    same_device: bool,
    source: (u32, u32),
    encode: (u32, u32),
    disabled: bool,
) -> bool {
    same_device && source == encode && !disabled
}

/// deferred 收集连续失败的容忍上限（超时/暂未就绪也会以错误形式从引擎返回）。
///
/// 达上限才把 `Err` 抛给被控端触发「丢弃编码器、下一帧重建」——偶发一次收集超时时帧仍
/// 留在引擎队列里，按 `Pending` 保留、稍后再取，不丢已编码帧。
const MAX_DEFERRED_COLLECT_FAILURES: u32 = 3;

/// 复用缩放输出环 slot 前，等待它上一帧被引擎收出的上限（超时则本帧回退回读上传）。
///
/// 正常 deferred 循环里下游每帧都会 collect，旧帧早已出队，这一步是零等待；只有积压/
/// 跳帧导致同 slot 旧条目仍在队列时才需要等最早的那帧编码完成（1080p NVENC 约几 ms）。
const SCALED_SLOT_REUSE_TIMEOUT: Duration = Duration::from_millis(500);

/// 引擎「同一纹理仍在飞」错误的特征子串（见 `NvencEncoder::submit_texture_async`）。
///
/// 这种失败只表示**本帧**不能直通（例如冻结帧把同一张纹理又提交了一次），不关闭直通；
/// 其它直通失败沿用同步路径的既有语义（本会话单向关闭直通、回退回读）。
const NVENC_TEXTURE_IN_FLIGHT_MARK: &str = "仍被在飞异步帧使用";

/// deferred 流水模式下 [`NvencAdapter::deferred_queue`] 的一项：对应一次已提交、尚未取回的输出。
enum PendingOut {
    /// 走引擎异步队列的帧（`gpu_hold` 在输出取走前持有直通纹理的采集 GPU 帧租约）。
    Async {
        /// 直通纹理的 GPU 帧（保采集纹理池槽位租约）；CPU 上传/回读帧为 `None`。
        ///
        /// 缩放直通提交的是 [`TextureScaler`] 输出环里的纹理（环自身持有纹理到状态
        /// 重建），源采集纹理只在已 `Flush` 的 `Blt` 里被立即上下文读取，不需要跨帧持有。
        _gpu_hold: Option<Arc<dyn GpuFrame>>,
        /// 缩放直通占用的 [`TextureScaler`] 输出环 slot（同尺寸直通 / CPU 异步为 `None`）。
        ///
        /// 同一个 slot 的旧条目还留在队列里（引擎未 collect、纹理仍映射在飞）时绝不能再
        /// `Blt` 覆盖它：适配器用 [`NvencAdapter::ensure_slot_reusable`] 先把它收成 `Ready`。
        scaled_slot: Option<u8>,
    },
    /// 同步编码已经产出的输出（引擎同步回退 / `deferred_submit` 里为保序收下的旧异步帧）：
    /// 立即可取。
    Ready(EncodedVideo),
}

/// `NvencAdapter` 的 remote 适配器。
///
/// **三条输入路径**：
/// - 采集纹理与编码器同设备且**尺寸相等**时，纹理直接注册给 NVENC（异步直通，多帧在飞）；
/// - 同设备但**尺寸不等**（4K 采集 → 1920 编码）时，先用 [`TextureScaler`] 的
///   VideoProcessor 在 GPU 上缩到编码尺寸，再走同一条纹理直通（零拷贝）。缩放器按
///   [`OUTPUT_RING`]（3）张输出纹理成环、按 slot 轮转，每帧缩到不同纹理后**异步**
///   提交，多帧在飞互相不覆盖；复用某个 slot 前先确保它的上一帧已被 collect；
/// - 跨设备（混合显卡）、缩放器不可用、或直通已在本会话失败过时，回读 BGRA，
///   必要时做 CPU 盒式下采样，再走 `UpdateSubresource` 上传。
///
/// 直通/缩放失败只关掉直通本身，**不关 GPU 采集**：回读路径仍然可用，当帧照常编码。
struct NvencAdapter {
    /// 硬件编码器（只借用 `'static` 的函数表，设备由编码器持有）。
    encoder: NvencEncoder<'static>,
    /// 可复用的 GPU→CPU 回读器（staging 纹理按尺寸缓存）。
    readback: BgraReadback,
    /// GPU 缩放器（同设备、尺寸不等时用；按需创建一次）。
    scaler: Option<TextureScaler>,
    /// 缩放器构造失败过：本会话不再重试（回读路径照常可用）。
    scaler_unavailable: bool,
    /// 本会话是否已禁用纹理直通（单向；只影响直通，不影响 GPU 采集）。
    zero_copy_disabled: bool,
    /// 是否已打印过「直通已启用」日志（只打一次，便于真机确认走的是零拷贝）。
    zero_copy_logged: bool,
    /// deferred 流水：已提交、尚未被 `deferred_collect` 取走的输出队列（FIFO）。
    ///
    /// 顺序不变量：
    /// - 所有 `Async` 条目按提交顺序与引擎待取队列（在飞 + 已就绪）**一一对应**；
    ///   引擎提交满在飞上限时内部自动把最老在飞帧原地转 `Ready`，条目数不变，映射保持。
    /// - `Ready` 条目是已从引擎收出的输出（同步回退、或 `collect_oldest_into_queue` /
    ///   `ensure_slot_reusable` 为腾 slot 提前收下的旧帧），位于它之前的条目之后。
    /// - `deferred_collect` 只按队首分派：队首 `Ready` 直接弹出，队首 `Async` 才向引擎
    ///   （队首输出）取；因此混合队列仍严格按提交顺序交付。
    deferred_queue: VecDeque<PendingOut>,
    /// `deferred_collect` 连续失败计数（超时/暂未就绪），达上限才上报错误触发重建。
    collect_failures: u32,
}

impl NvencAdapter {
    /// CPU RGBA → 编码器尺寸的 BGRA（校验长度、必要时 CPU 盒式下采样、通道交换）。
    fn prepare_cpu_bgra(
        &self,
        rgba: &[u8],
        src_width: u32,
        src_height: u32,
    ) -> RemoteResult<Vec<u8>> {
        let expected = (src_width as usize)
            .checked_mul(src_height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| RemoteError::Encode("帧尺寸溢出".to_owned()))?;
        if rgba.len() != expected {
            return Err(RemoteError::Encode(format!(
                "RGBA 长度 {} 与源尺寸 {src_width}x{src_height} 不符（应为 {expected}）",
                rgba.len()
            )));
        }
        let (dst_width, dst_height) = self.encoder.size();
        // NVENC 只按 inputWidth/Height 做左上角裁剪，绝不缩放，所以 4K 源必须
        // 在 CPU 上缩到编码尺寸（4K→1080p 命中 2×2 快速路径）。
        //
        // **CPU 输入是 RGBA，而编码器配的是 BGRA**：这里要换一次通道（GPU 回读
        // 路径则天然是 BGRA，不必换）。两条输入路径的格式不能混。
        if (src_width, src_height) == (dst_width, dst_height) {
            Ok(rgba_to_bgra(rgba))
        } else {
            let scaled = scale_rgba_box(rgba, src_width, src_height, dst_width, dst_height)
                .map_err(|err| {
                    let codec = self.encoder.codec();
                    RemoteError::Encode(format!("{} 输入下采样失败: {err}", codec.label()))
                })?;
            Ok(rgba_to_bgra(&scaled))
        }
    }

    /// deferred 模式下提交一帧 BGRA（异步入引擎队列，输出按提交顺序可取）。
    fn submit_bgra_deferred(&mut self, bgra: &[u8], force_keyframe: bool) -> RemoteResult<()> {
        self.encoder
            .submit_bgra_async(bgra, force_keyframe)
            .map_err(|err| RemoteError::Encode(format!("NVENC 异步编码失败: {err}")))?;
        self.deferred_queue.push_back(PendingOut::Async {
            _gpu_hold: None,
            scaled_slot: None,
        });
        Ok(())
    }

    /// 从引擎取出最老一帧输出，并把 [`Self::deferred_queue`] 里**第一个 `Async` 条目**
    /// 原地换成 `Ready`（保持提交顺序，不丢帧）。
    ///
    /// 对应关系：队首 `Ready` 条目都已从引擎收出，因此引擎队首输出一定对应适配器队列里
    /// 第一个 `Async` 条目。取出的同时引擎已释放该帧输入（CPU 槽归还 / 直通纹理解映射
    /// 并归还注册缓存），所以被取出的缩放 slot 随即可安全复用。
    fn collect_oldest_into_queue(&mut self, timeout: Duration) -> RemoteResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let collected = if remaining.is_zero() {
                self.encoder.try_collect()
            } else {
                self.encoder.collect_one(remaining)
            };
            match collected {
                Ok(Some(packet)) => {
                    let Some(position) = self
                        .deferred_queue
                        .iter()
                        .position(|out| matches!(out, PendingOut::Async { .. }))
                    else {
                        return Err(RemoteError::Encode(
                            "NVENC 异步输出与待取队列失配（没有对应的挂起帧）".to_owned(),
                        ));
                    };
                    let video = EncodedVideo {
                        data: packet.data,
                        keyframe: packet.keyframe,
                    };
                    if let Some(entry) = self.deferred_queue.get_mut(position) {
                        *entry = PendingOut::Ready(video);
                    }
                    self.collect_failures = 0;
                    return Ok(());
                }
                Ok(None) => {
                    if self.encoder.in_flight() == 0 {
                        return Err(RemoteError::Encode(
                            "NVENC 异步输出丢失（编码器队列为空但挂起帧未取回）".to_owned(),
                        ));
                    }
                    if Instant::now() >= deadline {
                        return Err(RemoteError::Encode(
                            "等待 NVENC 最老异步输出超时".to_owned(),
                        ));
                    }
                    // 非阻塞入口返回暂未就绪：短暂让出 CPU，避免忙等。
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(err) => {
                    if Instant::now() >= deadline {
                        return Err(RemoteError::Encode(format!("NVENC 异步收集失败: {err}")));
                    }
                }
            }
        }
    }

    /// 确认缩放输出环的 `slot` 可以再次 `Blt`：若队列里仍有占用该 slot 的异步帧
    /// （引擎还在读这张纹理），依次把最老输出收成 `Ready` 直到那条被收出。
    ///
    /// 超时/失败返回 `Err`（**不**覆盖仍在飞的纹理），调用方本帧回退回读上传；
    /// 已提前收下的旧帧仍在队列里按序交付，不丢帧。
    fn ensure_slot_reusable(&mut self, slot: u8, timeout: Duration) -> RemoteResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let still_pending = self.deferred_queue.iter().any(|out| {
                matches!(
                    out,
                    PendingOut::Async {
                        scaled_slot: Some(used),
                        ..
                    } if *used == slot
                )
            });
            if !still_pending {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(RemoteError::Encode(format!(
                    "等待 NVENC 释放缩放输出环 slot {slot} 超时（上一帧仍在飞）"
                )));
            }
            self.collect_oldest_into_queue(remaining).map_err(|err| {
                RemoteError::Encode(format!("释放缩放输出环 slot {slot} 时收集旧帧失败: {err}"))
            })?;
        }
    }

    /// 只打一次「零拷贝已启用」日志（`scaled` 区分 GPU 缩放直通与同尺寸直通）。
    fn log_zero_copy_enabled(
        &mut self,
        scaled: bool,
        source: (u32, u32),
        target: (u32, u32),
        adapter: &str,
    ) {
        if self.zero_copy_logged {
            return;
        }
        self.zero_copy_logged = true;
        if scaled {
            info!("NVENC 纹理直通已启用（GPU 缩放，零拷贝） source={source:?} target={target:?}");
        } else {
            info!(
                "NVENC 纹理直通已启用（零拷贝） adapter={adapter} 尺寸={}x{}",
                source.0, source.1
            );
        }
    }

    /// 取本会话的 GPU 缩放器，首次需要时创建（输出环容量 [`OUTPUT_RING`] = 3）。
    ///
    /// 构造失败（设备不支持 VideoProcessor 等）只把 [`Self::scaler_unavailable`]
    /// 置位，**不**关闭纹理直通、更不关闭 GPU 采集：同尺寸直通与回读兜底都还在。
    fn scaler(&mut self) -> Option<&mut TextureScaler> {
        if self.scaler.is_none() && !self.scaler_unavailable {
            match TextureScaler::new_pooled(Arc::clone(self.encoder.device()), OUTPUT_RING) {
                Ok(scaler) => {
                    // GUI 日志层会丢 tracing 字段，全部内联。
                    info!(
                        "NVENC GPU 缩放器已就绪 adapter={} 输出环={OUTPUT_RING}（4K→编码尺寸异步纹理零拷贝）",
                        self.encoder.device().adapter.name
                    );
                    self.scaler = Some(scaler);
                }
                Err(err) => {
                    self.scaler_unavailable = true;
                    // GPU 缩放不可用只回退回读，不影响采集与同尺寸直通。
                    warn!("NVENC GPU 缩放不可用，4K→编码尺寸回退回读上传：{err}");
                }
            }
        }
        self.scaler.as_mut()
    }

    /// 把采集纹理回读成编码器尺寸的 **BGRA**。
    ///
    /// 同尺寸时直接返回回读结果（零转换）；4K 采集封顶到 1920 时用
    /// [`scale_bgra_to_rgba`] 一步完成下采样，再**原地**把 R/B 换回来（通道交换
    /// 自反，省掉一次分配）。编码器配成 [`InputFormat::Bgra`]，所以上传前
    /// **不再**做整帧通道交换。
    fn readback_to_bgra(&mut self, gpu: &WinGpuFrame) -> RemoteResult<Vec<u8>> {
        let (src_width, src_height, bgra) = self.readback.read(&gpu.texture).map_err(|err| {
            gpu_context().disable(&format!("NVENC GPU 帧回读失败: {err}"));
            RemoteError::Encode(format!("NVENC GPU 帧回读失败: {err}"))
        })?;
        let (dst_width, dst_height) = self.encoder.size();
        if (src_width, src_height) == (dst_width, dst_height) {
            return Ok(bgra);
        }
        let mut scaled = scale_bgra_to_rgba(&bgra, src_width, src_height, dst_width, dst_height)
            .map_err(|err| {
                gpu_context().disable(&format!("NVENC GPU 帧下采样失败: {err}"));
                RemoteError::Encode(format!("NVENC GPU 帧下采样失败: {err}"))
            })?;
        for pixel in scaled.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        Ok(scaled)
    }
}

/// RGBA → BGRA。
///
/// 通道交换是**自反的**（只交换第 0/2 字节），所以直接复用 [`bgra_to_rgba`]
/// 的优化实现；名字只是为了让调用点的方向一目了然。
fn rgba_to_bgra(rgba: &[u8]) -> Vec<u8> {
    bgra_to_rgba(rgba)
}

/// NVENC 低延迟收集预算的默认值（毫秒）：4K 编码实测 5–8 ms，12 ms 足够常规帧在本拍
/// 内交出输出（省掉一整个采集周期），又不至于让慢帧/驱动抖动无限期占住编码循环。
const DEFAULT_DEFERRED_WAIT_MS: u64 = 12;
/// 预算上限（毫秒）：再大就超过 60 fps 帧间隔，会把解码/发送节拍拖成长尾。
const MAX_DEFERRED_WAIT_MS: u64 = 50;

/// 解析 `RUST_TUNNEL_DEFERRED_WAIT_MS`（0 = 关闭低延迟收集、回到流水模式；缺省 12 ms）。
fn parse_deferred_wait_ms(raw: Option<&str>) -> u64 {
    match raw.map(str::trim) {
        Some(value) if !value.is_empty() => value
            .parse::<u64>()
            .map_or(DEFAULT_DEFERRED_WAIT_MS, |ms| ms.min(MAX_DEFERRED_WAIT_MS)),
        _ => DEFAULT_DEFERRED_WAIT_MS,
    }
}

/// 进程内只读一次的低延迟收集预算（见 `VideoEncoderApi::deferred_frame_wait_budget`）。
pub(crate) fn deferred_frame_wait_budget_from_env() -> Duration {
    static BUDGET: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        let ms = parse_deferred_wait_ms(
            std::env::var("RUST_TUNNEL_DEFERRED_WAIT_MS")
                .ok()
                .as_deref(),
        );
        Duration::from_millis(ms)
    })
}

impl VideoEncoderApi for NvencAdapter {
    fn dimensions(&self) -> (u32, u32) {
        self.encoder.size()
    }

    /// NVENC 在驱动支持时已启用 GDR（帧内渐进刷新）：被控端据此省掉 10 s 周期兜底 IDR
    /// （4K 上那是 2 MB 级尖峰），真正的参考链断裂仍由 `RequestKeyframe` 强制 IDR 恢复。
    fn intra_refresh_active(&self) -> bool {
        self.encoder.intra_refresh_enabled()
    }

    /// 被控端遥测用的编码器口径。
    ///
    /// 适配器名取自编码器**实际所在**的 D3D11 设备（采集设备是 NVIDIA 时就是采集
    /// 那块，否则是 `create_nvidia` 新建的 NVIDIA 设备）。`gpu_input` 恒定 `true`：
    /// 本适配器的主路径是 `nvEncRegisterResource` 纹理直通（零拷贝），回读上传只是
    /// 跨设备 / 需要缩放时的降级，仍属 GPU 编码。
    fn info(&self) -> EncoderInfo {
        let codec = self.encoder.codec();
        let chroma = if self.encoder.four_four_four() {
            " 4:4:4"
        } else {
            ""
        };
        EncoderInfo {
            backend: "NVENC".to_owned(),
            name: format!("NVIDIA NVENC {}{chroma}", codec.label()),
            adapter: self.encoder.device().adapter.name.clone(),
            gpu_input: true,
        }
    }

    fn bitrate_kbps(&self) -> u32 {
        self.encoder.bitrate_bps() / 1000
    }

    fn fps(&self) -> u32 {
        self.encoder.fps()
    }

    fn set_bitrate(&mut self, kbps: u32) -> RemoteResult<()> {
        self.encoder
            .set_bitrate(kbps)
            .map_err(|err| RemoteError::Encode(format!("NVENC 在线改码率失败: {err}")))
    }

    fn set_fps(&mut self, fps: u8) -> RemoteResult<()> {
        self.encoder
            .set_fps(u32::from(fps))
            .map_err(|err| RemoteError::Encode(format!("NVENC 在线改帧率失败: {err}")))
    }

    fn encode(
        &mut self,
        rgba: &[u8],
        src_width: u32,
        src_height: u32,
        force_keyframe: bool,
    ) -> RemoteResult<EncodedVideo> {
        let bgra = self.prepare_cpu_bgra(rgba, src_width, src_height)?;
        let packet = self
            .encoder
            .encode_bgra(&bgra, force_keyframe)
            .map_err(|err| RemoteError::Encode(format!("NVENC 编码失败: {err}")))?;
        Ok(EncodedVideo {
            data: packet.data,
            keyframe: packet.keyframe,
        })
    }

    /// 仅当底层异步引擎实际启用时走两段式流水；创建时初始化失败/环境关闭会返回 `false`，
    /// 被控端继续用同步 `encode_frame`。运行期引擎粘性回退同步后，两段式协议仍由
    /// `submit_*_async`（同步编码进 Ready 队列）+ `collect_*` 原样支持（只是没有帧间重叠）。
    fn supports_deferred_output(&self) -> bool {
        self.encoder.is_async_enabled()
    }

    /// 异步引擎可用时同时支持事件推送：提交后由 `rt-encode` 线程等完成事件并逐包推回。
    fn supports_push_output(&self) -> bool {
        self.encoder.is_async_enabled()
    }

    fn deferred_frame_wait_budget(&self) -> Duration {
        deferred_frame_wait_budget_from_env()
    }

    fn deferred_pending(&self) -> usize {
        self.deferred_queue.len()
    }

    fn deferred_submit(&mut self, frame: &RawFrame, force_keyframe: bool) -> RemoteResult<()> {
        let Some(gpu) = frame.gpu.as_ref() else {
            let bgra = self.prepare_cpu_bgra(&frame.rgba, frame.width, frame.height)?;
            return self.submit_bgra_deferred(&bgra, force_keyframe);
        };
        let gpu_frame = gpu
            .as_any()
            .downcast_ref::<WinGpuFrame>()
            .ok_or_else(|| RemoteError::Encode("NVENC 收到无法识别的 GPU 帧".to_owned()))?;
        let same_device = self.encoder.is_same_device(&gpu_frame.texture.device);
        let source = (gpu_frame.source_width, gpu_frame.source_height);
        let target = self.encoder.size();
        let adapter = gpu_frame.texture.device.adapter.name.clone();
        // 需要 GPU 缩放（4K 采集 → 1080p 编码）：缩放器输出纹理成环（[`OUTPUT_RING`]=3），
        // 每帧 Blt 到下一张输出纹理后走 `submit_texture_async` 异步直通，多帧缩放纹理可以
        // 同时在飞（帧间重叠）。复用某 slot 前先 `ensure_slot_reusable`：若它的上一帧还在
        // 引擎映射中，先收最老输出成 `Ready` 腾出该 slot，避免 Blt 覆盖在飞纹理；
        // 腾不出（超时/驱动故障）则本帧回退回读上传、不覆盖在飞纹理，旧帧保序留在队列。
        if same_device && source != target && !self.zero_copy_disabled {
            let planned = self
                .scaler()
                .map(|scaler| scaler.plan_next_slot(&gpu_frame.texture.texture, source, target));
            let reusable_slot = match planned {
                Some(Ok(Some(slot))) => {
                    match self.ensure_slot_reusable(slot, SCALED_SLOT_REUSE_TIMEOUT) {
                        Ok(()) => Some(slot),
                        Err(err) => {
                            // 环 slot 迟迟不释放：本帧不缩放（不覆盖在飞纹理），回读上传保序；
                            // 不改 `zero_copy_disabled`，下一帧仍可再试缩放直通。
                            warn!("NVENC GPU 缩放直通暂不可用，本帧回退回读上传：{err}");
                            None
                        }
                    }
                }
                // 同尺寸快路径不会进入本分支（防御性）；`None` = 缩放器构造失败（本帧回读，
                // 不改 `zero_copy_disabled`，同尺寸直通仍可用）。
                Some(Ok(None)) | None => None,
                Some(Err(err)) => {
                    self.zero_copy_disabled = true;
                    warn!("NVENC GPU 缩放失败，本会话回退回读上传：{err}");
                    None
                }
            };
            if let Some(slot) = reusable_slot {
                let scaled = self
                    .scaler()
                    .map(|scaler| scaler.scale_next(&gpu_frame.texture.texture, source, target));
                match scaled {
                    Some(Ok((texture, actual_slot))) if actual_slot == slot => {
                        match self.encoder.submit_texture_async(&texture, force_keyframe) {
                            Ok(_ticket) => {
                                self.log_zero_copy_enabled(true, source, target, &adapter);
                                self.deferred_queue.push_back(PendingOut::Async {
                                    // 缩放输出纹理由 scaler 环持有；源纹理只在已 Flush 的
                                    // Blt 中读取，无需跨帧持有。
                                    _gpu_hold: None,
                                    scaled_slot: Some(slot),
                                });
                                return Ok(());
                            }
                            Err(err) => {
                                let busy = err.to_string().contains(NVENC_TEXTURE_IN_FLIGHT_MARK);
                                if !busy {
                                    self.zero_copy_disabled = true;
                                }
                                warn!("NVENC GPU 缩放直通异步提交不可用，本帧回退回读上传：{err}");
                            }
                        }
                    }
                    Some(Ok(_)) => {
                        // plan 与 scale_next 之间状态不应变化；真出现说明契约被破坏，
                        // 保守回读本帧（不把 slot 记账弄乱）。
                        warn!("NVENC GPU 缩放 slot 预取与实际不一致，本帧回退回读上传");
                    }
                    Some(Err(err)) => {
                        self.zero_copy_disabled = true;
                        warn!("NVENC GPU 缩放失败，本会话回退回读上传：{err}");
                    }
                    None => {}
                }
            }
        } else if can_use_direct_texture(same_device, source, target, self.zero_copy_disabled) {
            match self
                .encoder
                .submit_texture_async(&gpu_frame.texture.texture, force_keyframe)
            {
                Ok(_ticket) => {
                    self.log_zero_copy_enabled(false, source, target, &adapter);
                    // 持有直通纹理的 GPU 帧（采集纹理池槽位租约）到该帧输出被取走：RawFrame
                    // 提交后即被丢弃，不额外持有的话采集会把同一张仍在飞的纹理槽位复用/覆盖。
                    self.deferred_queue.push_back(PendingOut::Async {
                        _gpu_hold: Some(Arc::clone(gpu)),
                        scaled_slot: None,
                    });
                    return Ok(());
                }
                Err(err) => {
                    // 同一纹理仍在飞（例如冻结帧重复提交同一张纹理）只影响本帧直通，
                    // 不关闭直通；其它驱动错误沿用同步路径的既有语义（本会话单向关闭）。
                    let busy = err.to_string().contains(NVENC_TEXTURE_IN_FLIGHT_MARK);
                    if !busy {
                        self.zero_copy_disabled = true;
                    }
                    warn!("NVENC 异步纹理直通不可用，本帧回退回读上传：{err}");
                }
            }
        }
        let bgra = self.readback_to_bgra(gpu_frame)?;
        self.submit_bgra_deferred(&bgra, force_keyframe)
    }

    fn deferred_collect(&mut self, timeout: Duration) -> RemoteResult<DeferredCollect> {
        // 队首是已就绪输出（引擎同步回退 / 提前收下的旧异步帧）：直接取走。
        match self.deferred_queue.front() {
            None => return Ok(DeferredCollect::Pending),
            Some(PendingOut::Ready(_)) => {
                let Some(PendingOut::Ready(video)) = self.deferred_queue.pop_front() else {
                    return Ok(DeferredCollect::Pending);
                };
                return Ok(DeferredCollect::Ready(video));
            }
            Some(PendingOut::Async { .. }) => {}
        }
        let collected = if timeout.is_zero() {
            self.encoder.try_collect()
        } else {
            self.encoder.collect_one(timeout)
        };
        match collected {
            Ok(Some(packet)) => {
                // 队首 `Async` 条目与引擎异步队列的输出按提交顺序一一对应。
                let _ = self.deferred_queue.pop_front();
                self.collect_failures = 0;
                Ok(DeferredCollect::Ready(EncodedVideo {
                    data: packet.data,
                    keyframe: packet.keyframe,
                }))
            }
            Ok(None) if self.encoder.in_flight() == 0 => {
                // 挂起队列认为还有一帧未取、引擎队列却已空：输出丢失（不应发生），按故障上报。
                Err(RemoteError::Encode(
                    "NVENC 异步输出丢失（编码器队列为空但挂起帧未取回）".to_owned(),
                ))
            }
            Ok(None) => Ok(DeferredCollect::Pending),
            Err(err) => {
                // 超时/暂未就绪与真正的驱动故障从引擎都表现为 `Err`：帧仍留在引擎队列里可
                // 重试，偶发一次按 `Pending` 保留；连续失败达上限才上报错误触发重建。
                self.collect_failures = self.collect_failures.saturating_add(1);
                if self.collect_failures >= MAX_DEFERRED_COLLECT_FAILURES {
                    self.collect_failures = 0;
                    Err(RemoteError::Encode(format!("NVENC 异步收集失败: {err}")))
                } else {
                    debug!(error = %err, "NVENC 异步收集暂未就绪，保留挂起帧稍后重试");
                    Ok(DeferredCollect::Pending)
                }
            }
        }
    }

    fn encode_frame(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
    ) -> RemoteResult<EncodedVideo> {
        let Some(gpu) = frame.gpu.as_deref() else {
            // CPU 帧：与默认实现等价。
            return self.encode(&frame.rgba, frame.width, frame.height, force_keyframe);
        };
        // 代码路径统一走 `WinGpuFrame`；未知载体说明上游接错了，直接报错
        // （不静默编码空帧）。
        let gpu_frame = gpu
            .as_any()
            .downcast_ref::<WinGpuFrame>()
            .ok_or_else(|| RemoteError::Encode("NVENC 收到无法识别的 GPU 帧".to_owned()))?;
        // 直通选路。**同设备**由 `Arc::ptr_eq` 判断：工厂在采集设备是 NVIDIA 时
        // 直接复用它，采集源重建换设备后这里会自动落回回读。
        let same_device = self.encoder.is_same_device(&gpu_frame.texture.device);
        let source = (gpu_frame.source_width, gpu_frame.source_height);
        let target = self.encoder.size();
        // 优先：同设备但尺寸不等（4K 采集 → 1080p 编码）。采集纹理**先在 GPU 上
        // 缩到编码尺寸**（VideoProcessor），再走真正的纹理直通——否则 NVENC 只按
        // `inputWidth/Height` 做左上角裁剪、根本不缩放，只能回读 4K（真机实测
        // 回读 + CPU 缩放 + 上传合计 ~43 ms/帧，NVENC 本身只要 3.4 ms）。
        if same_device && source != target && !self.zero_copy_disabled {
            // 先把缩放结果拿出来，结束对 `self.scaler` 的借用，再动编码器。
            // `None` = 缩放器构造失败（已在 `scaler()` 里打过一次日志）。
            // 同步路径逐帧立即 `encode_texture`（先排空在飞帧再映射-编码-解映射），
            // 取环里的下一张即可（slot 轮转无害）。
            let scaled = self
                .scaler()
                .map(|scaler| scaler.scale_next(&gpu_frame.texture.texture, source, target));
            match scaled {
                Some(Ok((texture, _slot))) => {
                    match self.encoder.encode_texture(&texture, force_keyframe) {
                        Ok(packet) => {
                            if !self.zero_copy_logged {
                                self.zero_copy_logged = true;
                                // GUI 日志层会丢 tracing 字段，全部内联。
                                info!(
                                "NVENC 纹理直通已启用（GPU 缩放，零拷贝） source={source:?} target={target:?}"
                            );
                            }
                            return Ok(EncodedVideo {
                                data: packet.data,
                                keyframe: packet.keyframe,
                            });
                        }
                        Err(err) => {
                            // 直通失败**只关直通**：回读路径照常可用，本帧继续编码。
                            self.zero_copy_disabled = true;
                            // GUI 日志层会丢 tracing 字段，原因全部内联。
                            warn!("NVENC GPU 缩放直通不可用，本会话回退回读上传：{err}");
                        }
                    }
                }
                Some(Err(err)) => {
                    // 缩放失败同样只关直通（单向），采集与回读兜底不受影响。
                    self.zero_copy_disabled = true;
                    warn!("NVENC GPU 缩放失败，本会话回退回读上传：{err}");
                }
                // 缩放器构造失败：本帧回读，不改 `zero_copy_disabled`（同尺寸直通
                // 仍可能可用，且不能再试一次注定失败的构造）。
                None => {}
            }
        } else if can_use_direct_texture(same_device, source, target, self.zero_copy_disabled) {
            match self
                .encoder
                .encode_texture(&gpu_frame.texture.texture, force_keyframe)
            {
                Ok(packet) => {
                    if !self.zero_copy_logged {
                        self.zero_copy_logged = true;
                        // GUI 日志层会丢 tracing 字段，全部内联。
                        info!(
                            "NVENC 纹理直通已启用（零拷贝） adapter={} 尺寸={}x{}",
                            gpu_frame.texture.device.adapter.name,
                            gpu_frame.source_width,
                            gpu_frame.source_height,
                        );
                    }
                    return Ok(EncodedVideo {
                        data: packet.data,
                        keyframe: packet.keyframe,
                    });
                }
                Err(err) => {
                    // 直通失败**只关直通**：回读路径照常可用，本帧继续编码。
                    // 关掉整个 GPU 采集会让一次驱动拒绝把画面整体降级到 xcap。
                    self.zero_copy_disabled = true;
                    // GUI 日志层会丢 tracing 字段，原因全部内联。
                    warn!("NVENC 纹理直通不可用，本会话回退回读上传：{err}");
                }
            }
        }
        let bgra = self.readback_to_bgra(gpu_frame)?;
        // 回读结果已经是编码器尺寸的 BGRA，直接上传。
        let packet = self
            .encoder
            .encode_bgra(&bgra, force_keyframe)
            .map_err(|err| RemoteError::Encode(format!("NVENC 编码失败: {err}")))?;
        Ok(EncodedVideo {
            data: packet.data,
            keyframe: packet.keyframe,
        })
    }
}

/// Media Foundation 硬件编码器工厂（Intel QSV / AMD VCE 等），按编码标准实例化。
///
/// 探测是**懒加载**的（见 [`mft_available`]）：NVENC 可用的机器只有在采集设备
/// 是 Intel/AMD 时才会付 `MftEncoderFactory::probe()` 的启动成本。Intel MFT 不支持运行期
/// 改帧率，适配器会保持内部帧率，只让采集节奏随 QoS 变化，避免重建编码器/插 IDR。
///
/// **编码器实例走进程级单槽复用池**（[`super::encoder_reuse`]）：Intel MFT 每实例化/销毁
/// 一次，驱动就永久留下约 15 MB working set（实测，见该模块文档），而远程控制是单会话，
/// 池里留一个就够。键 = 编码标准 + 编码宽高 + 编码器实际绑定的采集 D3D11 设备；键不匹配
/// 才销毁重建（低频）。
#[derive(Debug)]
pub struct MftEncoderFactory {
    /// 本工厂产出的编码标准。
    codec: CodecKind,
    /// 复用池；`None` = 只用于 `probe()` 的临时工厂（不会创建编码器）。
    pool: Option<Arc<Mutex<EncoderPool>>>,
}

impl MftEncoderFactory {
    /// 探测是否有可用的、指定标准的硬件编码 MFT（专用线程，避免 COM 套间污染）。
    ///
    /// **只枚举、不激活**：`enumerate_encoders` 走 `MFTEnumEx` 列出硬件编码 MFT，不实例化
    /// 任何编码器。旧实现为了「以真实创建为判据」会建一个 1280×720 编码器再销毁——每做
    /// 一次就让驱动留下约 15 MB working set（实测数据见 [`super::encoder_reuse`]），启动
    /// 探测不该付这笔钱。是否真能创建由会话建立时的 `create` 决定；创建失败会走引擎既有的
    /// 运行时回退（H.265 → H.264 → VP9）。
    #[must_use]
    pub fn probe(&self) -> bool {
        let codec = self.codec;
        let probe = std::thread::Builder::new()
            .name("mft-encoder-probe".to_owned())
            .spawn(move || match enumerate_encoders(codec, true) {
                Ok(encoders) if !encoders.is_empty() => true,
                Ok(_) => {
                    info!("没有可用的硬件 {} 编码 MFT", codec.label());
                    false
                }
                Err(err) => {
                    info!(error = %err, "没有可用的硬件 {} 编码 MFT", codec.label());
                    false
                }
            })
            .ok();
        match probe.map(std::thread::JoinHandle::join) {
            Some(Ok(ok)) => ok,
            Some(Err(_)) => {
                info!("MFT 编码器探测线程 panic");
                false
            }
            None => false,
        }
    }

    /// 尝试从复用池取一个键匹配的编码器（命中时顺带同步 GPU 输入标志并打日志）。
    ///
    /// 池为空/键不匹配/实例不可用时返回 `None`，调用方走新建。返回的第二个值是实例
    /// **创建时**的码率（峰值基准），要原样带进 [`PooledEncoder`]。
    fn take_pooled(
        &self,
        key: EncoderKey,
        has_capture_device: bool,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> Option<(Box<dyn ReusableEncoder>, u32)> {
        let pool = self.pool.as_ref()?;
        let (encoder, created_bitrate_kbps) = pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .acquire(key, target_bitrate_kbps, max_fps)?;
        let info = encoder.info();
        // 采集侧据此决定还要不要交 GPU 纹理（复用实例的输入形态不随会话变化，但
        // `supports_gpu_capture()` 每场都会把标志重置为乐观值）。
        if has_capture_device {
            gpu_context().set_encode_gpu_ok(info.gpu_input);
        }
        // GUI 日志层会丢 tracing 字段，全部内联。
        info!(
            "MFT {} 复用上一场的编码器 尺寸={}x{} GPU={} adapter={}",
            self.codec.label(),
            key.width,
            key.height,
            info.gpu_input,
            info.adapter
        );
        Some((encoder, created_bitrate_kbps))
    }

    /// 创建（或从复用池取出）一个编码器适配器。
    ///
    /// 先按「编码标准 + 尺寸 + 编码器实际绑定的采集设备」查池；命中就清空上一场残留并
    /// 在线改成新会话的码率/帧率后返回，未命中才真正实例化。
    fn create_reusable(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn ReusableEncoder>> {
        let fps = u32::from(max_fps.max(1));
        let codec = self.codec;
        let codec_label = codec.label();
        // GPU 零拷贝只在 **Intel** 采集设备上启用：VideoProcessor + QSV MFT 的同设备
        // 路径是本机验证过的那一条（见 `MfVideoEncoder::encode_texture`）。其它厂商
        // （AMD 等）继续走 CPU RGBA 输入，避免未验证的组合。
        let capture_device = if gpu_context().is_disabled() {
            None
        } else {
            gpu_context().device()
        };
        let gpu_device = capture_device
            .as_ref()
            .filter(|device| device.adapter.vendor_id == d3d11::VENDOR_INTEL)
            .cloned();
        // 键里的设备身份取**编码器实际要绑定的那块**（不是泛指采集设备）：GPU 零拷贝要求
        // 编码器与采集纹理同设备，`MftAdapter::encode_frame` 会用 `Arc::ptr_eq` 校验。
        let requested_key = EncoderKey {
            codec: match codec {
                CodecKind::H264 => CodecId::H264,
                CodecKind::H265 => CodecId::H265,
            },
            width,
            height,
            device: gpu_device
                .as_ref()
                .map(|device| Arc::as_ptr(device) as usize),
        };
        if let Some((encoder, created_bitrate_kbps)) = self.take_pooled(
            requested_key,
            capture_device.is_some(),
            target_bitrate_kbps,
            max_fps,
        ) {
            // `take_pooled` 只在池存在时返回 `Some`，故这里的 `if let` 必然命中。
            if let Some(pool) = &self.pool {
                return Ok(Box::new(PooledEncoder::new(
                    encoder,
                    requested_key,
                    created_bitrate_kbps,
                    Arc::clone(pool),
                )));
            }
        }
        let (encoder, device) = if let Some(device) = gpu_device {
            let adapter = device.adapter.name.clone();
            match MfVideoEncoder::new_with_device_codec(
                Arc::clone(&device),
                width,
                height,
                fps,
                target_bitrate_kbps,
                codec,
            ) {
                Ok(encoder) => {
                    // GUI 日志层会丢 tracing 字段，全部内联。
                    info!(
                        "MFT {codec_label} 编码器复用采集 D3D11 设备（GPU 零拷贝） adapter={adapter}"
                    );
                    (encoder, Some(device))
                }
                Err(err) => {
                    info!("MFT {codec_label} 复用采集设备失败，回退 CPU RGBA 输入：{err}");
                    let encoder =
                        MfVideoEncoder::new_codec(width, height, fps, target_bitrate_kbps, codec)
                            .map_err(|err| {
                            RemoteError::Encode(format!(
                                "硬件 MFT {codec_label} 编码器创建失败: {err}"
                            ))
                        })?;
                    (encoder, None)
                }
            }
        } else {
            let encoder = MfVideoEncoder::new_codec(width, height, fps, target_bitrate_kbps, codec)
                .map_err(|err| {
                    RemoteError::Encode(format!("硬件 MFT {codec_label} 编码器创建失败: {err}"))
                })?;
            (encoder, None)
        };
        let gpu = device.is_some();
        // 采集侧据此决定还要不要交 GPU 纹理。只有**确实有采集设备**时才写：
        // `None` 说明本会话压根没走 GPU 采集（或 GPU 已被禁用），不该阻止下一个
        // 会话在 `supports_gpu_capture()` 里重新尝试。
        if capture_device.is_some() {
            gpu_context().set_encode_gpu_ok(gpu);
        }
        // 建成的实例按**实际**绑定的设备进池：GPU 创建失败回退 CPU 时键也随之变成 `None`，
        // 下一场不会把 CPU 适配器当成 GPU 适配器复用。
        let actual_key = EncoderKey {
            device: device.as_ref().map(|device| Arc::as_ptr(device) as usize),
            ..requested_key
        };
        let software = encoder.is_software();
        let adapter = MftAdapter {
            encoder,
            fps,
            frames: 0,
            gpu,
            device,
            software,
        };
        let Some(pool) = &self.pool else {
            return Ok(Box::new(adapter));
        };
        Ok(Box::new(PooledEncoder::new(
            Box::new(adapter),
            actual_key,
            target_bitrate_kbps,
            Arc::clone(pool),
        )))
    }
}

impl VideoEncoderFactory for MftEncoderFactory {
    fn codec(&self) -> CodecId {
        match self.codec {
            CodecKind::H264 => CodecId::H264,
            CodecKind::H265 => CodecId::H265,
        }
    }

    fn create(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        // 复用包装器同样实现 `VideoEncoderApi`；这里显式上转，供只关心编码器 trait 的调用方。
        let encoder: Box<dyn VideoEncoderApi> =
            self.create_reusable(width, height, target_bitrate_kbps, max_fps)?;
        Ok(encoder)
    }
}

/// `MfVideoEncoder` 的 remote 适配器：尺寸不同时先做 CPU 盒式下采样。
///
/// 硬件 MFT 与软件 H.264（[`SoftwareH264EncoderFactory`]）共用本适配器：软件编码器
/// 永远 `gpu = false`、`device = None`，`info()` 的后端名标成 `software-h264`。
struct MftAdapter {
    /// 编码器（硬件 MFT 或 Windows 自带软件 H.264 MFT）。
    encoder: MfVideoEncoder,
    /// 逻辑帧率（Intel MFT / 软件 MFT 不支持在线改输出帧率，实际节奏由采集控制）。
    fps: u32,
    /// 已编码帧数，用于限制细分耗时日志的频率（前 3 帧 + 每 120 帧）。
    frames: u64,
    /// 编码器是否复用了采集 D3D11 设备（`encode_texture` 可用）。
    gpu: bool,
    /// GPU 路径下编码器绑定的采集设备；用于检测采集源重建导致的设备漂移。
    device: Option<Arc<d3d11::D3d11>>,
    /// 是否是软件编码器（[`MfVideoEncoder::is_software`] 的缓存，遥测/日志用）。
    software: bool,
}

/// 从硬件 MFT 的友好名称推断编码后端名（遥测用）。
///
/// MFT 的友好名称是厂商自由文本（例如 Intel 的 `Intel® Quick Sync Video H.264
/// Encoder MFT`、AMD 的 `AMD H.264 Hardware MFT Encoder`），没有可靠的 GUID→厂商
/// 映射可查，故按名称里的关键词归类；认不出时退回中性的 `MFT`。大小写不敏感。
fn mft_backend_name(mft_name: &str) -> &'static str {
    let lowered = mft_name.to_lowercase();
    if lowered.contains("intel") || lowered.contains("quick sync") {
        "Intel QSV"
    } else if lowered.contains("amd") {
        "AMD VCE"
    } else {
        "MFT"
    }
}

/// 编码后端遥测名：软件 H.264 固定标 `software-h264`（便于与硬件 MFT 区分），
/// 硬件 MFT 按 [`mft_backend_name`] 推断。
fn encoder_backend_name(mft_name: &str, software: bool) -> &'static str {
    if software {
        "software-h264"
    } else {
        mft_backend_name(mft_name)
    }
}

impl VideoEncoderApi for MftAdapter {
    fn dimensions(&self) -> (u32, u32) {
        self.encoder.dimensions()
    }

    /// MFT 只在驱动确实接受并回读确认 `GradualIntraRefresh` 时返回 `true`（NVIDIA MFT
    /// 生效；QSV/软件 MFT 返回 `false`，继续靠 10 s 周期 IDR 兜底）。
    fn intra_refresh_active(&self) -> bool {
        self.encoder.intra_refresh_enabled()
    }

    /// 被控端遥测用的编码器口径。
    ///
    /// `name`/`adapter` 直接来自编码器实例（实际选中的 MFT 与它绑定的 D3D11
    /// 适配器），`gpu_input` 表示编码器是否复用采集设备走 `encode_texture`
    /// （见 [`MftAdapter::gpu`]）。
    fn info(&self) -> EncoderInfo {
        let name = self.encoder.mft_name();
        EncoderInfo {
            backend: encoder_backend_name(name, self.software).to_owned(),
            name: if self.software {
                format!("{name}（软件 H.264）")
            } else {
                name.to_owned()
            },
            adapter: self.encoder.adapter_name().to_owned(),
            gpu_input: self.gpu,
        }
    }

    fn bitrate_kbps(&self) -> u32 {
        self.encoder.bitrate_kbps()
    }

    fn fps(&self) -> u32 {
        self.fps
    }

    fn set_bitrate(&mut self, kbps: u32) -> RemoteResult<()> {
        self.encoder
            .set_bitrate(kbps)
            .map_err(|err| RemoteError::Encode(format!("MFT 在线改码率失败: {err}")))
    }

    fn set_fps(&mut self, fps: u8) -> RemoteResult<()> {
        let fps = u32::from(fps.max(1));
        self.fps = fps;
        if let Err(err) = self.encoder.set_fps(fps) {
            debug!(
                error = %err,
                fps,
                "MFT 不支持在线改帧率，保持编码器内部帧率（采集节奏仍按 QoS）"
            );
        }
        Ok(())
    }

    fn encode(
        &mut self,
        rgba: &[u8],
        src_width: u32,
        src_height: u32,
        force_keyframe: bool,
    ) -> RemoteResult<EncodedVideo> {
        let expected = (src_width as usize)
            .checked_mul(src_height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| RemoteError::Encode("帧尺寸溢出".to_owned()))?;
        if rgba.len() != expected {
            return Err(RemoteError::Encode(format!(
                "RGBA 长度 {} 与源尺寸 {src_width}x{src_height} 不符（应为 {expected}）",
                rgba.len()
            )));
        }
        let (dst_width, dst_height) = self.encoder.dimensions();
        let codec_label = self.encoder.codec().label();
        let total_started = Instant::now();
        let mut scale_ms = 0u32;
        let packet = if (src_width, src_height) == (dst_width, dst_height) {
            self.encoder.encode_rgba(rgba, force_keyframe)
        } else {
            let scale_started = Instant::now();
            let scaled = scale_rgba_box(rgba, src_width, src_height, dst_width, dst_height)
                .map_err(|err| {
                    RemoteError::Encode(format!("{codec_label} 输入下采样失败: {err}"))
                })?;
            scale_ms = elapsed_ms(scale_started);
            self.encoder.encode_rgba(&scaled, force_keyframe)
        }
        .map_err(|err| RemoteError::Encode(format!("MFT 编码失败: {err}")))?;
        let total_ms = elapsed_ms(total_started);
        self.frames = self.frames.saturating_add(1);
        // 只在前 3 帧与每 120 帧打一条：GUI 日志层会丢弃 tracing 字段，故全部
        // 内联进消息文本。字段 = 适配器总耗时（缩放 + 转换 + MFT）。
        if self.frames <= 3 || self.frames.is_multiple_of(120) {
            info!(
                "MFT {codec_label} 编码细分 总计={total_ms}ms 转换={}ms MFT={}ms 尺寸={dst_width}x{dst_height} 缩放={scale_ms}ms",
                self.encoder.last_convert_ms(),
                self.encoder.last_mft_ms(),
            );
        }
        Ok(EncodedVideo {
            data: packet.data,
            keyframe: packet.keyframe,
        })
    }

    fn encode_frame(
        &mut self,
        frame: &RawFrame,
        force_keyframe: bool,
    ) -> RemoteResult<EncodedVideo> {
        let Some(gpu) = frame.gpu.as_deref() else {
            // CPU 帧：原路径（RGBA + 盒式下采样）。
            return self.encode(&frame.rgba, frame.width, frame.height, force_keyframe);
        };
        if !self.gpu {
            // 工厂只能建 CPU 输入适配器（采集设备不是 Intel，或 `new_with_device`
            // 失败）。**不要永久禁用进程级 GPU**：那会把 WGC 的 CPU 回读也一起
            // 关掉。只把「编码器吃不了 GPU 纹理」告诉采集侧，下一帧起它改交 CPU 帧。
            gpu_context().set_encode_gpu_ok(false);
            return Err(RemoteError::Encode(
                "MFT 编码器未启用 GPU 纹理输入".to_owned(),
            ));
        }
        let Some(gpu_frame) = gpu.as_any().downcast_ref::<WinGpuFrame>() else {
            gpu_context().disable("收到无法识别的 GPU 帧类型");
            return Err(RemoteError::Encode("无法识别的 GPU 帧".to_owned()));
        };
        // 采集源重建（缓存失效/显示器变更）会换一个新 `Arc<D3d11>`；此时**不永久
        // 禁用 GPU**——返回错误让引擎重建编码器，工厂会从 GPU 上下文取新设备。
        if let Some(device) = &self.device {
            if !Arc::ptr_eq(device, &gpu_frame.texture.device) {
                return Err(RemoteError::Encode("采集设备已变化，重建编码器".to_owned()));
            }
        }
        let started = Instant::now();
        let packet = self
            .encoder
            .encode_texture(&gpu_frame.texture, force_keyframe)
            .map_err(|err| {
                // 任何真实的 GPU 编码失败都视为该路径不可用：本次调用返回错误，下一帧
                // `capture_gpu` 看到 disabled 后回退 CPU（会丢一帧，可接受）。
                gpu_context().disable(&format!("MFT GPU 编码失败: {err}"));
                RemoteError::Encode(format!("MFT GPU 编码失败: {err}"))
            })?;
        let total_ms = elapsed_ms(started);
        self.frames = self.frames.saturating_add(1);
        if self.frames <= 3 || self.frames.is_multiple_of(120) {
            let (width, height) = self.encoder.dimensions();
            let codec_label = self.encoder.codec().label();
            // GUI 日志层会丢弃 tracing 字段，全部内联。
            info!(
                "MFT GPU {codec_label} 编码 总计={total_ms}ms 转换={}ms MFT={}ms 尺寸={width}x{height} 源={}x{}",
                self.encoder.last_convert_ms(),
                self.encoder.last_mft_ms(),
                gpu_frame.source_width,
                gpu_frame.source_height,
            );
        }
        Ok(EncodedVideo {
            data: packet.data,
            keyframe: packet.keyframe,
        })
    }
}

impl ReusableEncoder for MftAdapter {
    /// 复用前清空 MFT：上一场可能留下已产出未取走的 output sample 或半截 GOP，直接复用会
    /// 让新会话（新解码器）先收到一个解不出来的 P 帧。`MFT_MESSAGE_COMMAND_FLUSH` +
    /// `START_OF_STREAM` 不重建实例，因此**不触发** Intel MFT 每实例约 15 MB 的驱动侧泄漏。
    fn prepare_reuse(&mut self) -> RemoteResult<()> {
        self.encoder
            .prepare_reuse()
            .map_err(|err| RemoteError::Encode(format!("MFT 复用前清空失败，丢弃实例: {err}")))
    }
}

/// Windows 自带软件 H.264 编码器工厂（`H264 Encoder MFT`，CPU 输入 NV12）。
///
/// # 为什么需要它
///
/// 没有 NVENC、也没有可用的硬件编码器 MFT 时，旧行为是 `h264_encoder = None` → 数据面
/// 回退 VP9 4:4:4 **软件**编码（实测仅约 9 fps）。本工厂用 Windows 自带的同步软件
/// `H264 Encoder MFT`（CPU 输入 NV12、不依赖 D3D11 设备）输出标准 **H.264 4:2:0**：
/// 一端软件编、两端都能硬解，实测 720p 约 2.5 ms/帧、1080p 约 10 ms/帧（含首帧配置）。
///
/// # 复用池
///
/// 与 [`MftEncoderFactory`] 一样挂一个进程级单槽 [`EncoderPool`]（随
/// [`H264EncoderFactory`] / `HardwareFactories` 跨会话存活）。键固定 `device = None`：
/// 软件编码器不绑定 D3D11 设备、只接受 CPU RGBA 帧（`gpu_input = false`）。
/// 软件 MFT 没有硬件 MFT 的驱动侧 working set 泄漏，复用池主要是省掉每场会话的
/// 实例化与媒体类型协商。
#[derive(Debug)]
pub struct SoftwareH264EncoderFactory {
    /// 进程级单槽复用池（与硬件 MFT 的池分开，避免键冲突把软件/硬件实例混用）。
    pool: Arc<Mutex<EncoderPool>>,
}

impl SoftwareH264EncoderFactory {
    /// 建一个软件 H.264 编码器工厂（空复用池）。
    fn new() -> Self {
        Self {
            pool: Arc::new(Mutex::new(EncoderPool::new())),
        }
    }

    /// 廉价探测：只枚举同步软件 H.264 编码器 MFT（不激活、不创建编码器）。
    ///
    /// 枚举走 `MFTEnumEx(MFT_ENUM_FLAG_SYNCMFT)` 并排除硬件 MFT；COM 初始化与枚举放在
    /// 一次性线程上（与 [`MftEncoderFactory::probe`] 同口径）。失败或线程 panic 都按
    /// 不可用处理。探测不依赖工厂实例状态，故为关联函数（不需要先建工厂/复用池）。
    #[must_use]
    pub fn probe() -> bool {
        let probe = std::thread::Builder::new()
            .name("soft-h264-probe".to_owned())
            .spawn(|| match enumerate_software_h264_encoders() {
                Ok(encoders) if !encoders.is_empty() => {
                    info!(
                        "软件 H.264 编码 MFT 可用：{}",
                        encoders
                            .first()
                            .map_or("（未知）", |info| info.name.as_str())
                    );
                    true
                }
                Ok(_) => {
                    info!("没有可用的软件 H.264 编码 MFT");
                    false
                }
                Err(err) => {
                    info!(error = %err, "软件 H.264 编码 MFT 探测失败");
                    false
                }
            })
            .ok();
        match probe.map(std::thread::JoinHandle::join) {
            Some(Ok(ok)) => ok,
            Some(Err(_)) => {
                info!("软件 H.264 编码器探测线程 panic");
                false
            }
            None => false,
        }
    }

    /// 尝试从复用池取一个键匹配的软件编码器（命中时同步 GPU 输入标志并打日志）。
    ///
    /// 返回的第二个值是实例**创建时**的码率（峰值基准），要原样带进 [`PooledEncoder`]。
    fn take_pooled(
        &self,
        key: EncoderKey,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> Option<(Box<dyn ReusableEncoder>, u32)> {
        let (encoder, created_bitrate_kbps) = self
            .pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .acquire(key, target_bitrate_kbps, max_fps)?;
        // 软件编码器永远只吃 CPU 输入；复用实例时同样要把采集侧的 GPU 输入标志压回 false
        // （`supports_gpu_capture()` 每场会话都会乐观地重置为 true）。
        gpu_context().set_encode_gpu_ok(encoder.info().gpu_input);
        info!(
            "软件 H.264 复用上一场的编码器 尺寸={}x{} 码率={}kbps",
            key.width, key.height, target_bitrate_kbps
        );
        Some((encoder, created_bitrate_kbps))
    }

    /// 创建（或从复用池取出）一个软件 H.264 编码器适配器。
    ///
    /// 先按「H.264 + 尺寸（device 恒为 None）」查池；命中就清空上一场残留并在线改成
    /// 新会话的码率/帧率后返回，未命中才真正实例化 `H264 Encoder MFT`。
    fn create_reusable(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn ReusableEncoder>> {
        let fps = u32::from(max_fps.max(1));
        // 本会话编码器只能吃 CPU 帧（RGBA）：告诉采集侧别再交 GPU 纹理，下一帧起直接走
        // CPU 采集（WGC 回读，不永久禁用进程级 GPU 路径）。`supports_gpu_capture()` 每场
        // 会话都会把该标志重置为 true，所以这里每次创建都要写一遍。
        gpu_context().set_encode_gpu_ok(false);
        let key = EncoderKey {
            codec: CodecId::H264,
            width,
            height,
            device: None,
        };
        if let Some((encoder, created_bitrate_kbps)) =
            self.take_pooled(key, target_bitrate_kbps, max_fps)
        {
            return Ok(Box::new(PooledEncoder::new(
                encoder,
                key,
                created_bitrate_kbps,
                Arc::clone(&self.pool),
            )));
        }
        let encoder = MfVideoEncoder::new_software(width, height, fps, target_bitrate_kbps)
            .map_err(|err| RemoteError::Encode(format!("软件 H.264 编码器创建失败: {err}")))?;
        // GUI 日志层会丢 tracing 字段，关键信息全部内联。
        info!(
            "软件 H.264 编码器已就绪 MFT={} 尺寸={width}x{height} 帧率={fps} 码率={target_bitrate_kbps}kbps（CPU 4:2:0，两端可硬解）",
            encoder.mft_name()
        );
        let software = encoder.is_software();
        let adapter = MftAdapter {
            encoder,
            fps,
            frames: 0,
            gpu: false,
            device: None,
            software,
        };
        Ok(Box::new(PooledEncoder::new(
            Box::new(adapter),
            key,
            target_bitrate_kbps,
            Arc::clone(&self.pool),
        )))
    }
}

impl VideoEncoderFactory for SoftwareH264EncoderFactory {
    fn codec(&self) -> CodecId {
        CodecId::H264
    }

    fn create(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        let encoder: Box<dyn VideoEncoderApi> =
            self.create_reusable(width, height, target_bitrate_kbps, max_fps)?;
        Ok(encoder)
    }
}

/// H.264 组合编码器工厂：**硬件优先，软件 H.264 回退**。
///
/// `hardware` 为 `None`（没有 NVENC、也没有硬件编码 MFT）时直接走
/// [`SoftwareH264EncoderFactory`]；有硬件时也保留软件工厂——若会话建立时硬件编码器
/// 创建失败（驱动异常、设备被抢），本次会话自动落到软件 H.264，而不是打断已协商好的
/// H.264 会话、让上层回退 VP9 4:4:4。
///
/// 只有 H.264 走这条链；H.265 仍只用 [`HardwareEncoderFactory`]（没有软件 HEVC 回退）。
#[derive(Debug)]
pub struct H264EncoderFactory {
    /// 硬件编码工厂（NVENC / 硬件 MFT）；`None` = 本机没有可用硬件编码器。
    hardware: Option<HardwareEncoderFactory>,
    /// 软件 H.264 编码工厂（回退；同一个实例跨会话复用，含它自己的复用池）。
    software: SoftwareH264EncoderFactory,
}

impl H264EncoderFactory {
    /// 用可选硬件工厂 + 软件 H.264 回退工厂组合一个 H.264 编码器工厂。
    fn new(hardware: Option<HardwareEncoderFactory>, software: SoftwareH264EncoderFactory) -> Self {
        Self { hardware, software }
    }
}

impl VideoEncoderFactory for H264EncoderFactory {
    fn codec(&self) -> CodecId {
        CodecId::H264
    }

    fn create(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        let mut hardware_error = None;
        if let Some(hardware) = &self.hardware {
            match hardware.create(width, height, target_bitrate_kbps, max_fps) {
                Ok(encoder) => return Ok(encoder),
                Err(err) => {
                    // GUI 日志层会丢 tracing 字段，原因全部内联。
                    info!(
                        "硬件 H.264 编码器创建失败，回退软件 H.264（尺寸={width}x{height} 码率={target_bitrate_kbps}kbps）：{err}"
                    );
                    hardware_error = Some(err);
                }
            }
        }
        self.software
            .create(width, height, target_bitrate_kbps, max_fps)
            .map_err(|software_err| match hardware_error {
                // 硬件失败 + 软件也失败：把两条原因都带上，方便定位。
                Some(hw) => RemoteError::Encode(format!(
                    "硬件 H.264 编码器不可用（{hw}）；软件 H.264 回退也失败（{software_err}）"
                )),
                None => software_err,
            })
    }
}

/// 把解码器健康表的事件写成一条日志（字段全部内联：GUI 日志层会丢 tracing 字段）。
///
/// 降级时额外列出按既有策略的「剩余候选」（[`rank_decode_candidates`]：非 Intel 独显优先 →
/// 其他 GPU → 软件解码兜底，已排除本次降级涉及的适配器），方便现场判断是否还有别的 GPU 可退。
/// 适配器枚举只在降级事件上做一次（很罕见），不在热路径上。
fn note_decoder_health_event(codec: CodecKind, event: Option<HealthEvent>) {
    let label = codec.label();
    match event {
        Some(HealthEvent::DxvaDegraded { reason, adapter }) => {
            let adapter_text = adapter.as_deref().unwrap_or("未知");
            let remaining = remaining_decode_candidates(adapter.as_deref());
            warn!(
                "解码器降级（{label}）：冷却期内跳过 DXVA、改用软件解码；原因={reason}；适配器={adapter_text}；剩余候选={remaining}；冷却结束后自动重试 DXVA"
            );
        }
        Some(HealthEvent::ResetToDefault { error }) => {
            warn!(
                "解码器降级表已清空（{label}）：软件解码也配置失败，下一次回到默认候选（DXVA 优先）；错误={error}"
            );
        }
        None => {}
    }
}

/// 用 [`rank_decode_candidates`] 算出并格式化当前剩余的解码候选链（`>` 分隔）。
///
/// `degraded_adapter` 为本次降级涉及的适配器名（`None` 时不排除任何硬件）。枚举 DXGI 失败时
/// 返回固定的降级顺序说明，不 panic、不阻止降级本身。
fn remaining_decode_candidates(degraded_adapter: Option<&str>) -> String {
    let Ok(adapters) = d3d11::adapters() else {
        return "适配器枚举失败；软件解码兜底".to_owned();
    };
    let candidates: Vec<AdapterCandidate> = adapters
        .iter()
        .map(|adapter| AdapterCandidate {
            index: adapter.index,
            name: adapter.name.clone(),
            vendor_id: adapter.vendor_id,
            dedicated_video_memory: u64::try_from(adapter.dedicated_video_memory)
                .unwrap_or(u64::MAX),
            software: adapter.software,
        })
        .collect();
    let skip: Vec<String> = degraded_adapter.map(str::to_owned).into_iter().collect();
    let mut out = String::new();
    for (index, candidate) in rank_decode_candidates(&candidates, &skip)
        .iter()
        .enumerate()
    {
        if index > 0 {
            out.push_str(" > ");
        }
        match candidate {
            DecodeCandidate::Hardware(adapter) => out.push_str(&adapter.name),
            DecodeCandidate::Software => out.push_str("软件解码"),
        }
    }
    out
}

/// Media Foundation H.264 解码器工厂（控制器侧）。
///
/// 进程级降级表（[`DecoderHealth`]）与 H.265 工厂共享：DXVA 失败后在冷却期内让 `configure`
/// 直接请求软件解码，详见 [`super::decoder_health`] 的模块文档。
#[derive(Debug)]
pub struct H264DecoderFactory {
    /// 与解码器实例共享的进程级健康表。
    health: Arc<DecoderHealth>,
}

impl H264DecoderFactory {
    /// 探测 `MSH264DecoderMFT` 是否可用；不可用时返回 `None`（不声明 H.264 能力）。
    ///
    /// **探测放在专用线程**：`MfVideoDecoder::new` 会 `CoInitializeEx(MTA)` 并
    /// `MFStartup`。虽然本函数跑在远程引擎的后台线程、不是 winit 主线程，但把
    /// COM 套间初始化限制在一条一次性线程上更干净，也不会与后续任何 STA 依赖
    /// 抢主线程的套间。
    #[must_use]
    pub fn new() -> Option<Self> {
        if probe_decoder(CodecKind::H264, || MfVideoDecoder::new(64, 64)) {
            Some(Self {
                health: DecoderHealth::global(),
            })
        } else {
            None
        }
    }
}

impl VideoDecoderFactory for H264DecoderFactory {
    fn codec(&self) -> CodecId {
        CodecId::H264
    }

    fn create(&self) -> RemoteResult<Box<dyn VideoDecoderApi>> {
        // 重建频次是健康信号：控制器在创建/配置/解码失败后都会丢弃实例并重建，短时间内
        // 反复 create 即说明 DXVA 路径在反复失败（见 `decoder_health`）。
        note_decoder_health_event(
            CodecKind::H264,
            self.health.record_create(CodecKind::H264, Instant::now()),
        );
        Ok(Box::new(MfDecoderAdapter::new(
            CodecKind::H264,
            Arc::clone(&self.health),
        )))
    }
}

/// Media Foundation H.265/HEVC 解码器工厂（控制器侧）。
///
/// HEVC 解码依赖 Microsoft Store 的 **HEVC Video Extensions**（提供 `MSH265DecoderMFT`）。
/// 未安装该扩展的机器探测失败 → 返回 `None` → 控制器不声明 H.265，协商回退 H.264。
/// 降级表与 H.264 同理（[`DecoderHealth`]，按 codec 独立记录）。
#[derive(Debug)]
pub struct H265DecoderFactory {
    /// 与解码器实例共享的进程级健康表。
    health: Arc<DecoderHealth>,
    /// 本机 HEVC 解码器是否支持 4:4:4 码流（决定 `CodecOffer.h265_444`）。
    supports_444: bool,
}

impl H265DecoderFactory {
    /// 探测 HEVC 解码器是否可用；不可用时返回 `None`（不声明 H.265 能力）。
    ///
    /// 探测同样在专用线程上构造一个 1280×720 的 HEVC 解码器（Com 套间理由同
    /// [`H264DecoderFactory::new`]）。**以真实创建为判据**：只有真正初始化过
    /// `MSH265DecoderMFT` 才声明能力，避免协商到 H.265 却在解码阶段才失败。
    #[must_use]
    pub fn new() -> Option<Self> {
        if probe_decoder(CodecKind::H265, || MfVideoDecoder::new_hevc(1280, 720)) {
            Some(Self {
                health: DecoderHealth::global(),
                supports_444: probe_hevc_444(),
            })
        } else {
            None
        }
    }
}

impl VideoDecoderFactory for H265DecoderFactory {
    fn codec(&self) -> CodecId {
        CodecId::H265
    }

    fn create(&self) -> RemoteResult<Box<dyn VideoDecoderApi>> {
        note_decoder_health_event(
            CodecKind::H265,
            self.health.record_create(CodecKind::H265, Instant::now()),
        );
        Ok(Box::new(MfDecoderAdapter::new(
            CodecKind::H265,
            Arc::clone(&self.health),
        )))
    }

    fn supports_h265_444(&self) -> bool {
        self.supports_444
    }
}

/// 在专用线程上试创建一个解码器，返回它是否可用（失败或线程 panic 一律按不可用）。
///
/// 参数 `create` 里构造的是**任意编码标准**的解码器；COM/Media Foundation 的套间
/// 初始化因此只落在这一条一次性线程上。
fn probe_decoder(
    codec: CodecKind,
    create: impl FnOnce() -> Result<MfVideoDecoder, rust_tunnel_win_video::WinVideoError>
        + Send
        + 'static,
) -> bool {
    let probe = std::thread::Builder::new()
        .name("mft-probe".to_owned())
        .spawn(move || match create() {
            Ok(_) => true,
            Err(err) => {
                info!(
                    error = %err,
                    "Media Foundation {} 解码器不可用，控制器不声明 {} 能力",
                    codec.label(),
                    codec.label()
                );
                false
            }
        })
        .ok();
    match probe.map(std::thread::JoinHandle::join) {
        Some(Ok(ok)) => ok,
        Some(Err(_)) => {
            info!("MFT {} 探测线程 panic，控制器不声明该能力", codec.label());
            false
        }
        None => false,
    }
}

/// 惰性适配器：`configure(width, height)` 之前不创建 MFT（H.264 / H.265 共用）。
///
/// 持有与工厂共享的进程级 [`DecoderHealth`]：`configure` 前查首选后端，`configure`/`decode`
/// 的结果与真实通路（DXVA / 软件）回填健康表，供下一次创建/配置跳过已降级的 DXVA。
struct MfDecoderAdapter {
    /// 本解码器对应的编码标准。
    codec: CodecKind,
    /// 当前解码器；`None` 表示尚未 configure 或上次创建失败。
    decoder: Option<MfVideoDecoder>,
    /// 当前解码器适配的编码尺寸。
    configured: Option<(u32, u32)>,
    /// 已成功解出的帧数，用于限制细分耗时日志的频率（前 3 帧 + 每 120 帧）。
    frames: u64,
    /// 进程级解码器健康表（DXVA 降级/恢复）。
    health: Arc<DecoderHealth>,
    /// 本适配器的实例编号（零拷贝收件箱据此认领本解码器产出的 GPU 帧，重置时按它清理）。
    zero_copy_id: u64,
    /// 当前解码器创建时的硬件偏好（零拷贝上屏运行期失败后重建 NV12 解码器用）。
    preference: H264HardwarePreference,
}

impl MfDecoderAdapter {
    /// 构造惰性适配器（尚未 configure）。
    fn new(codec: CodecKind, health: Arc<DecoderHealth>) -> Self {
        Self {
            codec,
            decoder: None,
            configured: None,
            frames: 0,
            health,
            zero_copy_id: zero_copy::next_decoder_id(),
            preference: H264HardwarePreference::Auto,
        }
    }

    /// 把当前解码器重建成**紧包 NV12** 输出（零拷贝直出上屏在运行期失败后的回退路径）。
    ///
    /// 只重建一次：重建后 `output_mode()` 就是 `Nv12`，后续 `decode` 不再命中该分支。重建失败
    /// 返回错误，由控制器丢弃本适配器并请求关键帧（下一次 `configure` 因 `present_enabled()`
    /// 为假直接建 NV12 解码器）。
    fn rebuild_nv12_fallback(&mut self) -> RemoteResult<()> {
        let Some((width, height)) = self.configured else {
            return Err(RemoteError::Encode(format!(
                "{} 解码器尚未配置，无法回退 NV12 输出",
                self.codec.label()
            )));
        };
        // 旧解码器的共享句柄/栅栏随它一起关闭：先清掉收件箱遗留帧与消费端按句柄的缓存。
        zero_copy::release_inbox_for_decoder(self.zero_copy_id);
        self.decoder = None;
        zero_copy::invalidate_consumer_cache_for(self.zero_copy_id);
        let rebuilt = MfVideoDecoder::new_with_codec_preference_and_output(
            width,
            height,
            self.codec,
            self.preference,
            H264OutputMode::Nv12,
        )
        .map_err(|err| {
            RemoteError::Encode(format!(
                "{} 解码器回退 NV12 重建失败: {err}",
                self.codec.label()
            ))
        })?;
        info!(
            "{} 解码器已回退紧包 NV12 输出（零拷贝直出上屏运行期不可用）",
            self.codec.label()
        );
        self.decoder = Some(rebuilt);
        Ok(())
    }
}

impl Drop for MfDecoderAdapter {
    fn drop(&mut self) {
        // 收件箱里若还有本解码器尚未被 sink 取走的 GPU 帧：在解码器（栅栏/纹理句柄）销毁前
        // 补发 release（best effort）；随后清掉消费端按句柄缓存的对象——下一个解码器的句柄
        // 数值可能复用，不能命中旧对象。
        zero_copy::release_inbox_for_decoder(self.zero_copy_id);
        zero_copy::invalidate_consumer_cache_for(self.zero_copy_id);
    }
}

impl VideoDecoderApi for MfDecoderAdapter {
    /// 控制器遥测口径：解码后端、MFT 名称与硬件解码绑定的适配器。
    ///
    /// 还没 `configure`（没有解码器实例）时返回默认值——此时说任何话都是编的。
    /// `hardware` 直接来自实际选中的通路（DXVA/D3D11 → 硬件），比「声明了硬件偏好」
    /// 更可信：`Auto` 在 DXVA 初始化失败时会静默回退系统内存。
    fn info(&self) -> DecoderInfo {
        let Some(decoder) = self.decoder.as_ref() else {
            return DecoderInfo::default();
        };
        let path = decoder.path();
        DecoderInfo {
            backend: match path {
                H264DecodePath::Dxva => "MF DXVA",
                H264DecodePath::Software => "MF Software",
            }
            .to_owned(),
            name: match self.codec {
                CodecKind::H264 => "MSH264DecoderMFT",
                CodecKind::H265 => "MSH265DecoderMFT",
            }
            .to_owned(),
            adapter: decoder.adapter_name().unwrap_or_default().to_owned(),
            hardware: path == H264DecodePath::Dxva,
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "创建解码器 + 零拷贝 LUID 匹配 + 健康表回填 + 日志是一条不可分割的配置链"
    )]
    fn configure(&mut self, width: u32, height: u32) -> RemoteResult<()> {
        if self.decoder.is_some() && self.configured == Some((width, height)) {
            return Ok(());
        }
        // 现场 A/B 开关：若解码细分日志显示 DXVA 回读（staging Map）比颜色转换
        // 还慢，置 `RUST_TUNNEL_DECODE_SOFTWARE=1` 可强制系统内存软件解码对照。
        // 默认行为不变（Auto → DXVA 优先）。显式开关不经过健康表（不读也不写降级状态）。
        let software =
            std::env::var_os("RUST_TUNNEL_DECODE_SOFTWARE").is_some_and(|value| !value.is_empty());
        let codec = self.codec;
        // 健康表决定本轮候选：正常 `Dxva`（= Auto，DXVA 优先）；降级冷却期内 `Software`
        // （直接跳过 DXVA 初始化，不再让 win-video 在 Auto 下白试一次再静默回退）。
        let (requested, recovered) = if software {
            (DecodeBackend::Software, false)
        } else {
            self.health.preferred_backend(codec, Instant::now())
        };
        if recovered {
            let label = codec.label();
            info!("解码器 DXVA 降级冷却期结束（{label}），恢复默认候选（DXVA 优先）");
        }
        let preference = match requested {
            DecodeBackend::Dxva => H264HardwarePreference::Auto,
            DecodeBackend::Software => H264HardwarePreference::Software,
        };
        // 零拷贝直出上屏：只有「环境变量未禁用 + 启动时登记了 wgpu DX12 上屏适配器 + 运行期未
        // 失败锁存」时才请求 `GpuShared`（解码产物留在 GPU 上，经收件箱 → `ZeroCopyCallback`
        // 导入上屏）。其余情况继续请求**紧包 NV12**：CPU 侧的 NV12→RGBA 转换移到 GUI 线程，
        // 解码线程只做 MFT 解码 + 可见区域拷贝。
        let want_zero_copy = zero_copy::present_enabled();
        let mut output_mode = if want_zero_copy {
            H264OutputMode::GpuShared
        } else {
            H264OutputMode::Nv12
        };
        // 旧解码器（及其共享句柄/栅栏）马上被替换：先清掉收件箱里它的遗留帧。
        zero_copy::release_inbox_for_decoder(self.zero_copy_id);
        let mut created = MfVideoDecoder::new_with_codec_preference_and_output(
            width,
            height,
            codec,
            preference,
            output_mode,
        );
        // LUID 匹配：解码器 DXVA 优先选独显（本机 NVIDIA），而 eframe/wgpu 选中的上屏适配器
        // 未必是同一块卡。不同卡时共享纹理/共享栅栏无法在 D3D12 侧打开 → 直接重建为 NV12
        // 输出（同一路径无需等到第一帧导入失败才回退）。
        if want_zero_copy {
            if let Ok(decoder) = &created {
                if let (Some(decoder_luid), Some(present_luid)) = (
                    decoder.gpu_adapter_luid(),
                    zero_copy::present_adapter_luid(),
                ) {
                    if decoder_luid != present_luid {
                        warn!(
                            "零拷贝直出上屏适配器不一致（解码器 LUID {decoder_luid:#x} ≠ wgpu 上屏 LUID {present_luid:#x}），本会话回退 CPU NV12"
                        );
                        output_mode = H264OutputMode::Nv12;
                        created = MfVideoDecoder::new_with_codec_preference_and_output(
                            width,
                            height,
                            codec,
                            preference,
                            output_mode,
                        );
                    }
                }
            }
        }
        match created {
            Ok(decoder) => {
                if !software {
                    // 观测实际通路：请求 Auto 却落到 Software = DXVA 初始化失败被 win-video
                    // 静默回退，记为降级；真实 DXVA 成功则记录适配器并清除降级。
                    let actual = match decoder.path() {
                        H264DecodePath::Dxva => {
                            ObservedPath::Dxva(decoder.adapter_name().map(str::to_owned))
                        }
                        H264DecodePath::Software => ObservedPath::Software,
                    };
                    let event = self.health.record_configure_success(
                        codec,
                        Instant::now(),
                        requested,
                        &actual,
                    );
                    note_decoder_health_event(codec, event);
                }
                // 把健康表状态带进创建日志（GUI 日志层丢 tracing 字段，故内联进消息文本）：
                // 排查时一眼能看出这次解码器是不是在降级期内创建的、为什么降级。
                let health = self.health.snapshot(codec, Instant::now());
                let health_note = match &health.degraded_reason {
                    Some(reason) => format!(
                        "；健康表首选={}（降级原因：{reason}）",
                        health.preferred.label()
                    ),
                    None => String::new(),
                };
                let output_label = match output_mode {
                    H264OutputMode::GpuShared => "GpuShared",
                    H264OutputMode::Nv12 | H264OutputMode::Rgba => "Nv12",
                };
                // 零拷贝直出的实际状态（GUI 日志层丢 tracing 字段，内联进消息文本）。
                let zero_copy_note = match output_mode {
                    H264OutputMode::GpuShared => match decoder.gpu_fallback_reason() {
                        Some(reason) => format!("；零拷贝直出已自动降级为 CPU NV12（{reason}）"),
                        None => format!(
                            "；零拷贝直出已启用（解码器 LUID {:?}）",
                            decoder.gpu_adapter_luid()
                        ),
                    },
                    H264OutputMode::Nv12 | H264OutputMode::Rgba => String::new(),
                };
                info!(
                    path = ?decoder.path(),
                    adapter = ?decoder.adapter_name(),
                    software,
                    output = output_label,
                    codec = codec.label(),
                    width,
                    height,
                    "MFT 解码器已创建{health_note}{zero_copy_note}"
                );
                self.decoder = Some(decoder);
                self.configured = Some((width, height));
                self.preference = preference;
                // 新解码器的共享句柄/栅栏与旧实例无关；清掉消费端按句柄缓存的对象。
                zero_copy::invalidate_consumer_cache_for(self.zero_copy_id);
                Ok(())
            }
            Err(err) => {
                if !software {
                    let event = self.health.record_configure_failure(
                        codec,
                        Instant::now(),
                        requested,
                        &err.to_string(),
                    );
                    note_decoder_health_event(codec, event);
                }
                self.decoder = None;
                self.configured = None;
                // 旧解码器随上面 `self.decoder = None` 已销毁（共享句柄关闭）：缓存作废。
                zero_copy::invalidate_consumer_cache_for(self.zero_copy_id);
                Err(RemoteError::Encode(format!(
                    "{} 解码器初始化失败: {err}",
                    codec.label()
                )))
            }
        }
    }

    fn decode(&mut self, data: &[u8]) -> RemoteResult<Option<DecodedVideoFrame>> {
        let codec_label = self.codec.label();
        let health = Arc::clone(&self.health);
        let codec = self.codec;
        // 运行期回退：解码器是按 `GpuShared` 建的，但零拷贝上屏在渲染回调里失败了（导入失败 /
        // 适配器变化等，`report_present_failure` 已锁存）→ 把解码器重建为紧包 NV12，本会话后续
        // 一直走既有 CPU NV12 路径（只重建一次：重建后 output_mode 就是 Nv12）。
        let needs_nv12_fallback = self
            .decoder
            .as_ref()
            .is_some_and(|decoder| decoder.output_mode() == H264OutputMode::GpuShared)
            && !zero_copy::present_enabled();
        if needs_nv12_fallback {
            self.rebuild_nv12_fallback()?;
        }
        let decoder = self
            .decoder
            .as_mut()
            .ok_or_else(|| RemoteError::Encode(format!("{codec_label} 解码器尚未 configure")))?;
        let total_started = Instant::now();
        let frame = match decoder.decode(data) {
            Ok(frame) => frame,
            Err(err) => {
                // 解码器自己报错（控制器会丢弃实例并重建）：按实际通路回填健康表，DXVA 在
                // 时间窗内反复报错会被记为降级，下一次 `configure` 直接走软件解码。
                let backend = if decoder.path() == H264DecodePath::Dxva {
                    DecodeBackend::Dxva
                } else {
                    DecodeBackend::Software
                };
                let event = health.record_decode_failure(codec, Instant::now(), backend);
                note_decoder_health_event(codec, event);
                return Err(RemoteError::Encode(format!(
                    "{codec_label} 解码失败: {err}"
                )));
            }
        };
        let total_ms = elapsed_ms(total_started);
        // 在结束 `decoder` 的可变借用前读出诊断读数、通路名与适配器 LUID。
        let timings = decoder.last_phase_timings();
        let path = decoder.path().as_str();
        let decoder_luid = decoder.gpu_adapter_luid();
        let Some(frame) = frame else {
            // MFT 还在缓冲输入，本帧没有输出；不计数、不打日志。
            return Ok(None);
        };
        self.frames = self.frames.saturating_add(1);
        // 只在前 3 帧与每 120 帧打一条（GUI 日志层会丢弃 tracing 字段，全部内联）。
        // 四段用微秒：回读/转换常在毫秒以下，毫秒取整会把它们全显示成 0。
        if self.frames <= 3 || self.frames.is_multiple_of(120) {
            let DecodePhaseTimings {
                submit_us,
                output_us,
                readback_us,
                color_us,
            } = timings;
            info!(
                "{codec_label} 解码细分 总计={total_ms}ms 送包={submit_us}us 出帧={output_us}us 回读={readback_us}us 转换={color_us}us 尺寸={}x{} path={path}",
                frame.width, frame.height,
            );
        }
        // 零拷贝直出：GpuShared 成功产出时像素留在解码器的共享 BGRA 纹理里。把帧元数据压进
        // 零拷贝收件箱，向上返回「零拷贝占位帧」（`rgba` 空、`nv12: None`）——remote 的
        // `is_surface_frame()` 会把它照常交给 `FrameSink::on_frame`（呈现）或
        // `on_frame_stale`（节流跳过时取走并补发 release），**不需要改 remote**。
        if let Some(gpu) = frame.gpu {
            zero_copy::push(zero_copy::InboxFrame {
                gpu: zero_copy::GpuFrameInfo {
                    width: gpu.width,
                    height: gpu.height,
                    texture_handle: gpu.texture_handle,
                    produce_fence_handle: gpu.produce_fence_handle,
                    produce_value: gpu.produce_value,
                    release_fence_handle: gpu.release_fence_handle,
                    release_value: gpu.release_value,
                    slot: gpu.slot,
                    decoder: self.zero_copy_id,
                },
                decoder: self.zero_copy_id,
                adapter_luid: decoder_luid,
            });
            return Ok(Some(DecodedVideoFrame {
                width: frame.width,
                height: frame.height,
                rgba: Vec::new(),
                nv12: None,
                surface_id: self.zero_copy_id,
            }));
        }
        // 正常路径是 `nv12: Some(..)`、`rgba` 为空；奇数可见区域会被解码器回退成
        // RGBA（`nv12: None`），两者都原样交给引擎。GPU 共享输出降级/软件解码时也是这条
        // CPU 回退路径（`gpu: None, nv12: Some`）。
        let nv12 = frame.nv12.map(|nv12| DecodedNv12 {
            y: nv12.y,
            uv: nv12.uv,
        });
        Ok(Some(DecodedVideoFrame {
            width: frame.width,
            height: frame.height,
            rgba: frame.rgba,
            nv12,
            surface_id: 0,
        }))
    }

    /// 把 MFT 解码的四个子阶段读数原样交给控制器（逐字段映射，micros）。
    ///
    /// 没有解码器实例时返回默认全 0——此时说任何读数都是编的。控制端只在慢帧
    /// 日志里用它，**不参与任何决策**。
    fn last_decode_timings(&self) -> DecodeTimings {
        let Some(decoder) = self.decoder.as_ref() else {
            return DecodeTimings::default();
        };
        let timings = decoder.last_phase_timings();
        DecodeTimings {
            submit_us: timings.submit_us,
            output_us: timings.output_us,
            readback_us: timings.readback_us,
            color_us: timings.color_us,
            ..DecodeTimings::default()
        }
    }
}

/// 探测并构造 Windows 硬件编解码工厂（H.264 与 H.265/HEVC 各一对）。
///
/// 四个字段彼此独立：NVENC/MFT 不可用不影响 MFT 解码声明，H.265 探测失败也不影响
/// H.264。缺失的组合让协商按 H.265 → H.264 → VP9 逐级回退。
///
/// **编码后端在这里不锁定**：NVENC 可用时只代表「该标准值得声明」，具体用 NVENC 还是
/// MFT 由 [`HardwareEncoderFactory::create`] 在会话建立时按采集适配器决定（见
/// [`choose_backend`]）。MFT 探测对 NVENC 可用的机器保持懒加载。
///
/// `probe_decoders = false` 时**连解码器探测一起跳过**（工厂保持 `None`）：解码器只有
/// 控制器会读，而无人值守实例永远不发起控制。探测本身要实例化 `MSH264DecoderMFT`
/// （64×64）与 `MSH265DecoderMFT`（1280×720），Intel 核显上实测分别留下约 23 MB /
/// 34 MB 的驱动侧 working set 且不回收，是实例启动占用的主要来源（见
/// [`super::hardware_factories_with_decoders`]）。编码器探测不受此开关影响——被控端仍
/// 需要 H.264/H.265 编码能力。
#[must_use]
pub fn factories(probe_decoders: bool) -> super::HardwareFactories {
    // 现场诊断开关：怀疑 NVENC/Media Foundation 探测导致启动问题时置 1，
    // 跳过所有硬件探测，数据面完全回退 VP9（GUI 仍应正常启动）。
    if std::env::var_os("RUST_TUNNEL_DISABLE_HWCODEC").is_some() {
        info!("RUST_TUNNEL_DISABLE_HWCODEC 已设置，跳过 NVENC/MFT 探测");
        return super::HardwareFactories::default();
    }
    let mut out = super::HardwareFactories::default();

    // ── H.264 编码器：硬件优先（NVENC / 硬件 MFT），否则回退 Windows 自带软件 H.264 ──
    //
    // 组合工厂（`H264EncoderFactory`）在会话建立时先试硬件工厂，失败或没有硬件时落到
    // 软件 H.264（4:2:0，两端都能硬解）；只有软件 MFT 也没有时才不注入 → 回退 VP9 4:4:4。
    let h264_api = nvenc_supported();
    let h264_hardware = if h264_api.is_some() {
        info!("NVENC H.264 硬件编码已注入（编码后端在会话建立时按采集设备选路）");
        Some(HardwareEncoderFactory::new(h264_api, CodecKind::H264))
    } else if mft_available(CodecKind::H264) {
        info!("Intel/AMD 硬件 MFT H.264 编码已注入");
        Some(HardwareEncoderFactory::new(None, CodecKind::H264))
    } else {
        None
    };
    let h264_software = SoftwareH264EncoderFactory::new();
    // 硬件可用时不额外枚举软件 MFT（组合工厂里软件是会话建立失败时的兜底）；只有没有
    // 硬件时才需要探测软件 H.264 是否可用，来决定是否声明 H.264 能力。
    if h264_hardware.is_some() || SoftwareH264EncoderFactory::probe() {
        if h264_hardware.is_none() {
            info!("没有可用的硬件 H.264 编码器（NVENC/MFT），回退软件 H.264（4:2:0，两端可硬解）");
        }
        out.h264_encoder = Some(Arc::new(H264EncoderFactory::new(
            h264_hardware,
            h264_software,
        )));
    } else {
        info!("没有可用的硬件/软件 H.264 编码器（NVENC/MFT/软件 MFT），回退 VP9");
    }

    // ── H.265 编码器（环境变量或探测失败时保持 None → 协商回退 H.264）──
    if super::h265_disabled_by_env() {
        info!("RUST_TUNNEL_DISABLE_H265 已设置，不声明 H.265 编码能力");
    } else {
        let h265_api = nvenc_hevc_supported();
        if h265_api.is_some() {
            info!("NVENC H.265 硬件编码已注入（编码后端在会话建立时按采集设备选路）");
            out.h265_encoder = Some(Arc::new(HardwareEncoderFactory::new(
                h265_api,
                CodecKind::H265,
            )));
        } else if mft_available(CodecKind::H265) {
            info!("Intel/AMD 硬件 MFT H.265 编码已注入");
            out.h265_encoder = Some(Arc::new(HardwareEncoderFactory::new(None, CodecKind::H265)));
        } else {
            info!("没有可用的硬件 H.265 编码器（NVENC/MFT），协商回退 H.264/VP9");
        }
    }

    // ── 解码器（控制器侧，两侧独立探测）──
    //
    // 实例模式（`probe_decoders == false`）必须**连探测一起**跳过：`H264DecoderFactory::new`
    // / `H265DecoderFactory::new` 会真实创建 MFT 解码器做能力判断，Intel 驱动下这份
    // 内存**丢弃实例后也不回收**，事后再把工厂置 `None` 没有任何效果。
    //
    // GUI 也走 `probe_decoders == false`：解码器改为**惰性**探测（见 [`decoder_factories`] 与
    // `RemoteManagerConfig::lazy_decoder_factories`），第一次真正发起控制会话时才付这份钱。
    if probe_decoders {
        let (h264, h265) = decoder_factories();
        out.h264_decoder = h264;
        out.h265_decoder = h265;
    } else {
        info!("跳过解码器探测（改为首次控制会话时惰性探测）");
    }
    out
}

/// 只探测控制器侧解码器（H.264 / H.265），返回 `(h264, h265)` 工厂对。
///
/// 与 [`factories`] 里的解码器分支是同一套实现，供惰性探测回调单独调用：
/// - `RUST_TUNNEL_DISABLE_HWCODEC` 置位时整体跳过（与工厂入口同一把排障开关）；
/// - `RUST_TUNNEL_DISABLE_H265` 是**整机**的 H.265 kill switch：解码侧也必须一起关掉，
///   否则控制器会照常声明 `CodecOffer.h265`，用户在设置页重新打开偏好后又能协商到 H.265
///   ——那就不是「强制关闭」了。
///
/// 注意每次调用都会真实创建 `MSH264DecoderMFT`（64×64）/ `MSH265DecoderMFT`（1280×720）再
/// 丢弃，Intel 驱动下这份内存不回收；调用方（引擎的 `OnceLock`）保证整个进程只调一次。
#[must_use]
pub fn decoder_factories() -> super::DecoderFactoryPair {
    if std::env::var_os("RUST_TUNNEL_DISABLE_HWCODEC").is_some() {
        info!("RUST_TUNNEL_DISABLE_HWCODEC 已设置，跳过解码器探测");
        return (None, None);
    }
    let h264 = H264DecoderFactory::new()
        .map(|factory| -> Arc<dyn VideoDecoderFactory> { Arc::new(factory) });
    let h265 = if super::h265_disabled_by_env() {
        None
    } else {
        H265DecoderFactory::new()
            .map(|factory| -> Arc<dyn VideoDecoderFactory> { Arc::new(factory) })
    };
    (h264, h265)
}

/// 让进程在 eframe/winit 创建窗口**之前**切到「每显示器 DPI 感知 v2」。
///
/// 只有这样才能让 xcap 的 `DEVMODE` 尺寸、win-video 的 `GetMonitorInfoW`
/// 尺寸与 WGC 的物理像素帧三者一致；否则 150% 缩放的 4K 屏会被报成
/// 2560×1440，采集坐标与输入坐标整体错位。
///
/// 失败（例如 manifest 已设置过、或系统不支持）只记 debug——DPI 感知只能
/// 在进程启动早期设置一次，重复设置返回失败是正常情况。
pub fn enable_per_monitor_dpi_awareness() {
    use windows_sys::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };

    // SAFETY: 传入的是文档定义的进程级 DPI 感知上下文常量；该调用没有
    // 指针参数、也没有额外的前置条件。
    let ok = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    if ok == 0 {
        debug!("SetProcessDpiAwarenessContext(PMv2) 失败（可能已设置过），沿用当前感知级别");
    }
}

#[cfg(test)]
mod tests {
    // 测试代码豁免 panic 风险 lint：断言失败即 panic 是测试的预期行为。
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::{
        can_use_direct_texture, choose_backend, clamp_encode_width, encoder_backend_name,
        mft_backend_name, Backend, H264EncoderFactory, SoftwareH264EncoderFactory,
    };
    use rust_tunnel_win_video::d3d11::{VENDOR_AMD, VENDOR_INTEL, VENDOR_NVIDIA};

    /// 真机对照：采集源 2 秒周期校验的全量枚举路径 vs 缓存的 `HMONITOR` +
    /// `GetMonitorInfoW` 廉价路径（[`super::WinVideoScreen::try_refresh_cached_source`]）。
    ///
    /// 运行方式（需交互式桌面 + GPU）：
    /// `cargo test -p rust-tunnel-client-gui --bin rust-tunnel-client-gui --target x86_64-pc-windows-gnu capture_recheck_cost -- --ignored --nocapture`
    #[test]
    #[ignore = "真机采集源校验开销对照：需交互式桌面与 GPU"]
    fn capture_recheck_cost_is_removed_by_cheap_monitor_check() {
        use rust_tunnel_remote::ScreenSource;
        use std::time::Instant;

        // 每个路径重复的轮数（取均值压低计时噪声）。
        const ROUNDS: u32 = 50;
        let screen = super::WinVideoScreen::new();
        let displays = screen.displays();
        let Some(display) = displays.first() else {
            eprintln!("跳过：未枚举到显示器");
            return;
        };
        let id = display.id;
        // 预热：打开采集源并拿到第一帧（后续只需缓存里有一个有效采集源）。
        let mut warmed = false;
        for _ in 0..20 {
            if screen.capture_gpu(id).is_ok() {
                warmed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if !warmed {
            eprintln!("跳过：当前桌面无法完成 GPU 采集");
            return;
        }
        // 旧路径每次 2 秒校验的开销：xcap 枚举 + 逐字段读几何 + win-video 枚举。
        let t = Instant::now();
        for _ in 0..ROUNDS {
            let monitors = xcap::Monitor::all().unwrap_or_default();
            for monitor in &monitors {
                let _ = (
                    monitor.id(),
                    monitor.x(),
                    monitor.y(),
                    monitor.width(),
                    monitor.height(),
                );
            }
            let _ = super::capture::enumerate_monitors();
        }
        let old_us = t.elapsed().as_micros() / u128::from(ROUNDS);
        // 新路径：锁内用缓存 HMONITOR 调 GetMonitorInfoW（每次走廉价早退分支）。
        let new_us = {
            let Ok(mut guard) = screen.sources.lock() else {
                eprintln!("跳过：采集源锁中毒");
                return;
            };
            if !guard.contains_key(&id) {
                eprintln!("跳过：采集源在测量前已失效");
                return;
            }
            let t = Instant::now();
            for _ in 0..ROUNDS {
                if let Err(err) = screen.try_refresh_cached_source(&mut guard, id) {
                    panic!("缓存存在且显示器未变时应走廉价校验成功：{err}");
                }
            }
            t.elapsed().as_micros() / u128::from(ROUNDS)
        };
        screen.release_capture();
        eprintln!(
            "2 秒周期校验单次开销：旧全量枚举 {old_us} us → 新廉价校验 {new_us} us（加速 {}x）",
            old_us.max(1) / new_us.max(1)
        );
        assert!(
            new_us < old_us.max(1),
            "廉价校验应快于全量枚举（旧 {old_us} us / 新 {new_us} us）"
        );
    }

    /// 低延迟 deferred 收集预算解析：缺省 12 ms、显式 0 关闭、超上限钳到 50 ms、脏值回默认。
    #[test]
    fn deferred_wait_budget_parsing_is_bounded() {
        use super::parse_deferred_wait_ms;
        assert_eq!(parse_deferred_wait_ms(None), 12);
        assert_eq!(parse_deferred_wait_ms(Some("")), 12);
        assert_eq!(parse_deferred_wait_ms(Some("0")), 0);
        assert_eq!(parse_deferred_wait_ms(Some("8")), 8);
        assert_eq!(parse_deferred_wait_ms(Some(" 16 ")), 16);
        assert_eq!(parse_deferred_wait_ms(Some("999")), 50);
        assert_eq!(parse_deferred_wait_ms(Some("abc")), 12);
    }

    /// 采集侧上限的钳制表：只接受 `[1920, 3840]`、结果恒为偶数。
    ///
    /// 钉住两条：① 引擎传的 1920/3840 原样落地（原生选项不被悄悄降级）；
    /// ② 越界/垃圾值被钳到边界且不产生奇数（奇数会让 NV12 色度块错位）。
    #[test]
    fn clamp_encode_width_table() {
        assert_eq!(clamp_encode_width(1920), 1920);
        assert_eq!(clamp_encode_width(3840), 3840);
        assert_eq!(clamp_encode_width(2560), 2560);
        // 低于下界：钳到 1920（0 也不会把画面缩没）。
        assert_eq!(clamp_encode_width(0), 1920);
        assert_eq!(clamp_encode_width(1280), 1920);
        // 高于上界：钳到 3840。
        assert_eq!(clamp_encode_width(7680), 3840);
        assert_eq!(clamp_encode_width(u32::MAX), 3840);
        // 奇数对齐（中间值）。
        assert_eq!(clamp_encode_width(2559), 2558);
        assert_eq!(clamp_encode_width(1921), 1920);
    }

    /// 厂商 × 后端可用性 → 候选序列的完整表格。
    ///
    /// 钉住的**不变量**：
    /// - Intel/AMD 采集设备上，MFT 可用时**绝不能**把 NVENC 排在前面
    ///   （否则混合显卡会退化成跨设备回读，白丢 QSV 零拷贝）；
    /// - NVIDIA 采集设备 / 未知厂商 / 无采集设备（CPU 路径）优先 NVENC；
    /// - NVENC 不可用时必须回退 MFT（且绝不能返回空序列而漏掉 MFT）；
    /// - 两个后端都不可用时返回空序列（`create()` 才不会误报成功）。
    #[test]
    fn choose_backend_table() {
        const NVIDIA: Option<u32> = Some(VENDOR_NVIDIA);
        const INTEL: Option<u32> = Some(VENDOR_INTEL);
        const AMD: Option<u32> = Some(VENDOR_AMD);
        const OTHER: Option<u32> = Some(0x9999);
        const NONE: Option<u32> = None;
        let cases: [(Option<u32>, bool, bool, Vec<Backend>); 14] = [
            // NVIDIA 采集设备：同设备 NVENC 优先，MFT 作兜底。
            (NVIDIA, true, true, vec![Backend::Nvenc, Backend::Mft]),
            (NVIDIA, true, false, vec![Backend::Nvenc]),
            (NVIDIA, false, true, vec![Backend::Mft]),
            // Intel 采集设备：MFT 永远排在 NVENC 前面。
            (INTEL, true, true, vec![Backend::Mft, Backend::Nvenc]),
            (INTEL, true, false, vec![Backend::Nvenc]),
            (INTEL, false, true, vec![Backend::Mft]),
            // AMD 采集设备：MFT 优先（当前是 CPU RGBA 输入，未验证零拷贝）。
            (AMD, true, true, vec![Backend::Mft, Backend::Nvenc]),
            (AMD, false, true, vec![Backend::Mft]),
            // 其它厂商：与无采集设备同规则（NVENC 优先）。
            (OTHER, true, true, vec![Backend::Nvenc, Backend::Mft]),
            (OTHER, false, true, vec![Backend::Mft]),
            // 无采集设备（CPU 路径）：NVENC 优先。
            (NONE, true, true, vec![Backend::Nvenc, Backend::Mft]),
            (NONE, true, false, vec![Backend::Nvenc]),
            (NONE, false, true, vec![Backend::Mft]),
            (NONE, false, false, vec![]),
        ];
        for (vendor, nvenc, mft, expected) in cases {
            assert_eq!(
                choose_backend(vendor, nvenc, mft),
                expected,
                "vendor={vendor:?} nvenc={nvenc} mft={mft}"
            );
        }
    }

    /// 两条最容易被「顺手优化」推翻的不变量，单独钉一遍。
    #[test]
    fn intel_capture_never_prefers_nvenc() {
        for nvenc in [true, false] {
            let order = choose_backend(Some(VENDOR_INTEL), nvenc, true);
            assert_eq!(order.first(), Some(&Backend::Mft), "nvenc={nvenc}");
        }
    }

    /// NVENC 不可用时，只要 MFT 可用就必须有候选（不能因为采集设备是
    /// NVIDIA 就返回空序列）。
    #[test]
    fn mft_is_used_when_nvenc_is_unavailable() {
        for vendor in [
            None,
            Some(VENDOR_NVIDIA),
            Some(VENDOR_INTEL),
            Some(VENDOR_AMD),
            Some(0x9999),
        ] {
            assert_eq!(
                choose_backend(vendor, false, true),
                vec![Backend::Mft],
                "vendor={vendor:?}"
            );
        }
    }

    /// 直通选路的完整表格。
    ///
    /// 钉住的**不变量**：
    /// - 跨设备（混合显卡：采集在 Intel、编码在 NVIDIA）**永远不能**直通——
    ///   NVENC 注册会失败，而失败一次就会把直通永久关掉；
    /// - 尺寸不等（4K 采集封顶到 1920）**永远不能**直通——NVENC 只裁剪不缩放，
    ///   否则画面会被裁成左上角而不是缩放；
    /// - 会话级 `disabled` 一旦置位，即使前面两个条件恢复也不能再直通。
    #[test]
    fn can_use_direct_texture_table() {
        const HD: (u32, u32) = (1920, 1080);
        const UHD: (u32, u32) = (3840, 2160);
        /// `(同设备, 采集尺寸, 编码尺寸, 已禁用, 期望可直通)`。
        type Case = (bool, (u32, u32), (u32, u32), bool, bool);
        let cases: [Case; 8] = [
            // 同设备 + 同尺寸 + 未禁用 → 直通。
            (true, HD, HD, false, true),
            // 4K 纹理 / 1080p 编码：要缩放，只能回读。
            (true, UHD, HD, false, false),
            // 跨设备：注册必失败。
            (false, HD, HD, false, false),
            // 会话级禁用：无论其它条件如何都回读。
            (true, HD, HD, true, false),
            (true, UHD, HD, true, false),
            (false, HD, HD, true, false),
            // 编码器比采集纹理大（不该出现，但不能因此误判成可直通）。
            (true, HD, UHD, false, false),
            // 尺寸与设备同时满足、但禁用标志为真。
            (true, HD, HD, true, false),
        ];
        for (same_device, source, encode, disabled, expected) in cases {
            assert_eq!(
                can_use_direct_texture(same_device, source, encode, disabled),
                expected,
                "same_device={same_device} source={source:?} encode={encode:?} disabled={disabled}"
            );
        }
    }

    /// 禁用标志是单向的：一旦置位，健康条件下也不能重新启用（避免每帧重试）。
    #[test]
    fn direct_texture_stays_disabled_once_flagged() {
        assert!(can_use_direct_texture(
            true,
            (1920, 1080),
            (1920, 1080),
            false
        ));
        assert!(!can_use_direct_texture(
            true,
            (1920, 1080),
            (1920, 1080),
            true
        ));
    }

    /// MFT 后端名的推断表。
    ///
    /// 钉住两条易错点：① 判定必须**大小写不敏感**（MFT 友好名称原样保留厂商大小写）；
    /// ② 认不出时退回 `MFT` 而不是空串——遥测上宁可笼统，也不该让角标显示空白。
    #[test]
    fn mft_backend_name_table() {
        assert_eq!(
            mft_backend_name("Intel® Quick Sync Video H.264 Encoder MFT"),
            "Intel QSV"
        );
        assert_eq!(mft_backend_name("intel hardware encoder"), "Intel QSV");
        assert_eq!(mft_backend_name("Quick Sync H264 Encoder"), "Intel QSV");
        assert_eq!(
            mft_backend_name("AMD H.264 Hardware MFT Encoder"),
            "AMD VCE"
        );
        assert_eq!(mft_backend_name("amd encoder"), "AMD VCE");
        // 认不出 → 中性名，绝不空串。
        assert_eq!(mft_backend_name("（无名称）"), "MFT");
        assert_eq!(mft_backend_name(""), "MFT");
    }

    /// 软件 H.264 的遥测后端名与组合工厂的 codec 声明。
    ///
    /// 钉住两条：① 软件实例（`software = true`）后端名固定 `software-h264`，不受 MFT
    /// 友好名称影响；② 硬件实例仍走原 `mft_backend_name` 推断，不能被误标成软件。
    #[test]
    fn software_h264_backend_name_and_composite_factory_codec() {
        assert_eq!(
            encoder_backend_name("H264 Encoder MFT", true),
            "software-h264"
        );
        assert_eq!(
            encoder_backend_name("Intel QSV H264 Encoder MFT", true),
            "software-h264",
            "software 标志优先于名称推断"
        );
        assert_eq!(
            encoder_backend_name("Intel® Quick Sync Video H.264 Encoder MFT", false),
            "Intel QSV"
        );
        assert_eq!(encoder_backend_name("H264 Encoder MFT", false), "MFT");

        use rust_tunnel_remote::codec::VideoEncoderFactory;
        use rust_tunnel_remote::CodecId;
        let software_only = H264EncoderFactory::new(None, SoftwareH264EncoderFactory::new());
        assert_eq!(software_only.codec(), CodecId::H264);
    }

    /// 真机验证：MFT 编码器**跨会话复用**后，反复建/销不再逐场抬高 working set。
    ///
    /// 这不是纯逻辑测试，需要 Intel/AMD 硬件 MFT，故默认 `#[ignore]`：
    ///
    /// ```text
    /// cargo test --release -p rust-tunnel-client-gui --target x86_64-pc-windows-gnu \
    ///     --bin rust-tunnel-client-gui mft_pool_soak -- --ignored --nocapture
    /// ```
    ///
    /// 判据：第一场之后取基线（此时池里已经有一个实例），再跑 11 场。若复用池失效，
    /// 每场都会新建一个 Intel MFT，实测每场 ~15 MB，11 场至少 +165 MB；这里要求增长
    /// < 16 MB，能明确区分「真复用」与「每场重建」。
    #[test]
    #[ignore = "真机内存验证：需要 Intel/AMD 硬件 MFT；用 --release --ignored 手动跑"]
    fn mft_pool_soak_keeps_working_set_flat() {
        use rust_tunnel_remote::codec::VideoEncoderFactory;
        use rust_tunnel_win_video::codec::CodecKind;
        use std::sync::{Arc, Mutex};

        use super::MftEncoderFactory;
        use crate::remote::encoder_reuse::EncoderPool;

        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_test_writer()
            .try_init();

        let codec = CodecKind::H264;
        if !super::mft_available(codec) {
            eprintln!("跳过：没有可用的硬件 H.264 MFT");
            return;
        }
        let pool = Arc::new(Mutex::new(EncoderPool::new()));
        let factory = MftEncoderFactory {
            codec,
            pool: Some(Arc::clone(&pool)),
        };
        let rgba = vec![96_u8; 1920 * 1080 * 4];
        let mut baseline = 0_usize;
        for cycle in 0..12 {
            let mut encoder = factory
                .create(1920, 1080, 6000, 30)
                .expect("硬件 MFT 应能创建编码器");
            for index in 0..2 {
                let _ = encoder
                    .encode(&rgba, 1920, 1080, index == 0)
                    .expect("硬件 MFT 应能编码");
            }
            // 引擎会话结束时只会 `Drop`；包装器在这里把实例放回池。
            drop(encoder);
            assert!(
                !pool.lock().unwrap().is_empty(),
                "干净用完的实例应回池（第 {} 场）",
                cycle + 1
            );
            if cycle == 0 {
                baseline = crate::mem::snapshot().map_or(0, |snap| snap.working_set);
                eprintln!("第 1 场后基线 working set = {baseline} 字节");
            }
        }
        let after = crate::mem::snapshot().map_or(0, |snap| snap.working_set);
        let growth = after.saturating_sub(baseline);
        eprintln!("12 场后 working set = {after} 字节（相对基线增长 {growth} 字节）");
        assert!(
            growth < 16 * 1024 * 1024,
            "复用池应把 11 场会话的 WS 增长压到 16 MB 内，实际增长 {growth} 字节"
        );
    }

    /// 显示器关屏/断开期间的冻结帧与重建退避（不依赖真实显示器）。
    mod display_loss_recovery {
        use rust_tunnel_remote::{GpuFrame, RawFrame};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        use super::super::{WinVideoScreen, CPU_FRAME_SNAPSHOT_INTERVAL, REOPEN_BACKOFF_MAX};

        struct DummyGpu;
        impl GpuFrame for DummyGpu {
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        fn cpu_frame(width: u32, height: u32, fill: u8) -> RawFrame {
            RawFrame {
                display: 0,
                width,
                height,
                rgba: vec![fill; (width * height * 4) as usize],
                gpu: None,
                changed: true,
                changed_permille: 1000,
            }
        }

        fn gpu_frame(width: u32) -> RawFrame {
            RawFrame {
                display: 0,
                width,
                height: 2,
                rgba: Vec::new(),
                gpu: Some(Arc::new(DummyGpu)),
                changed: true,
                changed_permille: 1000,
            }
        }

        /// 冻结帧必须是上一帧的像素，但 `changed` 清零：编码循环据此跳过本拍，
        /// 控制器画面停在最后一帧而不是持续发同一帧。
        #[test]
        fn stale_frame_freezes_last_pixels_and_clears_changed() {
            let screen = WinVideoScreen::new();
            assert!(screen.stale_frame(1).is_none(), "从未采到帧时没有冻结帧");
            let frame = cpu_frame(2, 2, 7);
            screen.remember_frame(1, &frame);
            let frozen = screen.stale_frame(1).expect("应能取到冻结帧");
            assert_eq!(frozen.rgba, frame.rgba);
            assert_eq!(frozen.width, 2);
            assert_eq!(frozen.display, 1);
            assert!(!frozen.changed, "冻结帧不得触发编码");
            assert_eq!(frozen.changed_permille, 0);
            assert!(screen.stale_frame(2).is_none(), "别的显示器不应串帧");
        }

        /// GPU 帧克隆只增引用，每拍都刷新快照；CPU 帧克隆会复制整块 rgba，
        /// 在快照间隔内不得重复拷贝（否则正常采集路径白付一次大内存拷贝）。
        #[test]
        fn gpu_snapshots_refresh_every_frame_cpu_is_throttled() {
            let screen = WinVideoScreen::new();
            screen.remember_frame(1, &gpu_frame(10));
            screen.remember_frame(1, &gpu_frame(20));
            assert_eq!(screen.stale_frame(1).expect("冻结帧").width, 20);

            screen.remember_frame(2, &cpu_frame(2, 2, 7));
            screen.remember_frame(2, &cpu_frame(2, 2, 9));
            let frozen = screen.stale_frame(2).expect("冻结帧");
            assert_eq!(frozen.rgba[0], 7, "快照间隔内的 CPU 帧不应重复拷贝");
            // 快照过期后应刷新到最新帧。
            {
                let mut frames = screen.last_frames.lock().expect("锁");
                let (at, _) = frames.get_mut(&2).expect("已有快照");
                *at = Instant::now()
                    .checked_sub(CPU_FRAME_SNAPSHOT_INTERVAL + Duration::from_millis(1))
                    .expect("时钟足够新");
            }
            screen.remember_frame(2, &cpu_frame(2, 2, 9));
            assert_eq!(screen.stale_frame(2).expect("冻结帧").rgba[0], 9);
        }

        /// 重建退避：失败后立即禁止重开，到期后放行；连续失败指数增长但封顶；
        /// 成功（清除）后立刻恢复可重开。
        #[test]
        fn reopen_backoff_grows_caps_and_clears() {
            let screen = WinVideoScreen::new();
            let display = 7;
            assert!(screen.reopen_allowed(display), "初始应允许打开");
            screen.note_reopen_failure(display);
            assert!(!screen.reopen_allowed(display), "失败后应进入退避");
            assert_eq!(
                screen
                    .reopen
                    .lock()
                    .expect("锁")
                    .get(&display)
                    .map(|s| s.failures),
                Some(1)
            );
            for _ in 0..10 {
                {
                    let mut map = screen.reopen.lock().expect("锁");
                    let state = map.get_mut(&display).expect("已有退避");
                    state.retry_at = Instant::now()
                        .checked_sub(Duration::from_millis(1))
                        .expect("时钟足够新");
                }
                screen.note_reopen_failure(display);
            }
            let map = screen.reopen.lock().expect("锁");
            let state = map.get(&display).expect("已有退避");
            assert_eq!(state.failures, 11);
            let remaining = state.retry_at.saturating_duration_since(Instant::now());
            assert!(
                remaining <= REOPEN_BACKOFF_MAX,
                "退避不得超过上限（实际剩余 {remaining:?}）"
            );
            drop(map);
            screen.clear_reopen_failure(display);
            assert!(screen.reopen_allowed(display), "清除退避后应恢复可重开");
        }
    }

    /// 真机验证：`NvencAdapter` 的 deferred 两段式流水——连续提交多帧后按提交顺序取回，
    /// 输出非空、`force_keyframe` 生效、在飞计数归零。无 NVENC / 异步未启用时跳过。
    ///
    /// ```text
    /// cargo test -p rust-tunnel-client-gui --target x86_64-pc-windows-gnu nvenc_adapter_deferred -- --nocapture
    /// ```
    #[test]
    fn nvenc_adapter_deferred_pipeline_roundtrips_on_real_hardware() {
        use std::collections::VecDeque;
        use std::sync::Arc;
        use std::time::Duration;

        use rust_tunnel_remote::codec::{DeferredCollect, VideoEncoderApi};
        use rust_tunnel_remote::{EncodedVideo, RawFrame};
        use rust_tunnel_win_video::capture::BgraReadback;
        use rust_tunnel_win_video::codec::CodecKind;
        use rust_tunnel_win_video::d3d11;
        use rust_tunnel_win_video::nvenc::{EncoderConfig, InputFormat, NvencEncoder};

        use super::NvencAdapter;

        let Some(api) = super::nvenc_api() else {
            eprintln!("跳过：未找到 NVENC");
            return;
        };
        let device = match d3d11::create_nvidia() {
            Ok(device) => Arc::new(device),
            Err(err) => {
                eprintln!("跳过：创建 NVIDIA D3D11 设备失败: {err}");
                return;
            }
        };
        const WIDTH: u32 = 640;
        const HEIGHT: u32 = 360;
        let config = EncoderConfig::new(WIDTH, HEIGHT, 30, 4000)
            .expect("编码参数合法")
            .with_input_format(InputFormat::Bgra)
            .with_codec(CodecKind::H264);
        let encoder = match NvencEncoder::new(api.0, device, config) {
            Ok(encoder) => encoder,
            Err(err) => {
                eprintln!("跳过：NVENC 会话创建失败: {err}");
                return;
            }
        };
        let mut adapter = NvencAdapter {
            encoder,
            readback: BgraReadback::new(),
            scaler: None,
            scaler_unavailable: false,
            zero_copy_disabled: false,
            zero_copy_logged: false,
            deferred_queue: VecDeque::new(),
            collect_failures: 0,
        };
        if !adapter.supports_deferred_output() {
            eprintln!("跳过：NVENC 异步编码未启用（同步回退路径）");
            return;
        }
        let frame = |shade: u8| RawFrame {
            display: 0,
            width: WIDTH,
            height: HEIGHT,
            rgba: [shade, 0x40, 0x80, 0xff].repeat((WIDTH * HEIGHT) as usize),
            gpu: None,
            changed: true,
            changed_permille: 1000,
        };
        let collect = |adapter: &mut NvencAdapter| -> EncodedVideo {
            match adapter
                .deferred_collect(Duration::from_millis(500))
                .expect("异步收集不应失败")
            {
                DeferredCollect::Ready(video) => video,
                DeferredCollect::Pending => panic!("500ms 内应产出编码输出"),
            }
        };
        // 连投 3 帧（在飞上限内）后按提交顺序逐个取回。
        for (i, shade) in [10u8, 20, 30].into_iter().enumerate() {
            adapter
                .deferred_submit(&frame(shade), i == 0)
                .expect("提交异步帧");
        }
        assert_eq!(adapter.deferred_pending(), 3);
        let first = collect(&mut adapter);
        assert!(first.keyframe, "强制关键帧的首帧输出必须是关键帧");
        assert!(!first.is_empty(), "首帧应有码流");
        let second = collect(&mut adapter);
        assert!(!second.keyframe, "未强制的后续帧不应是关键帧");
        assert!(!second.is_empty(), "第二帧应有码流");
        let third = collect(&mut adapter);
        assert!(!third.is_empty(), "第三帧应有码流");
        assert_eq!(adapter.deferred_pending(), 0);
        // 再走一轮「提交本帧」并取回，确认流水队列可复用。
        adapter
            .deferred_submit(&frame(40), false)
            .expect("提交第四帧");
        let fourth = collect(&mut adapter);
        assert!(!fourth.keyframe);
        assert!(!fourth.is_empty());
        assert_eq!(adapter.deferred_pending(), 0);
        eprintln!("NVENC 适配器 deferred 真机流水通过：4 帧按序取回");
    }

    /// 真机验证：4K 采集 → 1080p 编码的**多缓冲（ring=3）+ NVENC 异步**缩放直通。
    ///
    /// 覆盖：① 连续提交 3 帧不 collect——必须走异步提交（引擎在飞 3 帧、队列全是持有
    /// `scaled_slot` 的 `Async`，而不是旧同步路径的 `Ready`），随后按序取回、软件解码
    /// 校验 1920×1080 与每帧颜色顺序；② 连续提交 4 帧（>ring）覆盖 slot0 复用——复用前
    /// 先收最老帧成 `Ready` 且不覆盖在飞纹理、4 帧全部按序取回、首帧颜色正确；③ 混合
    /// 缩放帧与同尺寸直通帧，顺序与颜色均正确。无 NVENC/异步未启用时跳过。
    ///
    /// ```text
    /// cargo test -p rust-tunnel-client-gui --target x86_64-pc-windows-gnu nvenc_adapter_scaled_ring -- --nocapture
    /// ```
    #[test]
    fn nvenc_adapter_scaled_ring_async_pipeline_on_real_hardware() {
        use std::collections::VecDeque;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        use rust_tunnel_remote::codec::{DeferredCollect, VideoEncoderApi};
        use rust_tunnel_remote::RawFrame;
        use rust_tunnel_win_video::capture::{BgraReadback, CapturedTexture};
        use rust_tunnel_win_video::codec::CodecKind;
        use rust_tunnel_win_video::d3d11;
        use rust_tunnel_win_video::decode::{DecodedH264Frame, MfVideoDecoder};
        use rust_tunnel_win_video::nvenc::{EncoderConfig, InputFormat, NvencEncoder};
        use rust_tunnel_win_video::scale::{create_bgra_texture, update_bgra_texture};

        use super::{NvencAdapter, PendingOut, WinGpuFrame};

        /// 解码画面中心像素应以 `dominant` 通道（RGBA 序：0=R、1=G、2=B）为主。
        fn assert_dominant(frame: &DecodedH264Frame, dominant: usize, what: &str) {
            assert_eq!(
                frame.rgba.len(),
                (frame.width * frame.height * 4) as usize,
                "{what}: 解码 RGBA 长度不符"
            );
            let x = frame.width / 2;
            let y = frame.height / 2;
            let offset = ((y * frame.width + x) * 4) as usize;
            let px = &frame.rgba[offset..offset + 4];
            let channels = [i32::from(px[0]), i32::from(px[1]), i32::from(px[2])];
            let other_max = channels
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != dominant)
                .map(|(_, value)| *value)
                .max()
                .unwrap_or(0);
            assert!(
                channels[dominant] > other_max + 30,
                "{what}: 中心像素 RGBA {px:?} 应以通道 {dominant} 为主"
            );
        }

        const SOURCE_W: u32 = 3840;
        const SOURCE_H: u32 = 2160;
        const OUT_W: u32 = 1920;
        const OUT_H: u32 = 1080;

        let Some(api) = super::nvenc_api() else {
            eprintln!("跳过：未找到 NVENC");
            return;
        };
        let device = match d3d11::create_nvidia() {
            Ok(device) => Arc::new(device),
            Err(err) => {
                eprintln!("跳过：创建 NVIDIA D3D11 设备失败: {err}");
                return;
            }
        };
        let config = EncoderConfig::new(OUT_W, OUT_H, 30, 6000)
            .expect("编码参数合法")
            .with_input_format(InputFormat::Bgra)
            .with_codec(CodecKind::H264);
        let encoder = match NvencEncoder::new(api.0, Arc::clone(&device), config) {
            Ok(encoder) => encoder,
            Err(err) => {
                eprintln!("跳过：NVENC 会话创建失败: {err}");
                return;
            }
        };
        let mut adapter = NvencAdapter {
            encoder,
            readback: BgraReadback::new(),
            scaler: None,
            scaler_unavailable: false,
            zero_copy_disabled: false,
            zero_copy_logged: false,
            deferred_queue: VecDeque::new(),
            collect_failures: 0,
        };
        if !adapter.supports_deferred_output() {
            eprintln!("跳过：NVENC 异步编码未启用（同步回退路径）");
            return;
        }

        let started = Instant::now();
        let solid = |width: u32, height: u32, color: [u8; 4]| {
            color.repeat((width as usize) * (height as usize))
        };
        // 4K 源纹理（复用一个对象，每帧 UpdateSubresource 换色：同一立即上下文里排在
        // 前一帧 Blt 之后，顺序安全）。
        let tex_4k = create_bgra_texture(
            &device,
            SOURCE_W,
            SOURCE_H,
            &solid(SOURCE_W, SOURCE_H, [0x20, 0x30, 0xE0, 0xFF]),
        )
        .expect("创建 4K 源纹理应成功");
        // 抓取一个 4K GPU 帧（`WinGpuFrame` 的采集纹理）；每次提交重建包装以拿到独立 Arc。
        macro_rules! frame_of {
            ($texture:expr, $sw:expr, $sh:expr) => {
                RawFrame {
                    display: 0,
                    width: OUT_W,
                    height: OUT_H,
                    rgba: Vec::new(),
                    gpu: Some(Arc::new(WinGpuFrame {
                        texture: CapturedTexture::from_texture(
                            Arc::clone(&device),
                            $texture.clone(),
                            0,
                            $sw,
                            $sh,
                        ),
                        source_width: $sw,
                        source_height: $sh,
                    })),
                    changed: true,
                    changed_permille: 1000,
                }
            };
        }
        let submit_scaled = |adapter: &mut NvencAdapter, color: [u8; 4], force_keyframe: bool| {
            update_bgra_texture(
                &device,
                &tex_4k,
                SOURCE_W,
                SOURCE_H,
                &solid(SOURCE_W, SOURCE_H, color),
            )
            .expect("上传 4K 帧像素应成功");
            adapter
                .deferred_submit(&frame_of!(tex_4k, SOURCE_W, SOURCE_H), force_keyframe)
                .unwrap_or_else(|err| panic!("提交 4K 缩放帧失败: {err}"));
            assert!(
                !adapter.zero_copy_disabled,
                "缩放直通不应被禁用（应继续走 GPU 缩放零拷贝）"
            );
        };
        let collect_video = |adapter: &mut NvencAdapter| match adapter
            .deferred_collect(Duration::from_millis(1000))
            .expect("异步收集不应失败")
        {
            DeferredCollect::Ready(video) => video,
            DeferredCollect::Pending => panic!("1000ms 内应产出编码输出"),
        };

        // ── 场景 ①：连续 3 帧（ring 容量）不 collect，验证异步提交与顺序/颜色 ──
        // BGRA 输入颜色：帧 0 红、帧 1 绿、帧 2 蓝（解码后 RGBA 分别以 R/G/B 为主）。
        for (i, color) in [
            [0x20, 0x30, 0xE0, 0xFF],
            [0x20, 0xE0, 0x30, 0xFF],
            [0xE0, 0x20, 0x30, 0xFF],
        ]
        .into_iter()
        .enumerate()
        {
            submit_scaled(&mut adapter, color, i == 0);
        }
        assert!(adapter.scaler.is_some(), "应已创建 pooled GPU 缩放器");
        assert!(adapter.zero_copy_logged, "缩放直通首次成功应打日志标记");
        assert_eq!(adapter.deferred_pending(), 3);
        let slots: Vec<Option<u8>> = adapter
            .deferred_queue
            .iter()
            .map(|out| match out {
                PendingOut::Async { scaled_slot, .. } => *scaled_slot,
                PendingOut::Ready(_) => {
                    panic!("缩放直通应走异步提交，队列不应是同步 Ready 条目")
                }
            })
            .collect();
        assert_eq!(
            slots,
            vec![Some(0), Some(1), Some(2)],
            "3 帧应轮转使用输出环 slot 0/1/2"
        );
        let stats = adapter.encoder.async_stats();
        assert!(stats.async_enabled);
        assert_eq!(
            stats.in_flight, 3,
            "3 张缩放输出纹理应同时在飞（旧同步路径 in_flight 应为 0）"
        );
        assert_eq!(stats.pending, 3);
        let mut videos = Vec::with_capacity(3);
        for k in 0..3 {
            videos.push(collect_video(&mut adapter));
            assert_eq!(adapter.deferred_pending(), 2 - k);
        }
        assert!(videos[0].keyframe, "强制的首帧必须关键帧");
        assert!(!videos[1].keyframe && !videos[2].keyframe);
        assert!(videos.iter().all(|video| !video.is_empty()));
        let mut decoder = MfVideoDecoder::new_software(OUT_W, OUT_H)
            .expect("系统 H.264 软件解码器（MSH264DecoderMFT）应可用");
        for (i, video) in videos.iter().enumerate() {
            let decoded = decoder
                .decode(&video.data)
                .unwrap_or_else(|err| panic!("解码第 {i} 帧失败: {err}"))
                .unwrap_or_else(|| panic!("第 {i} 帧未产出解码画面"));
            assert_eq!(
                (decoded.width, decoded.height),
                (OUT_W, OUT_H),
                "第 {i} 帧解码尺寸应为编码尺寸 1920x1080"
            );
            assert_dominant(&decoded, i, &format!("场景①第 {i} 帧"));
        }

        // ── 场景 ②：连续 4 帧（> ring=3）覆盖 slot0 复用 ──
        // 第 4 次提交前必须先把占用 slot0 的最老帧收成 Ready，再 Blt/异步提交；
        // 4 帧全部按序取回，首帧（蓝色）解码正确=未被后续 Blt 覆盖。
        for (i, color) in [
            [0xD0, 0x40, 0x40, 0xFF],
            [0x20, 0xD0, 0x40, 0xFF],
            [0xD0, 0x20, 0x40, 0xFF],
            [0x40, 0xD0, 0x20, 0xFF],
        ]
        .into_iter()
        .enumerate()
        {
            submit_scaled(&mut adapter, color, i == 0);
        }
        assert_eq!(adapter.deferred_pending(), 4);
        assert!(
            matches!(adapter.deferred_queue.front(), Some(PendingOut::Ready(_))),
            "复用 slot0 前应先收下最老帧成 Ready，再提交第 4 帧"
        );
        let queued_slots: Vec<Option<u8>> = adapter
            .deferred_queue
            .iter()
            .skip(1)
            .map(|out| match out {
                PendingOut::Async { scaled_slot, .. } => *scaled_slot,
                PendingOut::Ready(_) => panic!("收下的旧帧之后不应再出现同步 Ready 条目"),
            })
            .collect();
        assert_eq!(
            queued_slots,
            vec![Some(1), Some(2), Some(0)],
            "slot0 复用的帧已在飞，后续应继续轮转 slot1/2/0"
        );
        let stats = adapter.encoder.async_stats();
        assert_eq!(stats.in_flight, 3, "提前收下 1 帧后仍有 3 帧在飞");
        assert_eq!(stats.pending, 3);
        let mut reused = Vec::with_capacity(4);
        for k in 0..4 {
            reused.push(collect_video(&mut adapter));
            assert_eq!(adapter.deferred_pending(), 3 - k);
        }
        assert!(reused[0].keyframe, "场景②首帧必须关键帧");
        assert!(reused.iter().all(|video| !video.is_empty()));
        assert_eq!(adapter.encoder.async_stats().in_flight, 0);
        let mut decoder2 =
            MfVideoDecoder::new_software(OUT_W, OUT_H).expect("系统 H.264 软件解码器应可用");
        let first = decoder2
            .decode(&reused[0].data)
            .expect("解码场景②首帧失败")
            .expect("场景②首帧应有画面");
        assert_eq!((first.width, first.height), (OUT_W, OUT_H));
        assert_dominant(&first, 2, "场景②复用 slot0 后的首帧（蓝）");

        // ── 场景 03：混合缩放帧（slot1 绿） + 同尺寸直通帧（红） + 缩放帧（slot2 蓝）──
        let tex_1080 = create_bgra_texture(
            &device,
            OUT_W,
            OUT_H,
            &solid(OUT_W, OUT_H, [0x20, 0x30, 0xE0, 0xFF]),
        )
        .expect("创建 1080p 同尺寸直通纹理应成功");
        submit_scaled(&mut adapter, [0x20, 0xE0, 0x30, 0xFF], true);
        adapter
            .deferred_submit(&frame_of!(tex_1080, OUT_W, OUT_H), false)
            .expect("提交同尺寸直通帧应成功");
        submit_scaled(&mut adapter, [0xE0, 0x20, 0x30, 0xFF], false);
        assert_eq!(adapter.deferred_pending(), 3);
        let mixed_slots: Vec<Option<u8>> = adapter
            .deferred_queue
            .iter()
            .map(|out| match out {
                PendingOut::Async { scaled_slot, .. } => *scaled_slot,
                PendingOut::Ready(_) => panic!("混合路径都应走异步提交"),
            })
            .collect();
        assert_eq!(
            mixed_slots,
            vec![Some(1), None, Some(2)],
            "混合队列：缩放 slot1、同尺寸直通(None)、缩放 slot2"
        );
        assert_eq!(adapter.encoder.async_stats().in_flight, 3);
        let mut mixed = Vec::with_capacity(3);
        for k in 0..3 {
            mixed.push(collect_video(&mut adapter));
            assert_eq!(adapter.deferred_pending(), 2 - k);
        }
        assert!(mixed[0].keyframe && !mixed[1].keyframe && !mixed[2].keyframe);
        let mut decoder3 =
            MfVideoDecoder::new_software(OUT_W, OUT_H).expect("系统 H.264 软件解码器应可用");
        for (i, video) in mixed.iter().enumerate() {
            let decoded = decoder3
                .decode(&video.data)
                .unwrap_or_else(|err| panic!("解码混合第 {i} 帧失败: {err}"))
                .unwrap_or_else(|| panic!("混合第 {i} 帧未产出解码画面"));
            assert_eq!((decoded.width, decoded.height), (OUT_W, OUT_H));
            assert_dominant(&decoded, [1usize, 0, 2][i], &format!("场景③第 {i} 帧"));
        }
        assert!(!adapter.zero_copy_disabled, "全程不应回退关闭纹理直通");
        assert_eq!(adapter.deferred_pending(), 0);
        assert_eq!(adapter.encoder.async_stats().in_flight, 0);
        eprintln!(
            "NVENC 适配器 4K→1080p 缩放直通 ring=3 异步真机测试通过：10 帧（3 异步在飞/4 复用 slot0/3 混合）软件解码颜色与顺序全对，耗时 {:?}",
            started.elapsed()
        );
    }
}
