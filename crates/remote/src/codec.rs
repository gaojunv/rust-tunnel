//! 编解码器抽象与工厂（协议层与具体实现解耦）。
//!
//! # 为什么需要这层
//!
//! 阶段 5 起数据面不再只有 VP9：Windows 被控端可以注入一个 H.264（4:2:0）硬件编码器，
//! 由 [`crate::controlled`] 在协商后选用。会话循环只依赖下面这些 trait，不依赖 libvpx 或
//! 任何平台编码器类型；具体实现（默认 VP9、注入的 H.264）由工厂提供。
//!
//! **默认实现必须仍是 VP9**：未注入任何工厂时行为与阶段 3/4 完全一致。
//!
//! # 谁实现什么
//!
//! - [`VideoEncoder`] / [`VideoDecoder`]（[`crate::video`]）实现 [`VideoEncoderApi`] /
//!   [`VideoDecoderApi`]，对应 VP9 profile 1 4:4:4 软件编解码。
//! - [`Vp9EncoderFactory`] / [`Vp9DecoderFactory`] 是它们的工厂。
//! - 硬件实现（`crates/win-video`）只需实现这两个 API trait 并各自提供一个工厂，由上层经
//!   `RemoteManagerConfig` / `ControlledConfig` / `ControllerConfig` 注入。
//!
//! # 线程约定
//!
//! 编码器/解码器**独占使用**：编码任务持有编码器（常驻 `rt-encode` 线程执行），解码任务
//! 持有解码器（常驻 `rt-decode` 线程执行）。
//! 因此 trait 只要求 `Send`（不要求 `Sync`）；工厂本身是共享配置，要求 `Send + Sync`。
//!
//! # 色度格式
//!
//! VP9 固定 profile 1（4:4:4 软件）；H.264 固定 4:2:0；H.265 默认 Main 4:2:0，另外可通过
//! [`VideoEncoderFactory::create_h265_444`] / [`VideoDecoderFactory::supports_h265_444`]
//! 在双方都开启「文字优先（4:4:4）」时使用 HEVC 4:4:4 硬件编解码（线上仍为 `CodecId::H265`，
//! 由 `CodecOffer.h265_444` 协商）。

use crate::error::{RemoteError, RemoteResult};
use crate::session::CodecId;
use crate::video::{DecodedVideoFrame, EncodedVideo, VideoDecoder, VideoEncoder};
use std::sync::Arc;
use std::time::Duration;

/// 一次 deferred 收集（[`VideoEncoderApi::deferred_collect`]）的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeferredCollect {
    /// 输出就绪：按提交顺序返回最老的一帧。`EncodedVideo::is_empty()` 表示编码器本轮
    /// 没有产出（该帧不发送，挂起的关键帧/强制编码请求按空包语义保留给后续帧）。
    Ready(EncodedVideo),
    /// 暂无输出：队列里没有已就绪的包（或 `timeout` 内还没好）。已提交的帧仍留在编码器里，
    /// 调用方**不得**据此丢弃挂起元数据，稍后再次 `deferred_collect` 即可取回。
    Pending,
}

/// 编码器实例接口。
///
/// 每个实例绑定一个固定的**编码尺寸**（[`VideoEncoderApi::dimensions`]）；几何变化由上层
/// 丢弃旧实例、用工厂新建一个实现（与阶段 3 的编码器重建规则一致）。
pub trait VideoEncoderApi: Send {
    /// 编码尺寸（宽, 高）。
    #[must_use]
    fn dimensions(&self) -> (u32, u32);

    /// 当前生效的目标码率（kbps）。
    #[must_use]
    fn bitrate_kbps(&self) -> u32;

    /// 当前生效的帧率。
    #[must_use]
    fn fps(&self) -> u32;

    /// **在线**重配置目标码率（不重建编码器、不插 IDR）。
    ///
    /// # Errors
    /// 实现拒绝该配置时返回错误；调用方应丢弃编码器、下一帧重建。
    fn set_bitrate(&mut self, kbps: u32) -> RemoteResult<()>;

