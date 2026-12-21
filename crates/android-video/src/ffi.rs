//! Android NDK **MediaCodec** 裸 FFI 绑定与解码引擎（仅 `target_os = "android"` 编译）。
//!
//! 本模块手写 `extern "C"` 绑定（不引入 bindgen），直接链接系统库 `libmediandk.so`。
//! 只用 **API 21** 起就存在的符号，确保 `--platform 21` 的最低设备也能跑。
//!
//! # 输出通路：双通路（Surface 默认 / ByteBuffer 回退）
//!
//! - **Surface 零拷贝（默认）**：`create_codec` 从 [`DecoderSurface`] 借一份渲染线程创建
//!   的 `ANativeWindow*`，`configure` 时传给 MediaCodec；输出经
//!   `releaseOutputBuffer(index, true)` 直接进 `SurfaceTexture`（OES 纹理）。
//!   解码任务只产出**哨兵帧** `DecodedVideoFrame { width, height, rgba: [], nv12: None }`，
//!   通知渲染线程取帧；真正的像素由 GL 消费。Surface 模式受渲染信用闸门约束
//!   （[`DecoderSurface::acquire_credit`] / [`CREDIT_WAIT`]），超时则
//!   `releaseOutputBuffer(index, false)` 丢弃该输出帧（不产哨兵帧、不请求关键帧）。
//! - **ByteBuffer 回退**：开关关闭、槽位为空、或 Surface configure/start 失败时，
//!   `configure` 的 surface 传 null，引擎把解码结果读回 CPU 的**紧包 NV12**
//!   （[`rust_tunnel_remote::screen::DecodedNv12`]）。与改造前行为逐字节等价。
//!
//! 通路切换在每个 `decode()` 入口由 `check_output_epoch` 检查（开关翻转 / Surface
//! 代次变化或窗口被卸下），需要切换时拆掉当前解码器并报错，复用控制器既有的
//! 「解码失败 → 重建 + 关键帧」恢复路径。
//!
//! # 关于 `AMediaCodec_getOutputImage`
//!
//! NDK 的 `NdkMediaCodec.h` **没有**声明 `AMediaCodec_getOutputImage`（本机 NDK r29
//! 的 `libmediandk.so` 桩里也没有该符号），所以无法链接该函数。ByteBuffer 回退通路
//! 走 `AMediaCodec_getOutputBuffer` + 输出格式里的 `color-format` 解释平面布局：
//! `21`（NV12）/ `0x7F420888`（Flexible，按 NV12 处理）/ `19`（I420，交织成 NV12）。
//!
//! # 线程
//!
//! `AMediaCodec` 句柄不是 `Send`；本类型用 [`unsafe impl Send`] 包装，约定由控制器的
//! **单个** `spawn_blocking` 解码任务独占持有（`VideoDecoderApi` 只要求 `Send`，不要求
//! `Sync`），与 `win-video` 的 MFT 解码器同一套约定。

use crate::nal::{self, Syntax};
use crate::nv12::{self, ColorFormat};
use crate::surface::{surface_decode_enabled, DecoderSurface, SurfaceTarget, CREDIT_WAIT};
use rust_tunnel_remote::codec::DecodeTimings;
use rust_tunnel_remote::screen::{DecodedNv12, DecoderInfo};
use rust_tunnel_remote::{DecodedVideoFrame, RemoteError, RemoteResult};
use std::ffi::{c_char, c_int, c_void};
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// `AMEDIA_OK`。
const AMEDIA_OK: c_int = 0;
/// `AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED`。
const INFO_OUTPUT_BUFFERS_CHANGED: isize = -3;
/// `AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED`。
const INFO_OUTPUT_FORMAT_CHANGED: isize = -2;
/// `AMEDIACODEC_INFO_TRY_AGAIN_LATER`。
const INFO_TRY_AGAIN_LATER: isize = -1;
/// `AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG`。
const BUFFER_FLAG_CODEC_CONFIG: u32 = 2;
/// `AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM`。
const BUFFER_FLAG_END_OF_STREAM: u32 = 4;

/// 单次 `dequeue*` 的等待上限（微秒）。
const DEQUEUE_TIMEOUT_US: i64 = 10_000;
/// 等**本帧**解码输出的最长等待（微秒）；拿到输出后的排空一律不再等。
///
/// 不能用 [`DEQUEUE_TIMEOUT_US`] 的 10 ms 当「本帧出图」的等待上限：4K HEVC 的硬件解码
/// 延迟 p50 ≈ 9 ms，抖动时轻松超过 10 ms，超时即返回 `Ok(None)`（这帧不上屏，画面平白
/// 多积一帧）。它和「排空」是两件事：单帧输入只对应单帧输出，拿到一帧后再按 10 ms 去
/// 确认「没有更多」会让每一帧白等一个完整超时周期。
const OUTPUT_WAIT_US: i64 = 20_000;
/// 输入缓冲不可用时最多重试的次数（每次等待 [`DEQUEUE_TIMEOUT_US`]）。
const MAX_INPUT_ATTEMPTS: u32 = 10;
/// `max-input-size`：4 MiB，覆盖 4K IDR（单帧预算约 2 MiB）。
const MAX_INPUT_SIZE: i32 = 4 * 1024 * 1024;

/// `AMediaFormat` 键名（NUL 结尾，直接作为 `*const c_char`）。
const KEY_MIME: &[u8] = b"mime\0";
/// `width` 键。
const KEY_WIDTH: &[u8] = b"width\0";
/// `height` 键。
const KEY_HEIGHT: &[u8] = b"height\0";
/// `color-format` 键。
const KEY_COLOR_FORMAT: &[u8] = b"color-format\0";
/// `color-standard` 键（自声明字节串：`AMEDIAFORMAT_KEY_COLOR_*` 宏是 API 28+ 导出符号，
/// `--platform 21` 链接不到；仅 Surface 模式写入）。
const KEY_COLOR_STANDARD: &[u8] = b"color-standard\0";
/// `color-range` 键（仅 Surface 模式写入）。
const KEY_COLOR_RANGE: &[u8] = b"color-range\0";
/// `color-transfer` 键（仅 Surface 模式写入）。
const KEY_COLOR_TRANSFER: &[u8] = b"color-transfer\0";
/// `color-standard` 取值：BT.709。
const COLOR_STANDARD_BT709: i32 = 1;
/// `color-range` 取值：LIMITED（16-235）。
const COLOR_RANGE_LIMITED: i32 = 1;
/// `color-transfer` 取值：SDR_VIDEO。
const COLOR_TRANSFER_SDR: i32 = 3;
/// `max-input-size` 键。
const KEY_MAX_INPUT_SIZE: &[u8] = b"max-input-size\0";
/// `low-latency` 键（尽力设置，未必被支持）。
const KEY_LOW_LATENCY: &[u8] = b"low-latency\0";
/// `csd-0` 键（参数集）。
const KEY_CSD0: &[u8] = b"csd-0\0";
/// `operating-rate` 键（期望解码帧率，float）：按当前目标帧率（30/60/120）动态填写。
///
/// 部分 SoC 的解码器按该值选择解码性能档位与内部流水线：固定写 60 时，4K 120 档位
/// 会被按 60 fps 档运行（实测单帧解码 p50 从 10.7 ms 降到 …，吞吐不足 120）；必须随
/// 控制器下发的帧率设置更新。
const KEY_OPERATING_RATE: &[u8] = b"operating-rate\0";
/// `priority` 键（int32）：0 = 实时优先级，让解码线程在系统负载下仍按时出帧。
const KEY_PRIORITY: &[u8] = b"priority\0";
/// `stride` 键（输出格式里的行步长）。
const KEY_STRIDE: &[u8] = b"stride\0";
/// `slice-height` 键（输出格式里的切片高度）。
const KEY_SLICE_HEIGHT: &[u8] = b"slice-height\0";

