//! VP9 4:4:4 编解码封装 + RGBA↔YUV444 转换（远程控制数据面）。
//!
//! # 为什么是 VP9 profile 1
//!
//! 现状 JPEG 本来就是 4:4:4（`image` 0.25 的 `JpegEncoder` 不做色度下采样），所以退回 4:2:0
//! 是相对现状的**退化**。8-bit 4:4:4 在 VP9 里是 profile 1——上游 `shiguredo_libvpx` 表达不了
//! 它，故本仓库 vendor 了该 crate 并打了补丁（见 `vendor/shiguredo_libvpx/src/lib.rs` 的
//! `PATCH:` 注释与 `crates/remote/tests/vendor_patches.rs` 的机械锁）。
//!
//! # 色彩：BT.709 + full range，两端共用同一份常数
//!
//! 编码器显式设 `VP9E_SET_COLOR_SPACE = BT.709` / `VP9E_SET_COLOR_RANGE = Full`（补丁 5），
//! 本模块的转换矩阵与之**严格一致**。这是「画面发灰 / 颜色偏掉」的经典事故点：不设时码流恒为
//! `CS_UNKNOWN(0)` + limited range，第三方解码器只能靠猜。改动其中任何一侧都必须同时改另一侧。
//!
//! # 关键参数（实测依据见计划「阶段 0 实测结论」）
//!
//! - `lag_in_frames = Some(1)`：**必设**。`None` 只是「不覆盖」，libvpx 默认 `g_lag_in_frames
//!   = 25` 会把前 25 帧全缓冲住、一帧都不吐。
//! - `cpu_used = 8`：4K 下唯一能落进 40 ms 预算的设置；本模块默认编码宽度 ≤
//!   [`MAX_ENCODE_WIDTH`]（1080p 级），8 仍有充分余量。
//! - `rc_buffer_size_ms` 约两帧时长（20/30/60 fps → 100/66/50 ms，带 50–300 ms 钳制）：
//!   默认 6000 ms 下 CBR 在秒级尺度几乎不控码率，而固定半秒额度又让单帧能堵住链路（补丁 4）。
//! - `keyframe_interval` 只作**兜底**：实测 libvpx 在 `VPX_KF_AUTO` + realtime + CBR 下
//!   **不会**按场景切换自动插 IDR（250 帧逐帧整屏反色只在 `kf_max_dist` 的整数倍处出关键帧），
//!   故无需 `kf_min_dist` 补丁。IDR 完全由上层显式驱动（首帧 / 配置变更 / `RequestKeyframe`）。
//! - **静止画面完全不喂编码器**：上层用 memcmp 与上一帧比对，相同则连转换都不做（带宽趋零的
//!   唯一来源）。

use crate::error::{RemoteError, RemoteResult};
use crate::screen::{scaled_dimension, DecodedNv12};
use shiguredo_libvpx::{
    CodecConfig, ColorRange, ColorSpace, Decoder, DecoderCodec, DecoderConfig,
    EncodeOptions as VpxEncodeOptions, Encoder, EncoderConfig, EncodingDeadline, ImageData,
    ImageFormat, RateControlMode, Vp9Config, Vp9Profile,
};
use std::num::NonZeroUsize;

/// 默认编码宽度上限（像素）。
///
/// 4K 解码单线程实测 37–58 ms，与现状 JPEG 的 53 ms 同档，收益不在单帧开销；故**默认编码宽度
/// ≤ 1920**，4K 只能作为显式选项。1080p 编码在 `cpu_used = 8` 下远快于 40 ms 预算。
pub const MAX_ENCODE_WIDTH: u32 = 1920;