    /// **在线**重配置帧率（不重建编码器、不插 IDR）。
    ///
    /// # Errors
    /// 实现拒绝该配置时返回错误。
    fn set_fps(&mut self, fps: u8) -> RemoteResult<()>;

    /// 编码一帧 `src_width × src_height` 的 RGBA。
    ///
    /// 实现负责缩放到 [`VideoEncoderApi::dimensions`]。`force_keyframe` 为真时本帧必须是
    /// 可独立解码的关键帧（会话首帧、配置变更、`RequestKeyframe`）。
    ///
    /// # Errors
    /// 输入长度与源尺寸不符、编码器内部失败时返回错误。
    fn encode(
        &mut self,
        rgba: &[u8],
        src_width: u32,
        src_height: u32,
        force_keyframe: bool,
    ) -> RemoteResult<EncodedVideo>;

    /// 编码一帧 [`RawFrame`](crate::screen::RawFrame)。
    ///
    /// 默认实现把 CPU 帧的 `rgba` 交给 [`VideoEncoderApi::encode`]；GPU 帧由平台
    /// 实现覆盖（例如 Windows 的硬件编码器直接吃 D3D11 纹理）。VP9 永远走默认实现
    /// ——引擎只在 `RawFrame::gpu` 为 `Some` 时才会出现 GPU 帧，而那只会在 H.264
    /// 硬件路径上发生。
    ///
    /// # Errors
    /// 与 [`VideoEncoderApi::encode`] 相同；GPU 实现还会在纹理无法使用时返回错误
    /// （调用方据此重建编码器并回退 CPU 采集）。
    fn encode_frame(
        &mut self,
        frame: &crate::screen::RawFrame,
        force_keyframe: bool,
    ) -> RemoteResult<EncodedVideo> {
        self.encode(&frame.rgba, frame.width, frame.height, force_keyframe)
    }

    /// 本编码器的平台信息（后端/名称/适配器/是否零拷贝），进
    /// [`crate::session::HostStats`]（B2）。
    ///
    /// 默认实现返回 [`EncoderInfo::default`]（全空/`false`）：不实现它只是让对端的统计角标
    /// 少几行，编码路径本身不受影响。被控端在**每次创建编码器成功后**读一次。
    fn info(&self) -> crate::screen::EncoderInfo {
        crate::screen::EncoderInfo::default()
    }

    /// 本编码器实例是否支持**延迟输出**（submit/collect 两段式跨帧流水）。
    ///
    /// 默认 `false`：所有现有实现（VP9、MFT、软件 H.264、测试桩）继续走同步
    /// [`VideoEncoderApi::encode_frame`]，行为完全不变。被控端在**每次创建编码器成功后**
    /// 读一次；为 `true` 时单帧改走 [`Self::deferred_submit`] + [`Self::deferred_collect`]，
    /// 让第 N 帧的提交与第 N-1 帧的输出收集重叠。
    ///
    /// 契约：一旦为 `true`，该实例在生命周期内必须始终按两段式协议工作。**允许运行期退化**
    /// （例如实现内部粘性回退到同步执行）：退化后两段式协议仍须保持提交顺序、不丢帧、不返回
    /// 不一致结果，只是不再有帧间重叠；真正的编码器故障才通过 `Err` 上报。
    fn supports_deferred_output(&self) -> bool {
        false
    }

    /// deferred 模式下已提交、尚未被 [`Self::deferred_collect`] 取走的输出数（含已就绪未取）。
    ///
    /// 用于收尾/重建前的排空判定（`0` = 没有挂起输出）。默认 `0`。
    fn deferred_pending(&self) -> usize {
        0
    }