/// 不透明句柄：`AMediaCodec`。
#[repr(C)]
struct AMediaCodec {
    _private: [u8; 0],
}

/// 不透明句柄：`AMediaFormat`。
#[repr(C)]
struct AMediaFormat {
    _private: [u8; 0],
}

/// 不透明句柄：`ANativeWindow`（Surface 模式指向 `SurfaceTexture` 的生产者窗口；
/// ByteBuffer 回退模式传 null）。
#[repr(C)]
struct ANativeWindow {
    _private: [u8; 0],
}

/// 不透明句柄：`AMediaCrypto`（本层恒传 null）。
#[repr(C)]
struct AMediaCrypto {
    _private: [u8; 0],
}

/// `AMediaCodecBufferInfo` 的 C 布局。
#[repr(C)]
#[derive(Default)]
struct AMediaCodecBufferInfo {
    /// 有效数据在输出缓冲里的字节偏移（非负）。
    offset: i32,
    /// 有效数据字节数。
    size: i32,
    /// 展示时间戳（微秒）。
    #[allow(
        dead_code,
        reason = "FFI 布局字段：MediaCodec 写入它，本层只按顺序读帧、不依赖时间戳"
    )]
    presentation_time_us: i64,
    /// `AMEDIACODEC_BUFFER_FLAG_*` 位标志。
    flags: u32,
}

#[link(name = "mediandk")]
extern "C" {
    fn AMediaCodec_createDecoderByType(mime: *const c_char) -> *mut AMediaCodec;
    fn AMediaCodec_delete(codec: *mut AMediaCodec) -> c_int;
    fn AMediaCodec_configure(
        codec: *mut AMediaCodec,
        format: *const AMediaFormat,
        surface: *mut ANativeWindow,
        crypto: *mut AMediaCrypto,
        flags: u32,
    ) -> c_int;
    fn AMediaCodec_start(codec: *mut AMediaCodec) -> c_int;
    fn AMediaCodec_stop(codec: *mut AMediaCodec) -> c_int;
    fn AMediaCodec_getInputBuffer(
        codec: *mut AMediaCodec,
        index: usize,
        out_size: *mut usize,
    ) -> *mut u8;
    fn AMediaCodec_getOutputBuffer(
        codec: *mut AMediaCodec,
        index: usize,
        out_size: *mut usize,
    ) -> *mut u8;
    fn AMediaCodec_dequeueInputBuffer(codec: *mut AMediaCodec, timeout_us: i64) -> isize;
    fn AMediaCodec_queueInputBuffer(
        codec: *mut AMediaCodec,
        index: usize,
        offset: isize,
        size: usize,
        time: u64,
        flags: u32,
    ) -> c_int;
    fn AMediaCodec_dequeueOutputBuffer(
        codec: *mut AMediaCodec,
        info: *mut AMediaCodecBufferInfo,
        timeout_us: i64,
    ) -> isize;
    fn AMediaCodec_getOutputFormat(codec: *mut AMediaCodec) -> *mut AMediaFormat;
    fn AMediaCodec_releaseOutputBuffer(
        codec: *mut AMediaCodec,
        index: usize,
        render: bool,
    ) -> c_int;
    fn AMediaFormat_new() -> *mut AMediaFormat;
    fn AMediaFormat_delete(format: *mut AMediaFormat) -> c_int;
    fn AMediaFormat_setInt32(format: *mut AMediaFormat, name: *const c_char, value: i32);
    fn AMediaFormat_setFloat(format: *mut AMediaFormat, name: *const c_char, value: f32);
    fn AMediaFormat_setString(format: *mut AMediaFormat, name: *const c_char, value: *const c_char);
    fn AMediaFormat_setBuffer(
        format: *mut AMediaFormat,
        name: *const c_char,
        data: *const c_void,
        size: usize,
    );
    fn AMediaFormat_getInt32(format: *mut AMediaFormat, name: *const c_char, out: *mut i32)
        -> bool;
}

/// 探测某语法是否有可用的**硬件**解码器（真的能建出解码器才算）。
#[must_use]
pub(crate) fn probe_available(syntax: Syntax) -> bool {
    let mime = syntax.mime();
    // SAFETY: mime 是 NUL 结尾的静态字节串，满足 createDecoderByType 的 C 字符串契约。
    let codec = unsafe { AMediaCodec_createDecoderByType(mime.as_ptr().cast()) };
    if codec.is_null() {
        return false;
    }
    // SAFETY: codec 由 createDecoderByType 成功返回且未 start，可直接 delete。
    unsafe { AMediaCodec_delete(codec) };
    true
}

/// HEVC 4:4:4 探测码流的编码尺寸（256×256）。
const PROBE_WIDTH: i32 = 256;
/// HEVC 4:4:4 探测码流的编码高度。
const PROBE_HEIGHT: i32 = 256;
/// 探测时单次 `dequeue*` 的等待上限（微秒）。
const PROBE_DEQUEUE_US: i64 = 20_000;
/// 探测解码的总时间预算。
const PROBE_BUDGET: Duration = Duration::from_millis(800);
/// 探测流的帧率声明（仅用于 `operating-rate` 之外的默认节奏，不影响判定）。
const PROBE_FPS: u32 = 30;
/// `COLOR_FormatYUV444Flexible`（4:4:4 灵活布局）。
const COLOR_FORMAT_YUV444_FLEXIBLE: i32 = 0x7F44_4888;
/// `COLOR_FormatYUV444Interleaved`（4:4:4 交织）。
const COLOR_FORMAT_YUV444_INTERLEAVED: i32 = 29;
/// 4:4:4 单帧最小字节数（256×256×3 = 196 608；4:2:0 只有 98 304）。
const PROBE_444_MIN_FRAME_BYTES: i32 = PROBE_WIDTH * PROBE_HEIGHT * 3;