/// 原生分辨率（硬件 H.264）允许的最大编码宽度（像素）。
///
/// **只给 Windows 硬件 H.264/H.265（NVENC / Intel·AMD 硬件 MFT）的显式选项**用（控制端选「原生」
/// 档且被控端 `ControlledConfig::allow_native_resolution` 允许）：这些编码器编 4K 绰绰有余，限制来自早期
/// VP9 软件解码的耗时。4K 解码在控制器侧仍更贵（DXVA 优先，但回读/上屏开销随像素
/// 线性增长），故默认关闭。VP9 软件路径**永远**按 [`MAX_ENCODE_WIDTH`] 封顶。
pub const NATIVE_MAX_ENCODE_WIDTH: u32 = 3840;

/// 单帧声明/解码尺寸的合理性上限（像素，对宽、高各自生效）。
///
/// 这不是「能显示多大」的限制，而是给**对端单方声明**的尺寸兜底：真实单台显示器最大为 8K
/// （7680x4320），16384（≈2 倍 8K 宽、≈4 倍 8K 高）已远超任何真实画面，同时把 `width*height*4`
/// 的最坏情形压在 1 GiB 量级。数据面已由一次性 token + AEAD 认证（见 [`crate::crypto`]），
/// 本层是**纵深防御**：令牌泄漏、被控端被攻陷或实现跑飞时也不该让一条 ≤16 MiB 的消息把控制器
/// 打爆。
pub const MAX_FRAME_DIM: u32 = 16384;

/// 关键帧兜底间隔（帧数）。约合 12 fps 下 25 秒；正常路径由显式 `RequestKeyframe` 驱动。
const KEYFRAME_INTERVAL: usize = 300;

/// CBR 的码率控制缓冲：约两帧时长（毫秒），带下限保护。
///
/// 旧实现固定 300 ms（半秒量级）——单帧可以吃掉这么大额度，一帧就要在链路上走几百
/// 毫秒，后续帧全被堵住（帧到达抖动 400–500 ms）。按帧算：20 fps → 100 ms、30 fps →
/// 66 ms、60 fps → 50 ms（下限，libvpx 对过小的 rc buffer 不友好）。
///
/// **只在 [`VideoEncoder::new`] 构造时设定**：vendor 封装（补丁 6 的在线重配置口）只
/// 暴露 `rc_target_bitrate` / `g_timebase`，没有改 `rc_buf_sz` 的入口，所以 `set_fps`
/// 不会重算它（避免为此改 vendor）。
fn rc_buffer_ms(fps: u32) -> usize {
    // u32 在 32/64 位目标上都能无损转成 usize；`unwrap_or(1)` 只是防御。
    let fps = usize::try_from(fps.max(1)).unwrap_or(1);
    (2000 / fps).clamp(50, 300)
}

/// libvpx 编码速度档（VP9 0–9，越大越快）。4K 达标的唯一设置。
const CPU_USED: usize = 8;

/// 每像素字节数（RGBA）。
const BYTES_PER_PIXEL: usize = 4;

// ── BT.709 full-range 系数（与 `color_space = Bt709` / `color_range = Full` 严格一致）──
/// 红分量权重（BT.709）。
const KR: f32 = 0.2126;
/// 蓝分量权重（BT.709）。
const KB: f32 = 0.0722;
/// 绿分量权重（由 `1 - KR - KB` 推出，避免手写常量与二者不一致）。
const KG: f32 = 1.0 - KR - KB;
/// `Cb = (B - Y) * CB_SCALE + 128`（BT.709）。
const CB_SCALE: f32 = 1.0 / (2.0 * (1.0 - KB));
/// `Cr = (R - Y) * CR_SCALE + 128`（BT.709）。
const CR_SCALE: f32 = 1.0 / (2.0 * (1.0 - KR));

/// 编译期断言：`Encoder` / `Decoder` 是 `Send` 但**不是** `Sync`（阶段 0 实测结论）。
///
/// 上层把编码器/解码器**独占**移进 `spawn_blocking`（采集与编码是阻塞调用），因此只需要 `Send`。
/// 这条断言把这个前提钉在编译期：上游哪天把它变成 `!Send`，这里立刻编译失败，而不是等到
/// `spawn_blocking` 处才发现。
const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<Encoder>();
    assert_send::<Decoder>();
};