    /// 提交一帧给 deferred 编码器，**不等待输出**；输出按提交顺序由
    /// [`Self::deferred_collect`] 取回。`force_keyframe` 语义同
    /// [`VideoEncoderApi::encode_frame`]：本帧的输出必须是可独立解码的关键帧。
    ///
    /// 默认实现返回错误（仅当 [`Self::supports_deferred_output`] 为 `true` 时才会被调用）。
    ///
    /// # Errors
    /// 输入非法或编码器内部失败时返回错误（调用方丢弃编码器、下一帧重建）。
    fn deferred_submit(
        &mut self,
        _frame: &crate::screen::RawFrame,
        _force_keyframe: bool,
    ) -> RemoteResult<()> {
        Err(RemoteError::Encode(
            "该编码器不支持 deferred 输出".to_owned(),
        ))
    }

    /// 取回一帧已提交的输出（按提交顺序返回最老的一帧）。
    ///
    /// - `timeout == 0`：只做一次**非阻塞**尝试（没好就返回 [`DeferredCollect::Pending`]）；
    /// - `timeout > 0`：最多等 `timeout` 取最老一帧；超时/暂未就绪返回
    ///   [`DeferredCollect::Pending`]（**不是**错误：帧仍在编码器里，可稍后重试）；
    /// - 真正的编码器故障返回 `Err`（调用方据此重建编码器）。
    ///
    /// 默认实现返回错误（仅当 [`Self::supports_deferred_output`] 为 `true` 时才会被调用）。
    ///
    /// # Errors
    /// 编码器内部失败时返回错误。
    fn deferred_collect(&mut self, _timeout: Duration) -> RemoteResult<DeferredCollect> {
        Err(RemoteError::Encode(
            "该编码器不支持 deferred 输出".to_owned(),
        ))
    }

    /// 编码器是否已启用**帧内渐进刷新**（GDR / intra-refresh）：每帧自动把一小条宏块编成
    /// intra，约 1 秒覆盖整屏，参考帧持续自愈。默认 `false`（只有周期 IDR 兜底）。
    ///
    /// 被控端为 `true` 时**不再发 10 秒周期的兜底 IDR**：4K 上一张整幅 IDR 在慢链路是
    /// 2 MB 级尖峰（10 Mbps 约 1.6 s 写阻塞），而 GDR 已承担刷新职责；真正的参考链断裂
    /// 仍由控制器 `RequestKeyframe` → 强制 IDR 恢复。实现按「驱动确实生效」返回（例如
    /// NVIDIA MFT 写 `GradualIntraRefresh` 失败时仍返回 `false`，继续靠周期 IDR）。
    fn intra_refresh_active(&self) -> bool {
        false
    }
}

/// 一次 `decode()` 内部子阶段的耗时（微秒），**纯诊断**用。
///
/// 与 `crates/win-video` 的 `DecodePhaseTimings` 同口径（本 crate 不能依赖平台 crate，
/// 故独立定义一份；字段顺序与含义一一对应）：
///
/// - `submit_us`：送包（`ProcessInput` + 缓冲区拷贝）；
/// - `output_us`：MFT 出帧（`ProcessOutput` 及其等待）；
/// - `readback_us`：DXVA staging 拷贝 + `Map`（系统内存/软件路径恒为 0）；
/// - `color_us`：像素转换/打包。
///
/// 安卓 MediaCodec 的 **Surface 输出**通路下：帧直接进 Surface，不读回 CPU，
/// 因此 `color_us` 与 `readback_us` 恒为 0；`output_us` 口径为「出队 + 等渲染信用 +
/// `releaseOutputBuffer`（含 BufferQueue 背压）」。
///
/// 等渲染信用是**背压等待**（渲染线程还没取走上一帧），不是解码算力：单独记在
/// `credit_wait_us`，控制器把它从 `decode_ms` 里剔除后再喂 QoS（否则「渲染慢」会被
/// 误判成「解码饱和」并主动降帧）。其它平台恒为 0。
///
/// 只有平台解码器会填它；全 0 表示实现不上报（VP9 等），不代表零耗时。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DecodeTimings {
    /// 送包：`ProcessInput` + 缓冲区拷贝。
    pub submit_us: u64,
    /// MFT 出帧：`ProcessOutput` 及其等待。
    pub output_us: u64,
    /// DXVA 回读：staging 拷贝 + `Map`。
    pub readback_us: u64,
    /// 像素转换/打包（NV12 紧包或 RGBA）。
    pub color_us: u64,
    /// 等渲染信用/上屏缓冲的**背压等待**（安卓 Surface 输出专用；其余平台恒 0）。
    pub credit_wait_us: u64,
}