/// 探测本机 MediaCodec 的 HEVC 解码器能否真的解 **4:4:4** 码流。
///
/// 用内置 256×256 HEVC 4:4:4 探测流创建 `video/hevc` 解码器（ByteBuffer 输出，**不设**
/// `color-format`，让解码器按码流自选输出格式），送完 4 个访问单元后在预算内等真实输出：
/// 必须产出一帧非配置输出，且满足「输出格式 `color-format` 是 4:4:4（Flexible/Interleaved）
/// 或输出缓冲达到 4:4:4 的最小帧长」。任何一步失败（无法创建、configure/start 失败、
/// 解码报错、超时、仍是 4:2:0 输出）都返回 `false`，调用方据此不声明 `CodecOffer.h265_444`。
///
/// 保守选择 ByteBuffer 通路：Surface 通路依赖渲染线程创建的 `SurfaceTexture` 窗口，
/// 启动期探测拿不到；探测通过才声明能力，宁缺毋滥。
#[must_use]
pub(crate) fn probe_hevc_444_decode() -> bool {
    let Ok(units) = nal::access_units(crate::HEVC_444_PROBE_STREAM) else {
        return false;
    };
    let Some(first) = units.first() else {
        return false;
    };
    if !nal::has_parameter_sets(first, Syntax::H265) {
        return false;
    }
    let csd = nal::parameter_sets(first, Syntax::H265);
    let mime = Syntax::H265.mime();
    // SAFETY: mime 是 NUL 结尾的静态字节串。
    let codec = unsafe { AMediaCodec_createDecoderByType(mime.as_ptr().cast()) };
    if codec.is_null() {
        return false;
    }
    let started = configure_probe_codec(codec, &csd);
    let ok = started && run_probe_decode(codec, &units);
    // SAFETY: codec 由 createDecoderByType 成功返回；started 时先 stop 再 delete。
    unsafe {
        if started {
            AMediaCodec_stop(codec);
        }
        AMediaCodec_delete(codec);
    }
    ok
}

/// configure + start 探测解码器：ByteBuffer 输出、不写 `color-format`、填 `csd-0`。
fn configure_probe_codec(codec: *mut AMediaCodec, csd: &[u8]) -> bool {
    // SAFETY: AMediaFormat_new 返回新句柄或 null。
    let fmt = unsafe { AMediaFormat_new() };
    if fmt.is_null() {
        return false;
    }
    let mime = Syntax::H265.mime();
    // SAFETY: fmt 有效；键名是 NUL 结尾静态字节串；csd 在调用期间有效。
    unsafe {
        AMediaFormat_setString(fmt, KEY_MIME.as_ptr().cast(), mime.as_ptr().cast());
        AMediaFormat_setInt32(fmt, KEY_WIDTH.as_ptr().cast(), PROBE_WIDTH);
        AMediaFormat_setInt32(fmt, KEY_HEIGHT.as_ptr().cast(), PROBE_HEIGHT);
        AMediaFormat_setInt32(fmt, KEY_MAX_INPUT_SIZE.as_ptr().cast(), MAX_INPUT_SIZE);
        if !csd.is_empty() {
            AMediaFormat_setBuffer(
                fmt,
                KEY_CSD0.as_ptr().cast(),
                csd.as_ptr().cast(),
                csd.len(),
            );
        }
    }
    // SAFETY: codec 有效；surface/crypto 传 null 表示字节缓冲输出、不解密。
    let status = unsafe { AMediaCodec_configure(codec, fmt, ptr::null_mut(), ptr::null_mut(), 0) };
    // SAFETY: fmt 不再使用，必须释放。
    unsafe { AMediaFormat_delete(fmt) };
    if status != AMEDIA_OK {
        return false;
    }
    // SAFETY: codec 已成功 configure。
    unsafe { AMediaCodec_start(codec) == AMEDIA_OK }
}

/// 把探测流送进解码器并等真实输出；成功条件见 [`probe_hevc_444_decode`]。
fn run_probe_decode(codec: *mut AMediaCodec, units: &[Vec<u8>]) -> bool {
    let mut pts = 0u64;
    let frame_step = 1_000_000 / i64::from(PROBE_FPS);
    for unit in units {
        let mut queued = false;
        for _ in 0..MAX_INPUT_ATTEMPTS {
            // SAFETY: codec 有效且已 start。
            let index = unsafe { AMediaCodec_dequeueInputBuffer(codec, PROBE_DEQUEUE_US) };
            if index < 0 {
                continue;
            }
            let Ok(index) = usize::try_from(index) else {
                return false;
            };
            let mut capacity = 0usize;
            // SAFETY: index 来自 dequeueInputBuffer。
            let buffer = unsafe { AMediaCodec_getInputBuffer(codec, index, &raw mut capacity) };
            if buffer.is_null() || unit.len() > capacity {
                return false;
            }
            // SAFETY: buffer 至少可写 capacity 字节，unit 与之不重叠且已校验长度。
            unsafe { ptr::copy_nonoverlapping(unit.as_ptr(), buffer, unit.len()) };
            // SAFETY: index 来自 dequeueInputBuffer；offset 0、size 已校验。
            let status =
                unsafe { AMediaCodec_queueInputBuffer(codec, index, 0, unit.len(), pts, 0) };
            if status != AMEDIA_OK {
                return false;
            }
            pts = pts.saturating_add(u64::try_from(frame_step).unwrap_or(33_333));
            queued = true;
            break;
        }
        if !queued {
            return false;
        }
    }

    let deadline = Instant::now() + PROBE_BUDGET;
    let mut saw_frame = false;
    let mut saw_444 = false;
    while Instant::now() < deadline {
        let mut info = AMediaCodecBufferInfo::default();
        // SAFETY: codec 有效；info 指向本栈帧。
        let index =
            unsafe { AMediaCodec_dequeueOutputBuffer(codec, &raw mut info, PROBE_DEQUEUE_US) };
        if index == INFO_TRY_AGAIN_LATER {
            continue;
        }
        if index == INFO_OUTPUT_FORMAT_CHANGED {
            if probe_output_is_444(codec) {
                saw_444 = true;
            }
            continue;
        }
        if index == INFO_OUTPUT_BUFFERS_CHANGED {
            continue;
        }
        if index < 0 {
            return false;
        }
        let Ok(frame_index) = usize::try_from(index) else {
            return false;
        };
        if info.flags & BUFFER_FLAG_CODEC_CONFIG == 0 && info.size > 0 {
            saw_frame = true;
            if info.size >= PROBE_444_MIN_FRAME_BYTES {
                saw_444 = true;
            }
        }
        // SAFETY: frame_index 来自 dequeueOutputBuffer；探测不上屏，render=false。
        let _ = unsafe { AMediaCodec_releaseOutputBuffer(codec, frame_index, false) };
        if saw_frame && saw_444 {
            return true;
        }
    }
    false
}