/// 一个非零 `usize`（0 回退到 1，仅用于编译期常量，不会真的走到回退）。
fn nonzero(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).unwrap_or(NonZeroUsize::MIN)
}

/// 编解码线程数 = 本机逻辑核数（`available_parallelism` 取不到时回退 1）。
///
/// 编码（被控端）与解码（控制器）各按**自己所在机器**的核数取——两端通常是两台机器。
fn video_threads() -> NonZeroUsize {
    std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN)
}

/// 按编码宽度选 VP9 **瓦片列数**档位（`tile_columns` 是 log2 的瓦片列数：0=1 列，1=2 列，2=4 列）。
///
/// 瓦片是解码侧并行的**切分单位**（解码器默认只在瓦片边界起线程）：列数太少，多核在边界上
/// 空等；列数太多，每瓦片的熵编码上下文变差、压缩率下降。每个瓦片需 ≥256 像素宽，故档位随
/// 宽度阶梯上升：宽度 ≥1024 → 4 列（2），≥512 → 2 列（1），否则 1 列（0）。上限 6（64 列）
/// 远超实际需要，不取。
///
/// **不改线上格式**：瓦片列数写在 VP9 未压缩帧头里，老解码器照样能解，故**无需**版本门控
/// （[`SESSION_PROTO_VERSION`](crate::session::SESSION_PROTO_VERSION) 与
/// `MIN_REMOTE_CLIENT_VERSION` 都不用动）。
fn tile_columns_for(width: u32) -> i32 {
    match width {
        1024.. => 2,
        512..=1023 => 1,
        _ => 0,
    }
}

/// 按缩放比例与宽度上限计算**编码尺寸**。
///
/// 先按 `scale` 缩放，再按 `max_width` 封顶（保持宽高比），最后对齐到偶数、下限 2 像素。
/// 偶数对齐让 stride 与尺寸推导更简单，也避开部分平台对奇数尺寸的边缘处理差异。
///
/// 边界（由 `encode_dimensions_*` 单测锁定）：正好 4K → 封顶到 1920；超限屏（5120 宽）→ 1920；
/// `scale = 0.5` → 先减半再看是否封顶；奇数尺寸 → 向下对齐到偶数。
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "尺寸远小于 u32 上限，缩放比例为有界正浮点，结果为非负整数像素"
)]
pub fn encode_dimensions(width: u32, height: u32, scale: f32, max_width: u32) -> (u32, u32) {
    let mut w = scaled_dimension(width, scale).max(2);
    let mut h = scaled_dimension(height, scale).max(2);
    if w > max_width && max_width >= 2 {
        let ratio = f64::from(max_width) / f64::from(w);
        h = ((f64::from(h) * ratio).round() as u32).max(2);
        w = max_width;
    }
    (w & !1, h & !1)
}

/// 把 `0.0..=255.0` 的浮点钳到 `u8`。
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "已钳到 0..=255，取整后落在 u8 内"
)]
fn clamp_u8(value: f32) -> u8 {
    value.clamp(0.0, 255.0).round() as u8
}

/// RGBA 单像素 → BT.709 full-range 的 `(Y, Cb, Cr)`。
fn rgb_to_yuv(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let (rf, gf, bf) = (f32::from(r), f32::from(g), f32::from(b));
    let y = KR.mul_add(rf, KG.mul_add(gf, KB * bf));
    let cb = 128.0 + (bf - y) * CB_SCALE;
    let cr = 128.0 + (rf - y) * CR_SCALE;
    (clamp_u8(y), clamp_u8(cb), clamp_u8(cr))
}

/// BT.709 full-range 的 `(Y, Cb, Cr)` → RGBA 单像素（alpha 恒 255）。
fn yuv_to_rgb(y: u8, cb: u8, cr: u8) -> (u8, u8, u8) {
    let yf = f32::from(y);
    let cbf = f32::from(cb) - 128.0;
    let crf = f32::from(cr) - 128.0;
    let r = yf + crf / CR_SCALE;
    let b = yf + cbf / CB_SCALE;
    let g = (yf - KR * r - KB * b) / KG;
    (clamp_u8(r), clamp_u8(g), clamp_u8(b))
}

