//! Android **MediaCodec** H.264 / H.265 硬件解码（控制器侧）。
//!
//! 本 crate 把 Android NDK 的 `AMediaCodec` 包装成 `rust-tunnel-remote` 的
//! [`VideoDecoderApi`](rust_tunnel_remote::VideoDecoderApi) 实现，供 Android 控制器
//! （`crates/controller-core` / `crates/android-jni`）在协商到 H.264 / H.265 时注入。
//!
//! # 提供什么
//!
//! - [`h264_decoder_factory`] / [`h265_decoder_factory`]：两个解码器工厂，装配进
//!   `RemoteManagerConfig::{h264_decoder_factory, h265_decoder_factory}`。
//! - [`codec_available`]：创建式能力探测（真的能建出对应 codec 的解码器才返回 `true`）。
//!
//! # 数据流
//!
//! 双通路（由 [`surface_decode_enabled`] 与渲染槽位是否就绪决定）：
//!
//! ```text
//! VideoPacket.data（4 字节大端长度前缀 + 负载 的拼接）
//!   └─ nal::access_units        → 若干 Annex B 访问单元（补/规整 00 00 00 01 起始码）
//!        ├─ Surface 输出（默认）：AMediaCodec(configure surface=解码 Surface)
//!        │    └─ releaseOutputBuffer(render=true) → SurfaceTexture（OES 纹理）
//!        │         └─ DecodedVideoFrame { rgba: [], nv12: None }（哨兵帧，只唤醒渲染线程）
//!        └─ ByteBuffer 回退：AMediaCodec(configure surface=null)
//!             └─ nv12::pack_*   → 紧包 NV12（去 stride/slice 填充，I420 则交织 U/V）
//!                  └─ DecodedVideoFrame { nv12: Some(..), rgba: [] }
//! ```
//!
//! # 平台
//!
//! FFI 与真实引擎仅在 `target_os = "android"` 编译；其它平台只编译纯逻辑
//! （`nal` / `nv12` / `surface` 的路由与信用逻辑）以便在宿主上单测，
//! [`codec_available`] 恒为 `false`，Surface 槽位的 `install` / `acquire_lease` 恒返回
//! `None`。
//!
//! # 编码器尺寸
//!
//! 线上尺寸由对端协商（H.264/H.265 固定 4:2:0、BT.709 limited）。`configure(width,
//! height)` 告诉解码器编码尺寸；MediaCodec 的可见尺寸可能与编码尺寸略有差异（宏块/
//! CTU 对齐），本层按输出格式上报的宽高裁剪，仍需真机确认具体设备是否已应用裁剪。

// 非 Android 平台只编译纯逻辑用于宿主单测；FFI 使用点在 `cfg(target_os = "android")`
// 之外不可见，故整体放行 dead_code（真正使用的代码在 Android 上全部有调用点）。
#![cfg_attr(
    not(target_os = "android"),
    allow(
        dead_code,
        reason = "非 Android 平台只编译纯逻辑，FFI 使用点在 cfg 外不可见"
    )
)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod decoder;
mod nal;
mod nv12;
pub mod surface;

#[cfg(target_os = "android")]
mod ffi;

use rust_tunnel_remote::{CodecId, VideoDecoderFactory};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use crate::decoder::MediaCodecDecoderFactory;
use crate::nal::Syntax;
pub use crate::surface::{set_surface_decode, surface_decode_enabled, DecoderSurface, CREDIT_WAIT};