/// 读取当前输出格式的 `color-format`，判断是否为 4:4:4 布局。
fn probe_output_is_444(codec: *mut AMediaCodec) -> bool {
    // SAFETY: codec 有效。
    let fmt = unsafe { AMediaCodec_getOutputFormat(codec) };
    if fmt.is_null() {
        return false;
    }
    let mut color = 0i32;
    // SAFETY: fmt 有效；color 指向本栈帧 i32。
    let has_color =
        unsafe { AMediaFormat_getInt32(fmt, KEY_COLOR_FORMAT.as_ptr().cast(), &raw mut color) };
    // SAFETY: fmt 由 getOutputFormat 返回，必须释放。
    unsafe { AMediaFormat_delete(fmt) };
    has_color
        && matches!(
            color,
            COLOR_FORMAT_YUV444_FLEXIBLE | COLOR_FORMAT_YUV444_INTERLEAVED
        )
}

/// 微秒级耗时（饱和到 `u64::MAX`）。
fn elapsed_us(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// 在输入缓冲里取一个可用索引；持续不可用时返回错误。
fn dequeue_input(codec: *mut AMediaCodec) -> RemoteResult<usize> {
    for _ in 0..MAX_INPUT_ATTEMPTS {
        // SAFETY: codec 有效且已 start。
        let index = unsafe { AMediaCodec_dequeueInputBuffer(codec, DEQUEUE_TIMEOUT_US) };
        if index >= 0 {
            return usize::try_from(index)
                .map_err(|_| RemoteError::Encode("MediaCodec 输入缓冲索引非法".to_owned()));
        }
    }
    Err(RemoteError::Encode(
        "MediaCodec 输入缓冲持续不可用".to_owned(),
    ))
}

/// 解码输出通路。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecodeMode {
    /// 字节缓冲输出（CPU 读回紧包 NV12），回退通路。
    ByteBuffer,
    /// Surface 零拷贝输出（解码帧直接进 `SurfaceTexture`，解码任务只产哨兵帧）。
    Surface,
}

/// 当前已创建解码器的输出目标（用于代次校验与 lease 归还）。
struct OutputTarget {
    /// 该解码器实际使用的输出模式。
    mode: DecodeMode,
    /// Surface 模式下借出窗口时的代次；ByteBuffer 模式为 0。
    generation: u64,
    /// Surface 模式借出的窗口引用（独占一份引用）；ByteBuffer 模式为 `None`。
    _window: Option<SurfaceTarget>,
}

/// MediaCodec 解码引擎（惰性创建：`configure` 记尺寸，首次 `decode` 才建解码器）。
pub(crate) struct MediaCodecEngine {
    /// 编码语法。
    syntax: Syntax,
    /// 解码器句柄；null 表示尚未创建或已释放。
    codec: *mut AMediaCodec,
    /// 解码器是否已 `start`（`Drop`/`teardown` 据此决定是否 `stop`）。
    started: bool,
    /// `configure` 记录的编码尺寸。
    size: Option<(u32, u32)>,
    /// 当前输出帧宽度（**逻辑可见像素**，来自 `configure`，补丁/坐标以它为准）。
    fmt_width: usize,
    /// 当前输出帧高度（**逻辑可见像素**，来自 `configure`）。
    fmt_height: usize,
    /// 输出格式上报的缓冲宽度（宏块对齐后可能 >= 逻辑宽度；读平面时用）。
    buf_width: usize,
    /// 输出格式上报的缓冲高度（H.264 常见 1080→1088；读平面/UV 基址时用）。
    buf_height: usize,
    /// 当前输出色度布局。
    color: ColorFormat,
    /// 输出行步长（缺省回退到紧凑宽度）。
    row_stride: Option<usize>,
    /// 输出切片高度（缺省回退到紧凑高度）。
    slice_height: Option<usize>,
    /// 目标帧率（来自控制器 `SetFrameRate`；决定 `operating-rate` 与输入 PTS 步长）。
    fps: u32,
    /// 帧率在解码器运行期间变化、已拆掉旧实例：下一次 `decode` 直接返回错误，交给
    /// 控制器既有的「解码器失败 → 等关键帧重建」路径用新帧率重新 configure。
    fps_changed_reset: bool,
    /// 下一个输入缓冲的展示时间戳（单调递增）。
    next_pts_us: u64,
    /// 上次 `decode` 的子阶段耗时。
    timings: DecodeTimings,
    /// 渲染线程发布的解码输出槽位（`None` 表示只走 ByteBuffer）。
    surface: Option<Arc<DecoderSurface>>,
    /// 当前解码器的输出目标；`None` 表示尚未创建解码器。
    output: Option<OutputTarget>,
    /// 最近一次成功安装的解码器所用输出模式（仅用于 `info()` 名称展示与 `drain` 分叉）。
    mode: DecodeMode,
    /// Surface configure/start 失败后置位：本引擎实例后续只走 ByteBuffer，避免失败循环。
    surface_fallback: bool,
}

// SAFETY: MediaCodec 句柄不是线程安全的。本类型由控制器单个解码任务独占持有
// （`VideoDecoderApi: Send`，不要求 `Sync`），构造后不会跨线程共享，符合该约定。
unsafe impl Send for MediaCodecEngine {}

impl MediaCodecEngine {
    /// 构造一个尚未创建解码器实例的引擎。
    pub(crate) fn new(syntax: Syntax, surface: Option<Arc<DecoderSurface>>) -> Self {
        Self {
            syntax,
            codec: ptr::null_mut(),
            started: false,
            size: None,
            fmt_width: 0,
            fmt_height: 0,
            buf_width: 0,
            buf_height: 0,
            color: ColorFormat::Flexible,
            row_stride: None,
            slice_height: None,
            fps: 60,
            fps_changed_reset: false,
            next_pts_us: 0,
            timings: DecodeTimings::default(),
            surface,
            output: None,
            mode: DecodeMode::ByteBuffer,
            surface_fallback: false,
        }
    }

    /// 更新目标帧率（MediaCodec `operating-rate` 与输入 PTS 步长）。
    ///
    /// 解码器已在运行时帧率变化意味着旧实例按旧档位配置：拆掉它并置重置标志，下一次
    /// `decode` 返回错误让控制器走「等下一张关键帧重建」路径（新实例按新帧率 configure）。
    pub(crate) fn set_frame_rate(&mut self, fps: u32) {
        let fps = fps.clamp(1, 240);
        if fps == self.fps {
            return;
        }
        self.fps = fps;
        if !self.codec.is_null() {
            self.teardown();
            self.fps_changed_reset = true;
        }
    }