/// 解码器实例接口。
pub trait VideoDecoderApi: Send {
    /// 告知解码器即将解码的**编码尺寸**（宽, 高）。
    ///
    /// VP9 解码器从码流自身就能得到尺寸，故默认实现是空操作。硬件解码器可能需要在创建
    /// MFT/解码会话时就知道 `width×height`（Windows Media Foundation 的 `MF_MT_FRAME_SIZE`），
    /// 而尺寸要到 `ScreenConfig` / 首个 `VideoPacket` 才拿得到，所以把它做成**创建后的独立
    /// 生命周期钩子**，而不是塞进 [`VideoDecoderFactory::create`] 的参数里。
    ///
    /// 调用方在**每个解码器实例**上、每次编码尺寸变化时调用；同一尺寸不重复调用。
    ///
    /// # Errors
    /// 实现无法配置该尺寸时返回错误；调用方应丢弃解码器、等下一个关键帧重建。
    fn configure(&mut self, width: u32, height: u32) -> RemoteResult<()> {
        let _ = (width, height);
        Ok(())
    }

    /// 告知解码器本端期望的目标帧率（如 30 / 60 / 120 fps）。
    ///
    /// 部分硬件解码器用「期望帧率」选择性能档位（Android MediaCodec 的 `operating-rate`
    /// 与输入 PTS 节奏）：固定按 60 fps 配置时，4K 120 档位会被按 60 fps 档运行、单帧
    /// 解码耗时翻倍，吞吐只能到 90 fps 左右。默认实现是空操作（不关心帧率的解码器不受影响）。
    ///
    /// 支持该提示的实现可在帧率变化时重建内部解码器（调用方随后会走既有的「解码失败 →
    /// 等关键帧重建」路径）。
    fn set_frame_rate(&mut self, fps: u32) {
        let _ = fps;
    }

    /// 解码一批（长度前缀拼接的）码流，返回**最后**一帧；无输出时为 `None`。
    ///
    /// # Errors
    /// 长度前缀不完整、码流非法或解码器失败时返回错误。
    fn decode(&mut self, data: &[u8]) -> RemoteResult<Option<DecodedVideoFrame>>;

    /// 本解码器的后端信息（后端/名称/适配器/是否硬件），进
    /// [`crate::stats::SessionStats::DecoderInfo`]（A3）。
    ///
    /// 默认实现返回 [`crate::screen::DecoderInfo::default`]：不实现它只是让本端角标少几行。
    /// 控制器在解码器创建成功、以及每次 `configure` 成功后读一次，**只在变化时**上报。
    fn info(&self) -> crate::screen::DecoderInfo {
        crate::screen::DecoderInfo::default()
    }

    /// 上一次 `decode` 的**内部子阶段**耗时（诊断用；默认全 0 = 实现不上报）。
    ///
    /// 控制器只在慢帧日志里读它，用来区分「卡在 MFT 出帧」「卡在 GPU 回读」还是
    /// 「卡在 CPU 转换」。默认实现全 0：VP9 软件解码本来就没有这些分段，**不实现
    /// 它不得影响任何解码路径**（纯观测，不参与决策）。
    fn last_decode_timings(&self) -> DecodeTimings {
        DecodeTimings::default()
    }
}

/// 编码器工厂：被控端按协商结果创建编码器实例。
///
/// `Debug` 是超集要求：配置结构体（[`crate::controlled::ControlledConfig`]）派生了 `Debug`。
pub trait VideoEncoderFactory: Send + Sync + std::fmt::Debug {
    /// 本工厂产出的 codec 标识。
    #[must_use]
    fn codec(&self) -> CodecId;