/// 把一帧 RGBA 转成 I444 三平面（必要时同时降采样）。
///
/// **缩放与转换合并成一步**：先按比例缩到中间 RGBA 再转换会多一次整帧拷贝与一趟遍历，而
/// 本函数在降采样时按目标像素对源像素做盒式平均（只降不升，故盒式平均即正确的面积平均），
/// 一趟遍历完成。`src == dst` 时退化为逐像素直转。
#[expect(
    clippy::many_single_char_names,
    clippy::too_many_arguments,
    reason = "Y/U/V 与 R/G/B 是色彩领域的通用单字母记法，改名反而难读；参数成组传递是转换函数的固有形状"
)]
fn rgba_to_i444(
    rgba: &[u8],
    src_width: usize,
    src_height: usize,
    dst_width: usize,
    dst_height: usize,
    y: &mut Vec<u8>,
    u: &mut Vec<u8>,
    v: &mut Vec<u8>,
) -> RemoteResult<()> {
    let expected = src_width
        .checked_mul(src_height)
        .and_then(|n| n.checked_mul(BYTES_PER_PIXEL))
        .ok_or_else(|| RemoteError::Encode("帧尺寸溢出".to_owned()))?;
    if rgba.len() != expected {
        return Err(RemoteError::Encode(format!(
            "RGBA 长度 {} 与 {}x{} 不符（应为 {expected}）",
            rgba.len(),
            src_width,
            src_height
        )));
    }
    let pixels = dst_width
        .checked_mul(dst_height)
        .ok_or_else(|| RemoteError::Encode("编码尺寸溢出".to_owned()))?;
    y.clear();
    u.clear();
    v.clear();
    y.reserve(pixels);
    u.reserve(pixels);
    v.reserve(pixels);

    if src_width == dst_width && src_height == dst_height {
        for px in rgba.as_chunks::<BYTES_PER_PIXEL>().0 {
            let (yy, cb, cr) = rgb_to_yuv(px[0], px[1], px[2]);
            y.push(yy);
            u.push(cb);
            v.push(cr);
        }
        return Ok(());
    }

    for dy in 0..dst_height {
        // 目标行 `dy` 覆盖的源行区间 `[sy0, sy1)`；`sy1 > sy0` 保证非空。
        let sy0 = dy * src_height / dst_height;
        let sy1 = (((dy + 1) * src_height) / dst_height).max(sy0 + 1);
        for dx in 0..dst_width {
            let sx0 = dx * src_width / dst_width;
            let sx1 = (((dx + 1) * src_width) / dst_width).max(sx0 + 1);
            let (mut r, mut g, mut b) = (0u64, 0u64, 0u64);
            let mut n = 0u64;
            for sy in sy0..sy1 {
                let row = sy * src_width;
                for sx in sx0..sx1 {
                    let off = (row + sx) * BYTES_PER_PIXEL;
                    r += u64::from(rgba[off]);
                    g += u64::from(rgba[off + 1]);
                    b += u64::from(rgba[off + 2]);
                    n += 1;
                }
            }
            #[expect(
                clippy::cast_possible_truncation,
                reason = "均值落在 0..=255，取整后落在 u8 内"
            )]
            let (avg_r, avg_g, avg_b) = ((r / n) as u8, (g / n) as u8, (b / n) as u8);
            let (yy, cb, cr) = rgb_to_yuv(avg_r, avg_g, avg_b);
            y.push(yy);
            u.push(cb);
            v.push(cr);
        }
    }
    Ok(())
}