/// 256×256 HEVC Format Range Extensions（4:4:4，8-bit）探测码流：4 个带 4 字节大端长度前缀的
/// 访问单元（IDR + 3 个 P 帧，共 304 字节），与 `crates/win-video/src/decode/mod.rs` 的
/// `HEVC_444_PROBE_STREAM` 同源（RTX 5070 Ti / NVENC 13.1 生成）。
///
/// 仅用于 [`hevc_444_available`]：验证本机 MediaCodec HEVC 解码器真的能解 4:4:4 并输出
/// 4:4:4 格式的帧。
pub(crate) const HEVC_444_PROBE_STREAM: &[u8] = &[
    0x00, 0x00, 0x00, 0xC7, 0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x04, 0x08,
    0x00, 0x00, 0x03, 0x00, 0x9E, 0x08, 0x00, 0x00, 0x03, 0x00, 0x00, 0x3C, 0x97, 0x02, 0x40, 0x00,
    0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9E, 0x08, 0x00, 0x00,
    0x03, 0x00, 0x00, 0x3C, 0x90, 0x01, 0x01, 0x00, 0x80, 0xB2, 0xCB, 0xA5, 0x21, 0x08, 0xC8, 0xBF,
    0xF1, 0x80, 0xB5, 0x01, 0x01, 0x01, 0x04, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00,
    0x78, 0x20, 0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xC1, 0x93, 0x71, 0x83, 0x00, 0xCC, 0x90, 0x00,
    0x00, 0x00, 0x01, 0x26, 0x01, 0xAF, 0x04, 0x38, 0x29, 0x21, 0x8B, 0xA7, 0x9B, 0xF4, 0xDF, 0xFF,
    0xFC, 0xE7, 0xF6, 0x5E, 0x73, 0x5B, 0x79, 0x22, 0x4E, 0xD5, 0xA6, 0x6E, 0x26, 0xF2, 0xFA, 0x12,
    0xE2, 0xE0, 0x08, 0x4A, 0x80, 0x00, 0x09, 0x8F, 0xF5, 0x6F, 0x9E, 0xC1, 0xD2, 0xFD, 0xAC, 0x73,
    0xFF, 0xE9, 0x51, 0xD8, 0xD8, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00,
    0x4E, 0xF6, 0x68, 0x00, 0x00, 0x03, 0x00, 0x08, 0x79, 0xB8, 0x00, 0x00, 0x03, 0x00, 0x63, 0x18,
    0x00, 0x00, 0x03, 0x00, 0x0A, 0x0C, 0x38, 0x00, 0x00, 0x03, 0x01, 0x42, 0xC7, 0x00, 0x00, 0x03,
    0x00, 0x2D, 0x1F, 0x40, 0x00, 0x00, 0x06, 0x77, 0x20, 0x02, 0x3E, 0x00, 0x00, 0x00, 0x1D, 0x00,
    0x00, 0x00, 0x01, 0x02, 0x01, 0xD0, 0x08, 0xBF, 0xA0, 0x87, 0x4B, 0x7E, 0x00, 0x00, 0x03, 0x00,
    0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x40, 0x40, 0x00, 0x00, 0x00, 0x1E,
    0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0xD0, 0x10, 0xFF, 0xD2, 0x08, 0x70, 0x4B, 0x7E, 0x00, 0x00,
    0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x40, 0x40, 0x00, 0x00,
    0x00, 0x1E, 0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0xD0, 0x18, 0x4F, 0xFD, 0xA0, 0x87, 0x4B, 0x7E,
    0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x40, 0x40,
];

/// 本机 HEVC 4:4:4 解码能力探测结果（一次，失败不重试）。
static HEVC_444_PROBED: OnceLock<bool> = OnceLock::new();

/// 是否允许向被控端声明 HEVC 4:4:4 解码能力（Android 设置页「文字优先 4:4:4」开关，默认关闭）。
static H265_444_ENABLED: AtomicBool = AtomicBool::new(false);

/// 探测本机 MediaCodec 是否真的能解 HEVC 4:4:4（真实解码内置探测码流，结果缓存）。
///
/// 非 Android 平台恒为 `false`（没有 MediaCodec）。调用方据此决定 `CodecOffer.h265_444`，
/// 避免「协商到 HEVC 4:4:4 却在解码时才失败」。
#[must_use]
pub fn hevc_444_available() -> bool {
    #[cfg(target_os = "android")]
    {
        *HEVC_444_PROBED.get_or_init(crate::ffi::probe_hevc_444_decode)
    }
    #[cfg(not(target_os = "android"))]
    {
        false
    }
}

/// 设置是否声明 HEVC 4:4:4 解码能力（只影响下一次会话的 `CodecOffer`）。
///
/// 关闭时即使设备支持也不声明，协商回退到 VP9（4:4:4 软件）或 H.265 4:2:0。
pub fn set_h265_444_enabled(enabled: bool) {
    H265_444_ENABLED.store(enabled, Ordering::Relaxed);
}

/// 当前的 HEVC 4:4:4 声明开关（默认 `false`）。
#[must_use]
pub fn h265_444_enabled() -> bool {
    H265_444_ENABLED.load(Ordering::Relaxed)
}