    /// 输入 PTS 的步长（微秒）：按目标帧率递增，保证 `pts` 单调且节奏与真实帧率一致。
    fn frame_interval_us(&self) -> u64 {
        1_000_000 / u64::from(self.fps.max(1))
    }

    /// 记录即将解码的编码尺寸；尺寸变化会释放旧实例（下次 `decode` 重建）。
    ///
    /// # Errors
    /// 尺寸为 0 或为奇数（4:2:0 要求偶数）时返回错误。
    pub(crate) fn configure(&mut self, width: u32, height: u32) -> RemoteResult<()> {
        if width == 0 || height == 0 {
            return Err(RemoteError::Encode(format!(
                "{} 解码尺寸非法: {width}x{height}",
                self.syntax.label()
            )));
        }
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(RemoteError::Encode(format!(
                "{} 解码尺寸必须为偶数: {width}x{height}",
                self.syntax.label()
            )));
        }
        if self.size == Some((width, height)) && !self.codec.is_null() {
            return Ok(());
        }
        self.teardown();
        self.size = Some((width, height));
        self.fmt_width = usize::try_from(width).unwrap_or(0);
        self.fmt_height = usize::try_from(height).unwrap_or(0);
        // 输出格式尚未上报时先按紧凑尺寸处理；`refresh_format` 会覆盖。
        self.buf_width = self.fmt_width;
        self.buf_height = self.fmt_height;
        if let Some(surface) = self.surface.as_ref() {
            surface.set_default_size(width, height);
        }
        Ok(())
    }

    /// 解码一批长度前缀拼接的码流，返回**最后**一帧；无输出时 `Ok(None)`。
    ///
    /// # Errors
    /// 尚未 `configure`、码流非法、输出模式/窗口变化、或 MediaCodec 处理失败时返回错误。
    pub(crate) fn decode(&mut self, data: &[u8]) -> RemoteResult<Option<DecodedVideoFrame>> {
        self.timings = DecodeTimings::default();
        if self.fps_changed_reset {
            self.fps_changed_reset = false;
            return Err(RemoteError::Encode(format!(
                "{} 目标帧率变更，重建解码器（operating-rate={}）",
                self.syntax.label(),
                self.fps
            )));
        }
        if data.is_empty() {
            return Ok(None);
        }
        self.check_output_epoch()?;
        let (width, height) = self.size.ok_or_else(|| {
            RemoteError::Encode(format!("{} 解码器尚未 configure", self.syntax.label()))
        })?;
        let units = nal::access_units(data).map_err(|err| {
            RemoteError::Encode(format!("{} 码流解析失败: {err}", self.syntax.label()))
        })?;
        let mut last = None;
        for unit in &units {
            if self.codec.is_null() {
                // 只有首帧确实带参数集时才填 `csd-0`；否则交给 IDR 内联参数集。
                let csd = if nal::has_parameter_sets(unit, self.syntax) {
                    nal::parameter_sets(unit, self.syntax)
                } else {
                    Vec::new()
                };
                self.create_codec(width, height, &csd)?;
            }
            self.submit(unit)?;
            if let Some(frame) = self.drain()? {
                last = Some(frame);
            }
        }
        Ok(last)
    }

    /// 本解码器的遥测信息（名称带当前输出通路，便于真机 logcat 判定）。
    #[must_use]
    pub(crate) fn info(&self) -> DecoderInfo {
        let mode = match self.mode {
            DecodeMode::Surface => "Surface",
            DecodeMode::ByteBuffer => "ByteBuffer",
        };
        DecoderInfo {
            backend: "MediaCodec".to_owned(),
            name: format!("{} (MediaCodec/{mode})", self.syntax.label()),
            adapter: String::new(),
            hardware: true,
        }
    }

    /// 上次 `decode` 的子阶段耗时。
    #[must_use]
    pub(crate) fn timings(&self) -> DecodeTimings {
        self.timings
    }

    /// 校验当前解码器输出目标是否仍与期望一致；不一致则拆掉解码器并报错。
    ///
    /// 触发条件：
    /// - Surface 模式：开关被关闭、已降级、窗口代次变化（被重新 install / uninstall）。
    /// - ByteBuffer 模式：开关打开且未降级、且槽位现在有窗口（例如 `SurfaceTexture`
    ///   晚于首个解码器就绪）→ 升级重建为 Surface；槽位为空则继续留在 ByteBuffer，
    ///   不触发重建循环。
    fn check_output_epoch(&mut self) -> RemoteResult<()> {
        let Some((mode, generation)) = self.output.as_ref().map(|out| (out.mode, out.generation))
        else {
            return Ok(());
        };
        let enabled = surface_decode_enabled();
        let fallback = self.surface_fallback;
        let (has_window, generation_matches) = match self.surface.as_ref() {
            Some(surface) => (surface.has_window(), surface.generation() == generation),
            None => (false, false),
        };
        let rebuild = match mode {
            DecodeMode::Surface => !enabled || fallback || !has_window || !generation_matches,
            DecodeMode::ByteBuffer => enabled && !fallback && has_window,
        };
        if rebuild {
            self.teardown();
            return Err(RemoteError::Encode(format!(
                "{} 解码输出模式/窗口变化，重建解码器",
                self.syntax.label()
            )));
        }
        Ok(())
    }

    /// 创建一个新的 `MediaCodec` 解码器句柄（未 configure）。
    fn spawn_codec(&self) -> RemoteResult<*mut AMediaCodec> {
        let mime = self.syntax.mime();
        // SAFETY: mime 是 NUL 结尾的静态字节串。
        let codec = unsafe { AMediaCodec_createDecoderByType(mime.as_ptr().cast()) };
        if codec.is_null() {
            return Err(RemoteError::Encode(format!(
                "无法创建 MediaCodec {} 解码器",
                self.syntax.label()
            )));
        }
        Ok(codec)
    }

    /// 登记已 configure+start 的解码器及其输出目标。
    fn install_codec(
        &mut self,
        codec: *mut AMediaCodec,
        width: u32,
        height: u32,
        output: OutputTarget,
    ) {
        let mode_label = match output.mode {
            DecodeMode::Surface => "Surface",
            DecodeMode::ByteBuffer => "ByteBuffer",
        };
        tracing::info!(
            "{} 解码输出目标：{mode_label}（{}x{}，generation={}）",
            self.syntax.label(),
            width,
            height,
            output.generation
        );
        self.codec = codec;
        self.started = true;
        self.mode = output.mode;
        self.output = Some(output);
        self.fmt_width = usize::try_from(width).unwrap_or(0);
        self.fmt_height = usize::try_from(height).unwrap_or(0);
        self.color = ColorFormat::Flexible;
        self.row_stride = None;
        self.slice_height = None;
        self.next_pts_us = 0;
    }

    /// 创建并 configure+start 一个解码器；首帧的参数集可选填进 `csd-0`。
    ///
    /// 默认优先 Surface 输出（需要从槽位借到窗口）；Surface configure/start 失败则
    /// 删除并按 ByteBuffer 重建同一引擎，且标记 `surface_fallback` 不再重试 Surface。
    fn create_codec(&mut self, width: u32, height: u32, csd: &[u8]) -> RemoteResult<()> {
        let want_surface = surface_decode_enabled() && !self.surface_fallback;
        let target = if want_surface {
            self.surface
                .as_ref()
                .and_then(|surface| surface.acquire_lease())
        } else {
            None
        };
        if let Some((window, generation)) = target {
            let codec = self.spawn_codec()?;
            match configure_and_start(
                codec,
                self.syntax,
                width,
                height,
                csd,
                Some(window.raw()),
                self.fps,
            ) {
                Ok(()) => {
                    self.install_codec(
                        codec,
                        width,
                        height,
                        OutputTarget {
                            mode: DecodeMode::Surface,
                            generation,
                            _window: Some(window),
                        },
                    );
                    return Ok(());
                }
                Err(err) => {
                    tracing::warn!(
                        "{} Surface 输出 configure 失败，回退 ByteBuffer：{err}",
                        self.syntax.label()
                    );
                    // SAFETY: codec 由 spawn_codec 返回且尚未 start，可直接 delete。
                    unsafe { AMediaCodec_delete(codec) };
                    // 先归还窗口引用再减 lease 计数，避免渲染线程过早回收 SurfaceTexture。
                    drop(window);
                    if let Some(surface) = self.surface.as_ref() {
                        surface.release_lease();
                    }
                    self.surface_fallback = true;
                }
            }
        }
        let codec = self.spawn_codec()?;
        if let Err(err) =
            configure_and_start(codec, self.syntax, width, height, csd, None, self.fps)
        {
            // SAFETY: codec 由 spawn_codec 返回且尚未 start，可直接 delete。
            unsafe { AMediaCodec_delete(codec) };
            return Err(err);
        }
        self.install_codec(
            codec,
            width,
            height,
            OutputTarget {
                mode: DecodeMode::ByteBuffer,
                generation: 0,
                _window: None,
            },
        );
        Ok(())
    }

    /// 把一个 Annex B 访问单元送进解码器。
    fn submit(&mut self, unit: &[u8]) -> RemoteResult<()> {
        let codec = self.codec;
        let index = dequeue_input(codec)?;
        let mut capacity = 0usize;
        // SAFETY: codec 有效且已 start；index 来自 dequeueInputBuffer。
        let buffer = unsafe { AMediaCodec_getInputBuffer(codec, index, &raw mut capacity) };
        if buffer.is_null() {
            return Err(RemoteError::Encode("MediaCodec 返回空输入缓冲".to_owned()));
        }
        if unit.len() > capacity {
            return Err(RemoteError::Encode(format!(
                "访问单元 {} 字节超过输入缓冲容量 {capacity} 字节",
                unit.len()
            )));
        }
        let started = Instant::now();
        // SAFETY: buffer 至少可写 capacity 字节；unit 与之不重叠且 unit.len() <= capacity。
        unsafe { ptr::copy_nonoverlapping(unit.as_ptr(), buffer, unit.len()) };
        self.timings.submit_us = self.timings.submit_us.saturating_add(elapsed_us(started));
        let pts = self.next_pts_us;
        self.next_pts_us = self.next_pts_us.saturating_add(self.frame_interval_us());
        // SAFETY: index 来自 dequeueInputBuffer；offset 0、size 已校验。
        let status = unsafe { AMediaCodec_queueInputBuffer(codec, index, 0, unit.len(), pts, 0) };
        if status != AMEDIA_OK {
            return Err(RemoteError::Encode(format!(
                "MediaCodec queueInputBuffer 失败：status={status}"
            )));
        }
        Ok(())
    }

    /// 排空当前可用的输出帧，返回最后一张。
    #[allow(
        clippy::too_many_lines,
        reason = "Surface/ByteBuffer 双通路的排空与遥测累计在一个循环里，拆分反而割裂状态机"
    )]
    fn drain(&mut self) -> RemoteResult<Option<DecodedVideoFrame>> {
        let codec = self.codec;
        let output_started = Instant::now();
        let mut last = None;
        // 第一轮等本帧出图（[`OUTPUT_WAIT_US`]），**之后排空只做非阻塞轮询**：解码器正常
        // 每帧只产一帧输出，拿到它就已达成目的；继续按 10 ms 等待只会白耗一个超时周期
        // （真机 4K HEVC：9 ms 出图 + 10 ms 空等 = 20 ms/帧，解码上限被砍半）。
        let mut wait_us = OUTPUT_WAIT_US;
        loop {
            let mut info = AMediaCodecBufferInfo::default();
            // SAFETY: codec 有效；info 指向本栈帧。
            let index = unsafe { AMediaCodec_dequeueOutputBuffer(codec, &raw mut info, wait_us) };
            if index == INFO_TRY_AGAIN_LATER {
                break;
            }
            wait_us = 0;
            if index == INFO_OUTPUT_FORMAT_CHANGED {
                self.refresh_format();
                continue;
            }
            if index == INFO_OUTPUT_BUFFERS_CHANGED {
                continue;
            }
            if index < 0 {
                self.timings.output_us = self
                    .timings
                    .output_us
                    .saturating_add(elapsed_us(output_started));
                return Err(RemoteError::Encode(format!(
                    "MediaCodec dequeueOutputBuffer 返回异常状态 {index}"
                )));
            }
            let frame_index = usize::try_from(index)
                .map_err(|_| RemoteError::Encode("MediaCodec 输出缓冲索引非法".to_owned()))?;
            let produced = if self.mode == DecodeMode::Surface {
                // Surface 模式输出缓冲的 size 常为 0，只能按 CODEC_CONFIG 标志判配置缓冲。
                let is_config = info.flags & BUFFER_FLAG_CODEC_CONFIG != 0;
                // 等渲染信用是**背压等待**（渲染线程还没取走上一帧），不是解码算力：
                // 单独累计到 `credit_wait_us`，供控制器从 `decode_ms` 里剔除（见
                // `DecodeTimings::credit_wait_us`）——否则平板渲染节奏慢会被 QoS 误判成
                // 「解码饱和」并主动把帧率乘性打下去。
                let credit_started = Instant::now();
                let credited = if is_config {
                    false
                } else {
                    self.surface
                        .as_ref()
                        .is_some_and(|surface| surface.acquire_credit(CREDIT_WAIT))
                };
                if !is_config {
                    self.timings.credit_wait_us = self
                        .timings
                        .credit_wait_us
                        .saturating_add(elapsed_us(credit_started));
                }
                // SAFETY: frame_index 来自 dequeueOutputBuffer；render=true 时把该输出排进
                // SurfaceTexture 的 BufferQueue（仅在有渲染信用时），否则只归还缓冲不渲染。
                let status =
                    unsafe { AMediaCodec_releaseOutputBuffer(codec, frame_index, credited) };
                if status != AMEDIA_OK {
                    // 已拿到的信用没有对应哨兵帧，归还以免解码器重建后信用卡死在 0。
                    if credited {
                        if let Some(surface) = self.surface.as_ref() {
                            surface.release_credit();
                        }
                    }
                    self.timings.output_us = self
                        .timings
                        .output_us
                        .saturating_add(elapsed_us(output_started));
                    return Err(RemoteError::Encode(format!(
                        "MediaCodec releaseOutputBuffer 失败：status={status}"
                    )));
                }
                if credited {
                    // 哨兵帧：只通知渲染线程取 OES 纹理，不携带像素。
                    Some(DecodedVideoFrame {
                        width: u32::try_from(self.fmt_width).unwrap_or(0),
                        height: u32::try_from(self.fmt_height).unwrap_or(0),
                        rgba: Vec::new(),
                        nv12: None,
                    })
                } else {
                    if !is_config {
                        tracing::trace!("{} 无渲染信用，丢弃 Surface 输出帧", self.syntax.label());
                    }
                    None
                }
            } else {
                let frame = self.take_output(frame_index, &info);
                // SAFETY: frame_index 来自 dequeueOutputBuffer；字节缓冲回退通路不上屏（render=false）。
                unsafe { AMediaCodec_releaseOutputBuffer(codec, frame_index, false) };
                match frame {
                    Ok(Some(frame)) => Some(frame),
                    Ok(None) => None,
                    Err(err) => {
                        self.timings.output_us = self
                            .timings
                            .output_us
                            .saturating_add(elapsed_us(output_started));
                        return Err(err);
                    }
                }
            };
            if produced.is_some() {
                last = produced;
            }
            if info.flags & BUFFER_FLAG_END_OF_STREAM != 0 {
                break;
            }
        }
        self.timings.output_us = self
            .timings
            .output_us
            .saturating_add(elapsed_us(output_started));
        Ok(last)
    }

    /// 把一张输出缓冲读成紧包 NV12（在 `releaseOutputBuffer` 之前调用）。
    fn take_output(
        &mut self,
        index: usize,
        info: &AMediaCodecBufferInfo,
    ) -> RemoteResult<Option<DecodedVideoFrame>> {
        if info.flags & BUFFER_FLAG_CODEC_CONFIG != 0 || info.size <= 0 {
            return Ok(None);
        }
        let offset = usize::try_from(info.offset)
            .map_err(|_| RemoteError::Encode("MediaCodec 输出缓冲偏移为负".to_owned()))?;
        let size = usize::try_from(info.size)
            .map_err(|_| RemoteError::Encode("MediaCodec 输出缓冲长度非法".to_owned()))?;
        let mut capacity = 0usize;
        // SAFETY: codec 有效；index 来自 dequeueOutputBuffer。
        let buffer = unsafe { AMediaCodec_getOutputBuffer(self.codec, index, &raw mut capacity) };
        if buffer.is_null() {
            return Err(RemoteError::Encode("MediaCodec 返回空输出缓冲".to_owned()));
        }
        let end = offset
            .checked_add(size)
            .ok_or_else(|| RemoteError::Encode("MediaCodec 输出缓冲偏移溢出".to_owned()))?;
        if end > capacity {
            return Err(RemoteError::Encode(format!(
                "MediaCodec 输出缓冲越界：offset={offset} size={size} capacity={capacity}"
            )));
        }
        // SAFETY: 已确认 [offset, end) 落在 capacity 内，缓冲在 release 前保持有效。
        let data = unsafe { std::slice::from_raw_parts(buffer.add(offset).cast_const(), size) };
        // 逻辑尺寸（configure）决定输出帧与补丁坐标；缓冲尺寸（输出格式）只用于
        // 读平面。H.264 的 1080 常被解码成 1088（宏块对齐），若把 1088 当成输出高度，
        // 补丁会因「尺寸不符」被整批丢弃、画面永久缺块。
        let geometry = nv12::plane_geometry(
            self.fmt_width,
            self.fmt_height,
            self.buf_width,
            self.buf_height,
            self.row_stride,
            self.slice_height,
        )
        .map_err(|reason| {
            RemoteError::Encode(format!(
                "MediaCodec {} 几何非法（可见 {}x{}，缓冲 {}x{}）: {reason}",
                self.syntax.label(),
                self.fmt_width,
                self.fmt_height,
                self.buf_width,
                self.buf_height
            ))
        })?;
        let color_started = Instant::now();
        let packed = match self.color {
            ColorFormat::Flexible | ColorFormat::SemiPlanar => nv12::pack_nv12(data, geometry),
            ColorFormat::Planar => nv12::pack_i420(data, geometry),
        }
        .map_err(|reason| {
            RemoteError::Encode(format!(
                "MediaCodec {} {} 打包失败: {reason}",
                self.syntax.label(),
                self.color.label()
            ))
        })?;
        self.timings.color_us = self
            .timings
            .color_us
            .saturating_add(elapsed_us(color_started));
        let width = u32::try_from(self.fmt_width)
            .map_err(|_| RemoteError::Encode("解码帧宽超过 u32 上限".to_owned()))?;
        let height = u32::try_from(self.fmt_height)
            .map_err(|_| RemoteError::Encode("解码帧高超过 u32 上限".to_owned()))?;
        Ok(Some(DecodedVideoFrame {
            width,
            height,
            rgba: Vec::new(),
            nv12: Some(DecodedNv12 {
                y: packed.y,
                uv: packed.uv,
            }),
        }))
    }

    /// 读取 `INFO_OUTPUT_FORMAT_CHANGED` 后的实际宽高/色度格式/步长。
    ///
    /// 读不到就沿用旧值（不致命）。
    fn refresh_format(&mut self) {
        // SAFETY: codec 有效。
        let fmt = unsafe { AMediaCodec_getOutputFormat(self.codec) };
        if fmt.is_null() {
            return;
        }
        let mut width = 0i32;
        let mut height = 0i32;
        let mut color = 0i32;
        let mut stride = 0i32;
        let mut slice = 0i32;
        // SAFETY: fmt 有效；各 out 指针指向本栈帧的 i32。
        let has_width =
            unsafe { AMediaFormat_getInt32(fmt, KEY_WIDTH.as_ptr().cast(), &raw mut width) };
        let has_height =
            unsafe { AMediaFormat_getInt32(fmt, KEY_HEIGHT.as_ptr().cast(), &raw mut height) };
        let has_color =
            unsafe { AMediaFormat_getInt32(fmt, KEY_COLOR_FORMAT.as_ptr().cast(), &raw mut color) };
        let has_stride =
            unsafe { AMediaFormat_getInt32(fmt, KEY_STRIDE.as_ptr().cast(), &raw mut stride) };
        let has_slice =
            unsafe { AMediaFormat_getInt32(fmt, KEY_SLICE_HEIGHT.as_ptr().cast(), &raw mut slice) };
        // SAFETY: fmt 由 getOutputFormat 返回，必须释放。
        unsafe { AMediaFormat_delete(fmt) };
        // 只更新**缓冲**尺寸，逻辑尺寸保持 `configure` 的值：解码器上报的
        // width/height 可能是宏块对齐后的（1080→1088），不能让它污染输出帧与补丁坐标。
        if has_width && width > 0 {
            if let Ok(value) = usize::try_from(width) {
                self.buf_width = value;
            }
        }
        if has_height && height > 0 {
            if let Ok(value) = usize::try_from(height) {
                self.buf_height = value;
            }
        }
        if has_color {
            if let Some(format) = ColorFormat::from_i32(color) {
                self.color = format;
            }
        }
        if has_stride && stride > 0 {
            self.row_stride = usize::try_from(stride).ok();
        }
        if has_slice && slice > 0 {
            self.slice_height = usize::try_from(slice).ok();
        }
    }

    /// 释放解码器实例并归还 Surface lease（幂等）。
    fn teardown(&mut self) {
        if !self.codec.is_null() {
            // SAFETY: codec 由本结构独占；started 反映是否已 start。
            unsafe {
                if self.started {
                    AMediaCodec_stop(self.codec);
                }
                AMediaCodec_delete(self.codec);
            }
            self.codec = ptr::null_mut();
        }
        self.started = false;
        if let Some(target) = self.output.take() {
            if target.mode == DecodeMode::Surface {
                // 先释放本层持有的窗口引用，再减 lease 计数（渲染线程据此回收旧 SurfaceTexture）。
                drop(target);
                if let Some(surface) = self.surface.as_ref() {
                    surface.release_lease();
                }
            }
        }
    }
}