    /// 创建一个编码 `width × height` 的编码器实例。
    ///
    /// # Errors
    /// 尺寸非法或底层编码器初始化失败时返回错误。
    fn create(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>>;

    /// 本工厂是否支持创建 H.265 4:4:4 编码器（`CodecOffer.h265_444` 的协商依据）。
    ///
    /// 默认 `false`：只有硬件 NVENC 等真正支持 HEVC 4:4:4 的后端才覆盖。
    fn supports_h265_444(&self) -> bool {
        false
    }

    /// 创建一个 H.265 4:4:4（8-bit，Format Range Extensions profile）编码器实例。
    ///
    /// 会话协商到 HEVC 4:4:4 时被控端用本方法创建编码器；失败按既有回退链
    /// （H.265 → H.264 → VP9）运行时降级。
    ///
    /// # Errors
    /// 本工厂不支持 4:4:4、尺寸非法或底层编码器初始化失败时返回错误。
    fn create_h265_444(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        let _ = (width, height, target_bitrate_kbps, max_fps);
        Err(RemoteError::Platform(
            "本工厂不支持 H.265 4:4:4 编码".to_owned(),
        ))
    }
}

/// 解码器工厂：控制器按协商结果创建解码器实例。
pub trait VideoDecoderFactory: Send + Sync + std::fmt::Debug {
    /// 本工厂产出的 codec 标识。
    #[must_use]
    fn codec(&self) -> CodecId;

    /// 创建一个解码器实例。
    ///
    /// # Errors
    /// 底层解码器初始化失败时返回错误。
    fn create(&self) -> RemoteResult<Box<dyn VideoDecoderApi>>;

    /// 本工厂的 H.265 解码器是否支持 4:4:4 码流（`CodecOffer.h265_444` 的依据）。
    ///
    /// 默认 `false`。为 `true` 时该解码器必须同时能解 4:2:0 与 4:4:4 的 `H265` 码流。
    fn supports_h265_444(&self) -> bool {
        false
    }
}

impl VideoEncoderApi for VideoEncoder {
    fn dimensions(&self) -> (u32, u32) {
        VideoEncoder::dimensions(self)
    }

    fn bitrate_kbps(&self) -> u32 {
        VideoEncoder::bitrate_kbps(self)
    }

    fn fps(&self) -> u32 {
        VideoEncoder::fps(self)
    }

    fn set_bitrate(&mut self, kbps: u32) -> RemoteResult<()> {
        VideoEncoder::set_bitrate(self, kbps)
    }

    fn set_fps(&mut self, fps: u8) -> RemoteResult<()> {
        VideoEncoder::set_fps(self, fps)
    }

    fn encode(
        &mut self,
        rgba: &[u8],
        src_width: u32,
        src_height: u32,
        force_keyframe: bool,
    ) -> RemoteResult<EncodedVideo> {
        VideoEncoder::encode(self, rgba, src_width, src_height, force_keyframe)
    }

    /// VP9 4:4:4 纯软件编码（`backend = "libvpx"`、`gpu_input = false`）。
    fn info(&self) -> crate::screen::EncoderInfo {
        VideoEncoder::info(self)
    }
}

impl VideoDecoderApi for VideoDecoder {
    fn decode(&mut self, data: &[u8]) -> RemoteResult<Option<DecodedVideoFrame>> {
        VideoDecoder::decode(self, data)
    }

    /// VP9 纯软件解码（`backend = "libvpx"`、`hardware = false`）。
    fn info(&self) -> crate::screen::DecoderInfo {
        VideoDecoder::info(self)
    }
}

/// 默认（VP9 profile 1 4:4:4）编码器工厂。
#[derive(Debug, Default, Clone, Copy)]
pub struct Vp9EncoderFactory;

impl VideoEncoderFactory for Vp9EncoderFactory {
    fn codec(&self) -> CodecId {
        CodecId::Vp9
    }