/// H.264 / AVC 硬件解码器工厂（`AMediaCodec` 的 `video/avc`），不接收 Surface 槽位。
///
/// 装配进 `RemoteManagerConfig::h264_decoder_factory`；`codec()` 返回
/// [`CodecId::H264`]，`create()` 返回惰性解码器。等价于
/// [`h264_decoder_factory_with_surface`]`(None)`，解码输出只走 ByteBuffer。
#[must_use]
pub fn h264_decoder_factory() -> Arc<dyn VideoDecoderFactory> {
    h264_decoder_factory_with_surface(None)
}

/// H.264 / AVC 硬件解码器工厂，可注入渲染线程派发的解码输出 Surface 槽位。
///
/// `surface` 为 `Some(slot)` 时解码器优先走 Surface 零拷贝输出（槽位为空或 configure
/// 失败时自动回退 ByteBuffer）；为 `None` 时与 [`h264_decoder_factory`] 等价。
#[must_use]
pub fn h264_decoder_factory_with_surface(
    surface: Option<Arc<DecoderSurface>>,
) -> Arc<dyn VideoDecoderFactory> {
    Arc::new(MediaCodecDecoderFactory::new(Syntax::H264, surface))
}

/// H.265 / HEVC 硬件解码器工厂（`AMediaCodec` 的 `video/hevc`），不接收 Surface 槽位。
///
/// 装配进 `RemoteManagerConfig::h265_decoder_factory`；`codec()` 返回
/// [`CodecId::H265`]。设备不具备 HEVC 解码器时，[`codec_available`] 返回 `false`，
/// 控制器据此不声明 H.265、协商回退 H.264。等价于
/// [`h265_decoder_factory_with_surface`]`(None)`，解码输出只走 ByteBuffer。
#[must_use]
pub fn h265_decoder_factory() -> Arc<dyn VideoDecoderFactory> {
    h265_decoder_factory_with_surface(None)
}

/// H.265 / HEVC 硬件解码器工厂，可注入渲染线程派发的解码输出 Surface 槽位。
///
/// `surface` 为 `Some(slot)` 时解码器优先走 Surface 零拷贝输出（槽位为空或 configure
/// 失败时自动回退 ByteBuffer）；为 `None` 时与 [`h265_decoder_factory`] 等价。
#[must_use]
pub fn h265_decoder_factory_with_surface(
    surface: Option<Arc<DecoderSurface>>,
) -> Arc<dyn VideoDecoderFactory> {
    Arc::new(MediaCodecDecoderFactory::new(Syntax::H265, surface))
}

/// 创建式能力探测：**真的能建出**对应 codec 的解码器才返回 `true`。
///
/// - `CodecId::H264` / `CodecId::H265`：在 Android 上调用
///   `AMediaCodec_createDecoderByType`，非空即视为可用（随即释放）。
/// - `CodecId::Vp9` 或非 Android 平台：恒为 `false`（本 crate 只做 H.264/H.265）。
///
/// 控制器用它决定 `CodecOffer` 里是否声明对应硬件 codec，避免「协商到某 codec 却在
/// 解码时才失败」。
#[must_use]
pub fn codec_available(codec: CodecId) -> bool {
    #[cfg(target_os = "android")]
    {
        match Syntax::from_codec_id(codec) {
            Some(syntax) => crate::ffi::probe_available(syntax),
            None => false,
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        // 非 Android 平台没有 MediaCodec：无论哪个 codec 都不可用。
        let _ = codec;
        false
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::nal;

    /// 探测码流必须能被现有 NAL 层拆成 4 个访问单元，且首帧带 VPS/SPS/PPS。
    #[test]
    fn hevc_444_probe_stream_parses_into_parameter_sets_and_frames() {
        let units = nal::access_units(HEVC_444_PROBE_STREAM).expect("探测码流应可解析");
        assert_eq!(units.len(), 4, "探测流应为 IDR + 3 个 P 帧");
        assert!(
            nal::has_parameter_sets(&units[0], nal::Syntax::H265),
            "首帧应内联 VPS/SPS/PPS"
        );
        let csd = nal::parameter_sets(&units[0], nal::Syntax::H265);
        assert!(csd.len() > 20, "参数集提取结果过短：{}", csd.len());
    }
}