impl Drop for MediaCodecEngine {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// configure + start 一个新建的解码器（失败时由调用方 delete）。
///
/// `surface` 为 `Some(window)` 时走 Surface 输出（不设 `color-format`，显式声明
/// BT.709 / LIMITED / SDR 色彩键）；为 `None` 时走 ByteBuffer 回退（键集与改造前一致）。
fn configure_and_start(
    codec: *mut AMediaCodec,
    syntax: Syntax,
    width: u32,
    height: u32,
    csd: &[u8],
    surface: Option<*mut c_void>,
    fps: u32,
) -> RemoteResult<()> {
    let width_i = i32::try_from(width)
        .map_err(|_| RemoteError::Encode("解码宽度超过 i32 上限".to_owned()))?;
    let height_i = i32::try_from(height)
        .map_err(|_| RemoteError::Encode("解码高度超过 i32 上限".to_owned()))?;
    // SAFETY: AMediaFormat_new 返回新句柄或 null。
    let fmt = unsafe { AMediaFormat_new() };
    if fmt.is_null() {
        return Err(RemoteError::Encode(
            "AMediaFormat_new 返回空句柄".to_owned(),
        ));
    }
    let mime = syntax.mime();
    // SAFETY: fmt 有效；所有键名都是 NUL 结尾的静态字节串；csd 在调用期间有效。
    unsafe {
        AMediaFormat_setString(fmt, KEY_MIME.as_ptr().cast(), mime.as_ptr().cast());
        AMediaFormat_setInt32(fmt, KEY_WIDTH.as_ptr().cast(), width_i);
        AMediaFormat_setInt32(fmt, KEY_HEIGHT.as_ptr().cast(), height_i);
        if surface.is_none() {
            // ByteBuffer 回退：键集与改造前逐键一致。
            AMediaFormat_setInt32(
                fmt,
                KEY_COLOR_FORMAT.as_ptr().cast(),
                nv12::COLOR_FORMAT_FLEXIBLE,
            );
        } else {
            // Surface 模式不设 color-format（由 codec 自选 Surface 兼容格式）。
            // 显式声明 BT.709 / LIMITED / SDR：与补丁着色器口径一致，避免 OES 基底与
            // 补丁块出现色差/接缝；设备忽略时无害。
            AMediaFormat_setInt32(
                fmt,
                KEY_COLOR_STANDARD.as_ptr().cast(),
                COLOR_STANDARD_BT709,
            );
            AMediaFormat_setInt32(fmt, KEY_COLOR_RANGE.as_ptr().cast(), COLOR_RANGE_LIMITED);
            AMediaFormat_setInt32(fmt, KEY_COLOR_TRANSFER.as_ptr().cast(), COLOR_TRANSFER_SDR);
        }
        AMediaFormat_setInt32(fmt, KEY_MAX_INPUT_SIZE.as_ptr().cast(), MAX_INPUT_SIZE);
        AMediaFormat_setInt32(fmt, KEY_LOW_LATENCY.as_ptr().cast(), 1);
        // 按目标帧率声明期望节奏 + 实时优先级：不保证被所有解码器接受（不支持时静默忽略），
        // 但 120 档位必须填 120，否则按 60 fps 档调度会让 4K 单帧解码耗时翻倍。
        AMediaFormat_setFloat(
            fmt,
            KEY_OPERATING_RATE.as_ptr().cast(),
            f32::from(u16::try_from(fps.clamp(1, 240)).unwrap_or(120)),
        );
        AMediaFormat_setInt32(fmt, KEY_PRIORITY.as_ptr().cast(), 0);
        if !csd.is_empty() {
            AMediaFormat_setBuffer(
                fmt,
                KEY_CSD0.as_ptr().cast(),
                csd.as_ptr().cast(),
                csd.len(),
            );
        }
    }
    let window = match surface {
        Some(window) => window.cast::<ANativeWindow>(),
        None => ptr::null_mut(),
    };
    // SAFETY: codec 有效；surface 为 null 表示字节缓冲输出，否则为 SurfaceTexture 的
    // ANativeWindow*（configure 内部会自行 retain）；crypto 传 null 表示不解密。
    let status = unsafe { AMediaCodec_configure(codec, fmt, window, ptr::null_mut(), 0) };
    // SAFETY: fmt 不再使用，必须释放。
    unsafe { AMediaFormat_delete(fmt) };
    if status != AMEDIA_OK {
        return Err(RemoteError::Encode(format!(
            "MediaCodec {} configure 失败：status={status}",
            syntax.label()
        )));
    }
    // SAFETY: codec 已成功 configure。
    let started = unsafe { AMediaCodec_start(codec) };
    if started != AMEDIA_OK {
        return Err(RemoteError::Encode(format!(
            "MediaCodec {} start 失败：status={started}",
            syntax.label()
        )));
    }
    Ok(())
}