/// 把解码出的 I444 三平面转回 RGBA。
///
/// **必须按 stride 逐行取**：libvpx 的 stride 会 64 字节对齐（例如宽 320 时 stride 是 384），
/// 绝不能假设 `stride == 宽`。
#[expect(
    clippy::many_single_char_names,
    clippy::too_many_arguments,
    reason = "Y/U/V 是色彩领域的通用单字母记法；三平面各带 stride 是 libvpx 接口的固有形状"
)]
fn i444_to_rgba(
    y: &[u8],
    y_stride: usize,
    u: &[u8],
    u_stride: usize,
    v: &[u8],
    v_stride: usize,
    width: usize,
    height: usize,
) -> RemoteResult<Vec<u8>> {
    // 防御：stride 小于宽时下面的切片会越界 panic；非法布局一律拒绝。
    if y_stride < width || u_stride < width || v_stride < width {
        return Err(RemoteError::Encode(format!(
            "色度/亮度 stride 小于宽度（y={y_stride}, u={u_stride}, v={v_stride}, w={width}）"
        )));
    }
    let mut rgba = vec![0u8; width * height * BYTES_PER_PIXEL];
    for row in 0..height {
        let y_row = &y[row * y_stride..row * y_stride + width];
        let u_row = &u[row * u_stride..row * u_stride + width];
        let v_row = &v[row * v_stride..row * v_stride + width];
        for col in 0..width {
            let (r, g, b) = yuv_to_rgb(y_row[col], u_row[col], v_row[col]);
            let off = (row * width + col) * BYTES_PER_PIXEL;
            rgba[off] = r;
            rgba[off + 1] = g;
            rgba[off + 2] = b;
            rgba[off + 3] = 255;
        }
    }
    Ok(rgba)
}

/// 一次编码的产出：长度前缀拼接的一个或多个 VP9 帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVideo {
    /// `u32 大端长度 + 帧字节` 重复拼接。`lag_in_frames = 1` 下通常恰含一帧。
    pub data: Vec<u8>,
    /// 本批是否含关键帧（IDR）。
    pub keyframe: bool,
}

impl EncodedVideo {
    /// 本批是否为空（编码器本轮无输出）。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

/// VP9 4:4:4 编码器。
///
/// **`Send` 但非 `Sync`**：上层必须独占持有（移进 `spawn_blocking` 或由单个任务持有），
/// 不能共享引用。
pub struct VideoEncoder {
    inner: Encoder,
    /// 编码尺寸的宽。
    width: u32,
    /// 编码尺寸的高。
    height: u32,
    /// Y 平面暂存（复用，避免每帧分配）。
    y: Vec<u8>,
    /// U 平面暂存。
    u: Vec<u8>,
    /// V 平面暂存。
    v: Vec<u8>,
}

impl std::fmt::Debug for VideoEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoEncoder")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

impl VideoEncoder {
    /// 本编码器的平台信息：VP9 profile 1 4:4:4 **纯软件**（本 crate 没有硬件 VP9）。
    ///
    /// 后端恒为 `"libvpx"`、`gpu_input` 恒为 `false`（编码永远吃 CPU 上的 RGBA）。被控端把
    /// 它塞进每秒的 `HostStats`，让控制器的统计角标能区分「软件 VP9」与「硬件 H.264」。
    #[must_use]
    pub fn info(&self) -> crate::screen::EncoderInfo {
        crate::screen::EncoderInfo {
            backend: "libvpx".to_owned(),
            name: "VP9 4:4:4".to_owned(),
            adapter: String::new(),
            gpu_input: false,
        }
    }