    fn create(
        &self,
        width: u32,
        height: u32,
        target_bitrate_kbps: u32,
        max_fps: u8,
    ) -> RemoteResult<Box<dyn VideoEncoderApi>> {
        Ok(Box::new(VideoEncoder::new(
            width,
            height,
            target_bitrate_kbps,
            max_fps,
        )?))
    }
}

/// 默认（VP9 profile 1 4:4:4）解码器工厂。
#[derive(Debug, Default, Clone, Copy)]
pub struct Vp9DecoderFactory;

impl VideoDecoderFactory for Vp9DecoderFactory {
    fn codec(&self) -> CodecId {
        CodecId::Vp9
    }

    fn create(&self) -> RemoteResult<Box<dyn VideoDecoderApi>> {
        Ok(Box::new(VideoDecoder::new()?))
    }
}

/// 取默认 VP9 编码器工厂（未注入硬件实现时使用）。
#[must_use]
pub fn vp9_encoder_factory() -> Arc<dyn VideoEncoderFactory> {
    Arc::new(Vp9EncoderFactory)
}

/// 取默认 VP9 解码器工厂（未注入硬件实现时使用）。
#[must_use]
pub fn vp9_decoder_factory() -> Arc<dyn VideoDecoderFactory> {
    Arc::new(Vp9DecoderFactory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::MAX_FRAME_DIM;

    /// 造一帧带纹理的 RGBA（纯色会让编码器退化）。
    fn textured(width: u32, height: u32) -> Vec<u8> {
        let mut rgba = Vec::with_capacity((width * height) as usize * 4);
        for y in 0..height {
            for x in 0..width {
                rgba.push(u8::try_from((x * 3) % 256).unwrap_or(0));
                rgba.push(u8::try_from((y * 5) % 256).unwrap_or(0));
                rgba.push(u8::try_from((x + y) % 256).unwrap_or(0));
                rgba.push(255);
            }
        }
        rgba
    }

    #[test]
    fn vp9_factories_report_their_codec() {
        assert_eq!(Vp9EncoderFactory.codec(), CodecId::Vp9);
        assert_eq!(Vp9DecoderFactory.codec(), CodecId::Vp9);
        assert_eq!(vp9_encoder_factory().codec(), CodecId::Vp9);
        assert_eq!(vp9_decoder_factory().codec(), CodecId::Vp9);
    }

    #[test]
    fn trait_objects_roundtrip_a_frame() {
        let (w, h) = (64u32, 48u32);
        let mut enc = Vp9EncoderFactory.create(w, h, 800, 12).expect("创建编码器");
        assert_eq!(enc.dimensions(), (w, h));
        assert_eq!(enc.bitrate_kbps(), 800);
        assert_eq!(enc.fps(), 12);
        let out = enc.encode(&textured(w, h), w, h, true).expect("编码应成功");
        assert!(out.keyframe, "首帧应为关键帧");
        assert!(!out.is_empty());

        let mut dec = Vp9DecoderFactory.create().expect("创建解码器");
        let frame = dec
            .decode(&out.data)
            .expect("解码应成功")
            .expect("应有输出帧");
        assert_eq!((frame.width, frame.height), (w, h));
        assert_eq!(frame.rgba.len(), (w * h) as usize * 4);
    }

    #[test]
    fn trait_object_supports_online_reconfiguration() {
        let mut enc = Vp9EncoderFactory
            .create(64, 48, 800, 12)
            .expect("创建编码器");
        enc.set_bitrate(400).expect("在线改码率");
        enc.set_fps(8).expect("在线改帧率");
        assert_eq!(enc.bitrate_kbps(), 400);
        assert_eq!(enc.fps(), 8);
    }

    #[test]
    fn factory_rejects_invalid_dimensions() {
        assert!(Vp9EncoderFactory.create(0, 48, 800, 12).is_err());
        assert!(Vp9EncoderFactory
            .create(MAX_FRAME_DIM + 1, 48, 800, 12)
            .is_err());
    }
}