    /// 构造一个编码 `width × height` 的 VP9 profile 1 编码器。
    ///
    /// # Errors
    /// 尺寸为零或超出 [`MAX_FRAME_DIM`]、libvpx 初始化失败时返回 [`RemoteError::Encode`]。
    pub fn new(
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Self> {
        if width == 0 || height == 0 || width > MAX_FRAME_DIM || height > MAX_FRAME_DIM {
            return Err(RemoteError::Encode(format!(
                "编码尺寸非法：{width}x{height}（上限 {MAX_FRAME_DIM}）"
            )));
        }
        let vp9 = Vp9Config {
            // 补丁 1：上游没有 Profile1，用 Profile0/2 + I444 会让 `encode()` 失败。
            profile: Vp9Profile::Profile1,
            // 补丁 5：显式声明 BT.709 + full range，与 `rgb_to_yuv` 的常数严格一致。
            color_space: Some(ColorSpace::Bt709),
            color_range: Some(ColorRange::Full),
            // 解码侧并行（配合 vendor 补丁 7）：切瓦片给解码器提供并行切分点。
            tile_columns: Some(tile_columns_for(width)),
            // 编码器自身也开行级多线程（`VP9E_SET_ROW_MT`），与解码侧的 row-mt 对称。
            row_mt: true,
            // **不设 `frame_parallel_decoding`**：它与 `error_resilient = true` 语义冲突
            // （error-resilient 模式要求帧并行解码关闭），且在低延迟（`lag_in_frames = 1`）
            // 下没有收益。
            ..Default::default()
        };
        let mut config = EncoderConfig::new(
            usize::try_from(width).unwrap_or(usize::MAX),
            usize::try_from(height).unwrap_or(usize::MAX),
            ImageFormat::I444,
            CodecConfig::Vp9(vp9),
        );
        config.deadline = EncodingDeadline::Realtime;
        config.rate_control = RateControlMode::Cbr;
        config.target_bitrate = usize::try_from(target_bitrate_kbps)
            .unwrap_or(usize::MAX)
            .saturating_mul(1000);
        config.fps_numerator = usize::from(max_fps.max(1));
        config.fps_denominator = 1;
        config.cpu_used = Some(CPU_USED);
        config.threads = Some(video_threads());
        // 必设：`None` 只是「不覆盖」，libvpx 默认会把前 25 帧全缓冲住。
        config.lag_in_frames = Some(NonZeroUsize::MIN);
        config.error_resilient = true;
        config.keyframe_interval = Some(nonzero(KEYFRAME_INTERVAL));
        config.rc_buffer_size_ms = Some(nonzero(rc_buffer_ms(u32::from(max_fps))));

        let inner = Encoder::new(config)
            .map_err(|err| RemoteError::Encode(format!("VP9 编码器创建失败: {err}")))?;
        Ok(Self {
            inner,
            width,
            height,
            y: Vec::new(),
            u: Vec::new(),
            v: Vec::new(),
        })
    }

    /// 编码尺寸。
    #[must_use]
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// 当前生效的目标码率（kbps）。
    #[must_use]
    pub fn bitrate_kbps(&self) -> u32 {
        self.inner.bitrate_kbps()
    }

    /// 当前生效的帧率。
    #[must_use]
    pub fn fps(&self) -> u32 {
        self.inner.fps()
    }

    /// **在线**重配置目标码率（不重建编码器、不插 IDR）。
    ///
    /// QoS 闭环（AIMD）每秒动一次码率，走的就是这条路（vendor 补丁 6 → `vpx_codec_enc_config_set`）。
    /// **绝不能改成重建编码器**：重建会强制一个 IDR，闭环每秒一个关键帧，正好把阶段 2 消掉的
    /// 带宽尖峰引回来。
    ///
    /// # Errors
    /// libvpx 拒绝该配置时返回 [`RemoteError::Encode`]（调用方应丢弃编码器、下一帧重建）。
    pub fn set_bitrate(&mut self, kbps: u32) -> RemoteResult<()> {
        self.inner
            .set_bitrate(kbps)
            .map_err(|err| RemoteError::Encode(format!("在线改码率失败: {err}")))
    }

    /// **在线**重配置帧率（不重建编码器、不插 IDR）。同 [`VideoEncoder::set_bitrate`]。
    ///
    /// **VBV 只在构造时设定，fps 变化不重算**：vendor 的在线重配置口只改
    /// `rc_target_bitrate` / `g_timebase`，没有 `rc_buf_sz` 的入口（见 [`rc_buffer_ms`]）。
    /// 会话内 fps 变化幅度有限，构造时的两帧额度仍然成立，不值得为此改 vendor。
    ///
    /// # Errors
    /// libvpx 拒绝该配置时返回 [`RemoteError::Encode`]。
    pub fn set_fps(&mut self, fps: u8) -> RemoteResult<()> {
        self.inner
            .set_fps(u32::from(fps))
            .map_err(|err| RemoteError::Encode(format!("在线改帧率失败: {err}")))
    }

    /// 把一帧 `src_width × src_height` 的 RGBA 编码成 VP9。
    ///
    /// `force_keyframe` 为真时本帧必为 IDR（会话首帧、配置变更、收到 `RequestKeyframe`）。
    ///
    /// # Errors
    /// 输入长度与源尺寸不符、libvpx 编码失败时返回 [`RemoteError::Encode`]。
    pub fn encode(
        &mut self,
        rgba: &[u8],
        src_width: u32,
        src_height: u32,
        force_keyframe: bool,
    ) -> RemoteResult<EncodedVideo> {
        rgba_to_i444(
            rgba,
            usize::try_from(src_width).unwrap_or(usize::MAX),
            usize::try_from(src_height).unwrap_or(usize::MAX),
            usize::try_from(self.width).unwrap_or(usize::MAX),
            usize::try_from(self.height).unwrap_or(usize::MAX),
            &mut self.y,
            &mut self.u,
            &mut self.v,
        )?;
        self.inner
            .encode(
                &ImageData::I444 {
                    y: &self.y,
                    u: &self.u,
                    v: &self.v,
                },
                &VpxEncodeOptions { force_keyframe },
            )
            .map_err(|err| RemoteError::Encode(format!("VP9 编码失败: {err}")))?;

        let mut data = Vec::new();
        let mut keyframe = false;
        while let Some(packet) = self.inner.next_frame() {
            let bytes = packet.data();
            let len = u32::try_from(bytes.len())
                .map_err(|_| RemoteError::Encode("单帧超过 u32 长度上限".to_owned()))?;
            data.extend_from_slice(&len.to_be_bytes());
            data.extend_from_slice(bytes);
            keyframe |= packet.is_keyframe();
        }
        Ok(EncodedVideo { data, keyframe })
    }
}

/// 一帧解码出的画面。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedVideoFrame {
    /// 宽（像素）。
    pub width: u32,
    /// 高（像素）。
    pub height: u32,
    /// RGBA8 像素数据，长度 = `width * height * 4`；NV12 输出时为空。
    pub rgba: Vec<u8>,
    /// 紧包 NV12（H.264 硬件路径）；VP9 解码器恒为 `None`。
    pub nv12: Option<DecodedNv12>,
    /// 平台零拷贝占位帧的产出适配器编号（`0` = 无 / 普通整帧或 NV12 帧）。
    ///
    /// Windows `GpuShared` 路径把像素留在解码器的 GPU 共享纹理里，向上只交占位帧
    /// （`rgba` 空、`nv12: None`）；本字段与平台侧收件箱的 `decoder` 对齐，多会话
    /// 并流时 `FrameSink` 据此只认领本会话解码器的那一帧，不会串取其它会话的画面。
    pub surface_id: u64,
}

/// VP9 解码器。
///
/// **`Send` 但非 `Sync`**：由控制器侧的解码任务独占持有。
pub struct VideoDecoder {
    inner: Decoder,
}

impl std::fmt::Debug for VideoDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoDecoder").finish_non_exhaustive()
    }
}

impl VideoDecoder {
    /// 本解码器的后端信息：VP9 纯软件解码（多线程 + row-mt，见 vendor 补丁 7）。
    ///
    /// 后端恒为 `"libvpx"`、`hardware == false`。控制器只在解码器变化时上报它（A3）。
    #[must_use]
    pub fn info(&self) -> crate::screen::DecoderInfo {
        crate::screen::DecoderInfo {
            backend: "libvpx".to_owned(),
            name: "VP9 4:4:4".to_owned(),
            adapter: String::new(),
            hardware: false,
        }
    }

    /// 构造一个 VP9 解码器（**多线程 + row-mt**，见 vendor 补丁 7）。
    ///
    /// 解码是控制器侧的瓶颈：4K 单线程解码每帧十几到数十毫秒，跟不上被控端出帧。多线程 +
    /// row-mt **不改变解码结果**（`crates/remote/tests/vendor_patches.rs` 有逐字节比对锁），
    /// 也**不改线上格式**——线程数与 row-mt 都是本机解码器配置，不写进码流，故**无需**版本
    /// 门控（`SESSION_PROTO_VERSION` / `MIN_REMOTE_CLIENT_VERSION` 都不用动）。
    ///
    /// # Errors
    /// libvpx 初始化失败时返回 [`RemoteError::Encode`]。
    pub fn new() -> RemoteResult<Self> {
        let mut config = DecoderConfig::new(DecoderCodec::Vp9);
        config.threads = Some(video_threads());
        config.row_mt = true;
        let inner = Decoder::new(config)
            .map_err(|err| RemoteError::Encode(format!("VP9 解码器创建失败: {err}")))?;
        Ok(Self { inner })
    }

    /// 解码一批长度前缀拼接的 VP9 帧，返回**最后**一帧（无输出时为 `None`）。
    ///
    /// # Errors
    /// 长度前缀不完整、帧数据非法、libvpx 解码失败、解码尺寸非法时返回 [`RemoteError::Encode`]。
    pub fn decode(&mut self, data: &[u8]) -> RemoteResult<Option<DecodedVideoFrame>> {
        let mut last = None;
        let mut rest = data;
        while !rest.is_empty() {
            let Some((len_bytes, tail)) = rest.split_at_checked(4) else {
                return Err(RemoteError::Encode("VP9 帧长度前缀不完整".to_owned()));
            };
            let len = u32::from_be_bytes(
                len_bytes
                    .try_into()
                    .map_err(|_| RemoteError::Encode("VP9 帧长度前缀读取失败".to_owned()))?,
            );
            let len = usize::try_from(len)
                .map_err(|_| RemoteError::Encode("VP9 帧长度溢出".to_owned()))?;
            let Some((packet, next)) = tail.split_at_checked(len) else {
                return Err(RemoteError::Encode(format!(
                    "VP9 帧长度 {len} 超过剩余字节 {}",
                    tail.len()
                )));
            };
            rest = next;
            self.inner
                .decode(packet)
                .map_err(|err| RemoteError::Encode(format!("VP9 解码失败: {err}")))?;
            loop {
                let frame = self
                    .inner
                    .next_frame()
                    .map_err(|err| RemoteError::Encode(format!("VP9 取帧失败: {err}")))?;
                let Some(frame) = frame else { break };
                let width = frame.width();
                let height = frame.height();
                if width == 0
                    || height == 0
                    || width > MAX_FRAME_DIM as usize
                    || height > MAX_FRAME_DIM as usize
                {
                    return Err(RemoteError::Encode(format!(
                        "解码尺寸非法：{width}x{height}（上限 {MAX_FRAME_DIM}）"
                    )));
                }
                let rgba = i444_to_rgba(
                    frame.y_plane(),
                    frame.y_stride(),
                    frame.u_plane(),
                    frame.u_stride(),
                    frame.v_plane(),
                    frame.v_stride(),
                    width,
                    height,
                )?;
                last = Some(DecodedVideoFrame {
                    width: u32::try_from(width).unwrap_or(u32::MAX),
                    height: u32::try_from(height).unwrap_or(u32::MAX),
                    rgba,
                    nv12: None,
                    surface_id: 0,
                });
            }
        }
        Ok(last)
    }
}

#[cfg(test)]
mod tests;
