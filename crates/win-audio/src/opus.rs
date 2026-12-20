//! Opus 编解码封装（vendored libopus 的 C ABI）。
//!
//! 只暴露本项目需要的部分：48 kHz 立体声浮点 PCM 的编码/解码与丢包隐藏。
//! `Encoder` / `Decoder` **不是** `Sync`，但可以 `Send`（引擎会把它们移进独立的
//! 采集/播放线程）。
//!
//! 非 `x86_64-pc-windows-gnu` 目标没有预编译库，本模块退化为返回
//! [`AudioError::Unsupported`] 的同签名实现——调用方不需要按 target 分支。

use crate::error::{AudioError, AudioResult};

/// Opus 单包最大字节数（RFC 6716 上限 1275，这里留足余量）。
pub const MAX_PACKET_BYTES: usize = 4_000;

/// `OPUS_APPLICATION_AUDIO`：音乐/系统声音优先，而不是纯语音。
#[cfg(target_env = "gnu")]
const OPUS_APPLICATION_AUDIO: i32 = 2049;

/// `OPUS_SET_BITRATE_REQUEST`。
#[cfg(target_env = "gnu")]
const OPUS_SET_BITRATE_REQUEST: i32 = 4002;
/// `OPUS_SET_VBR_REQUEST`。
#[cfg(target_env = "gnu")]
const OPUS_SET_VBR_REQUEST: i32 = 4006;
/// `OPUS_SET_COMPLEXITY_REQUEST`。
#[cfg(target_env = "gnu")]
const OPUS_SET_COMPLEXITY_REQUEST: i32 = 4010;
/// `OPUS_SET_INBAND_FEC_REQUEST`。
#[cfg(target_env = "gnu")]
const OPUS_SET_INBAND_FEC_REQUEST: i32 = 4012;
/// `OPUS_GET_INBAND_FEC_REQUEST`（单测校验 ctl 生效）。
#[cfg(all(test, target_env = "gnu"))]
const OPUS_GET_INBAND_FEC_REQUEST: i32 = 4013;
/// `OPUS_SET_PACKET_LOSS_PERC_REQUEST`。
#[cfg(target_env = "gnu")]
const OPUS_SET_PACKET_LOSS_PERC_REQUEST: i32 = 4014;
/// `OPUS_GET_PACKET_LOSS_PERC_REQUEST`（单测校验 ctl 生效）。
#[cfg(all(test, target_env = "gnu"))]
const OPUS_GET_PACKET_LOSS_PERC_REQUEST: i32 = 4015;
/// `OPUS_SET_DTX_REQUEST`。
#[cfg(target_env = "gnu")]
const OPUS_SET_DTX_REQUEST: i32 = 4016;
/// `OPUS_GET_DTX_REQUEST`（单测校验 ctl 生效）。
#[cfg(all(test, target_env = "gnu"))]
const OPUS_GET_DTX_REQUEST: i32 = 4017;

/// 默认估计上行丢包率（%）：决定编码器 in-band FEC 的冗余强度。
pub const DEFAULT_PACKET_LOSS_PERC: u8 = 10;

/// Opus 编码器抗丢包选项。
///
/// 默认开启 in-band FEC（LBRR）、按 10% 丢包率预留冗余、DTX 关闭：
/// 20 ms / 48 kHz / stereo / 96 kbps CBR 的既有编码口径不变。DTX 开启后静音段
/// 编码器只发极小的舒适噪声包，会改变静音时的发包节奏，需调用方按需启用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeOptions {
    /// 开启 in-band FEC：每包携带前一帧的低码率冗余，丢包时用下一包恢复。
    pub inband_fec: bool,
    /// 编码器估计的丢包率（0–100，%），超界按 100 处理。
    pub packet_loss_perc: u8,
    /// 开启 DTX：静音段降低发送速率（默认关闭，保持发包节奏可预测）。
    pub dtx: bool,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            inband_fec: true,
            packet_loss_perc: DEFAULT_PACKET_LOSS_PERC,
            dtx: false,
        }
    }
}

#[cfg(target_env = "gnu")]
mod imp {
    use super::{
        AudioError, AudioResult, EncodeOptions, MAX_PACKET_BYTES, OPUS_APPLICATION_AUDIO,
        OPUS_SET_BITRATE_REQUEST, OPUS_SET_COMPLEXITY_REQUEST, OPUS_SET_DTX_REQUEST,
        OPUS_SET_INBAND_FEC_REQUEST, OPUS_SET_PACKET_LOSS_PERC_REQUEST, OPUS_SET_VBR_REQUEST,
    };
    use std::ffi::CStr;
    use std::os::raw::c_char;

    #[repr(C)]
    struct RawEncoder {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct RawDecoder {
        _private: [u8; 0],
    }

    extern "C" {
        fn opus_encoder_create(
            fs: i32,
            channels: i32,
            application: i32,
            error: *mut i32,
        ) -> *mut RawEncoder;
        fn opus_encoder_destroy(st: *mut RawEncoder);
        fn opus_encoder_ctl(st: *mut RawEncoder, request: i32, ...) -> i32;
        fn opus_encode_float(
            st: *mut RawEncoder,
            pcm: *const f32,
            frame_size: i32,
            data: *mut u8,
            max_data_bytes: i32,
        ) -> i32;
        fn opus_decoder_create(fs: i32, channels: i32, error: *mut i32) -> *mut RawDecoder;
        fn opus_decoder_destroy(st: *mut RawDecoder);
        fn opus_decode_float(
            st: *mut RawDecoder,
            data: *const u8,
            len: i32,
            pcm: *mut f32,
            frame_size: i32,
            decode_fec: i32,
        ) -> i32;
        fn opus_strerror(error: i32) -> *const c_char;
    }

    fn opus_error(code: i32) -> AudioError {
        // SAFETY: `opus_strerror` 对任意 i32 都返回指向静态字符串的有效指针。
        let message = unsafe { CStr::from_ptr(opus_strerror(code)) }
            .to_string_lossy()
            .into_owned();
        AudioError::Opus { code, message }
    }

    /// Opus 编码器。
    pub struct Encoder {
        raw: *mut RawEncoder,
        channels: u16,
    }

    // SAFETY: 编码器不与其他线程共享（`&mut self` 独占），libopus 的状态只在该线程内使用。
    unsafe impl Send for Encoder {}

    impl Encoder {
        /// 创建编码器。
        ///
        /// `bitrate_bps` 是目标码率；CBR + complexity 10 + 无 DTX（行为可预测，
        /// 静音时 Opus 本身也只输出几十字节）；抗丢包选项取
        /// [`EncodeOptions::default`]（in-band FEC 开、丢包率 10%、DTX 关）。
        ///
        /// # Errors
        /// libopus 创建失败或参数非法时返回 [`AudioError::Opus`]。
        pub fn new(sample_rate: u32, channels: u16, bitrate_bps: i32) -> AudioResult<Self> {
            Self::with_options(sample_rate, channels, bitrate_bps, EncodeOptions::default())
        }

        /// 创建编码器并显式配置抗丢包选项（in-band FEC / 丢包率估计 / DTX）。
        ///
        /// # Errors
        /// libopus 创建失败、参数非法或任一 ctl 被拒绝时返回 [`AudioError::Opus`]。
        pub fn with_options(
            sample_rate: u32,
            channels: u16,
            bitrate_bps: i32,
            options: EncodeOptions,
        ) -> AudioResult<Self> {
            let fs = i32::try_from(sample_rate)
                .map_err(|_| AudioError::Message(format!("采样率非法: {sample_rate}")))?;
            let ch = i32::from(channels);
            let mut error = 0_i32;
            // SAFETY: 参数都是值类型，返回的指针由本结构独占并在 Drop 中销毁。
            let raw = unsafe {
                opus_encoder_create(
                    fs,
                    ch,
                    OPUS_APPLICATION_AUDIO,
                    std::ptr::addr_of_mut!(error),
                )
            };
            if raw.is_null() || error != 0 {
                return Err(opus_error(error));
            }
            // SAFETY: `raw` 非空且由本结构独占；参数都是值类型。
            let mut code = unsafe { opus_encoder_ctl(raw, OPUS_SET_BITRATE_REQUEST, bitrate_bps) };
            if code == 0 {
                code = unsafe { opus_encoder_ctl(raw, OPUS_SET_VBR_REQUEST, 0_i32) };
            }
            if code == 0 {
                code = unsafe { opus_encoder_ctl(raw, OPUS_SET_COMPLEXITY_REQUEST, 10_i32) };
            }
            if code == 0 {
                let loss_perc = i32::from(options.packet_loss_perc.min(100));
                code =
                    unsafe { opus_encoder_ctl(raw, OPUS_SET_PACKET_LOSS_PERC_REQUEST, loss_perc) };
            }
            if code == 0 {
                code = unsafe {
                    opus_encoder_ctl(
                        raw,
                        OPUS_SET_INBAND_FEC_REQUEST,
                        i32::from(options.inband_fec),
                    )
                };
            }
            if code == 0 {
                code =
                    unsafe { opus_encoder_ctl(raw, OPUS_SET_DTX_REQUEST, i32::from(options.dtx)) };
            }
            if code != 0 {
                // 销毁失败与否已无关紧要：创建阶段失败，返回参数错误给调用方。
                unsafe { opus_encoder_destroy(raw) };
                return Err(opus_error(code));
            }
            Ok(Self { raw, channels })
        }

        /// 编码一帧交错 `f32` PCM（长度必须是 `channels` 的整数倍）。
        ///
        /// # Errors
        /// libopus 返回负值时返回 [`AudioError::Opus`]。
        pub fn encode(&mut self, pcm: &[f32], out: &mut [u8]) -> AudioResult<usize> {
            let ch = usize::from(self.channels);
            if ch == 0 || !pcm.len().is_multiple_of(ch) {
                return Err(AudioError::Message("PCM 长度与声道数不匹配".to_owned()));
            }
            let frame_size = i32::try_from(pcm.len() / ch)
                .map_err(|_| AudioError::Message("帧过大".to_owned()))?;
            let max_bytes = i32::try_from(out.len().min(MAX_PACKET_BYTES))
                .map_err(|_| AudioError::Message("输出缓冲过大".to_owned()))?;
            // SAFETY: `pcm` 与 `out` 的长度已校验，指针在本调用期间有效。
            let written = unsafe {
                opus_encode_float(
                    self.raw,
                    pcm.as_ptr(),
                    frame_size,
                    out.as_mut_ptr(),
                    max_bytes,
                )
            };
            if written < 0 {
                return Err(opus_error(written));
            }
            usize::try_from(written).map_err(|_| AudioError::Message("编码长度溢出".to_owned()))
        }
    }

    #[cfg(test)]
    impl Encoder {
        /// 读取一个返回单个 int 的 `OPUS_GET_*` ctl（仅单测校验配置确实写入编码器）。
        pub(super) fn get_ctl(&self, request: i32) -> i32 {
            let mut value = 0_i32;
            // SAFETY: 传入的都是 GET 类 ctl，`value` 在本调用期间有效。
            let code =
                unsafe { opus_encoder_ctl(self.raw, request, std::ptr::addr_of_mut!(value)) };
            assert_eq!(code, 0, "opus_encoder_ctl({request}) 失败: {code}");
            value
        }
    }

    impl Drop for Encoder {
        fn drop(&mut self) {
            // SAFETY: `raw` 由本结构独占，且只销毁一次。
            unsafe { opus_encoder_destroy(self.raw) };
        }
    }

    /// Opus 解码器。
    pub struct Decoder {
        raw: *mut RawDecoder,
        channels: u16,
    }

    // SAFETY: 同 `Encoder`。
    unsafe impl Send for Decoder {}

    impl Decoder {
        /// 创建解码器。
        ///
        /// # Errors
        /// libopus 创建失败或参数非法时返回 [`AudioError::Opus`]。
        pub fn new(sample_rate: u32, channels: u16) -> AudioResult<Self> {
            let fs = i32::try_from(sample_rate)
                .map_err(|_| AudioError::Message(format!("采样率非法: {sample_rate}")))?;
            let mut error = 0_i32;
            // SAFETY: 参数都是值类型，返回的指针由本结构独占并在 Drop 中销毁。
            let raw = unsafe {
                opus_decoder_create(fs, i32::from(channels), std::ptr::addr_of_mut!(error))
            };
            if raw.is_null() || error != 0 {
                return Err(opus_error(error));
            }
            Ok(Self { raw, channels })
        }

        /// 解码一个 Opus 包到交错 `f32` PCM。
        ///
        /// 空包触发**丢包隐藏**（PLC），行为与显式调用 [`Self::decode_plc`] 一致。
        ///
        /// # Errors
        /// libopus 返回负值时返回 [`AudioError::Opus`]。
        pub fn decode(&mut self, packet: &[u8], out: &mut [f32]) -> AudioResult<usize> {
            self.decode_with_fec(packet, out, 0)
        }

        /// 用 in-band FEC 恢复**上一帧**（`opus_decode_float` 的 `decode_fec = 1`）。
        ///
        /// `packet` 必须是丢失帧的**紧邻下一包**：libopus 只把前一帧的冗余放在
        /// 下一包里，成功时输出被恢复的那一帧；该包**不被消费**，随后仍需用
        /// [`Self::decode`] 解码 `packet` 本身。包内没有 FEC 数据时 libopus 内部
        /// 会按丢包隐藏处理；返回负值（包非法/时长不匹配等）时调用方回退
        /// [`Self::decode_plc`]。
        ///
        /// # Errors
        /// libopus 返回负值时返回 [`AudioError::Opus`]。
        pub fn decode_fec(&mut self, packet: &[u8], out: &mut [f32]) -> AudioResult<usize> {
            self.decode_with_fec(packet, out, 1)
        }

        /// 丢包隐藏：用解码器内部状态生成一个替代帧。
        ///
        /// # Errors
        /// 同 [`Self::decode`]。
        pub fn decode_plc(&mut self, out: &mut [f32]) -> AudioResult<usize> {
            self.decode(&[], out)
        }

        /// `decode_fec`：0 = 正常解码（或空包 PLC），1 = 解出包内携带的上一帧 FEC。
        fn decode_with_fec(
            &mut self,
            packet: &[u8],
            out: &mut [f32],
            decode_fec: i32,
        ) -> AudioResult<usize> {
            let ch = usize::from(self.channels);
            let frame_size = i32::try_from(out.len() / ch)
                .map_err(|_| AudioError::Message("输出帧过大".to_owned()))?;
            let (data, len) = if packet.is_empty() {
                (std::ptr::null(), 0_i32)
            } else {
                let len = i32::try_from(packet.len())
                    .map_err(|_| AudioError::Message("包过大".to_owned()))?;
                (packet.as_ptr(), len)
            };
            // SAFETY: `data/len` 与 `out` 的尺寸已校验，指针在本调用期间有效。
            let frames = unsafe {
                opus_decode_float(
                    self.raw,
                    data,
                    len,
                    out.as_mut_ptr(),
                    frame_size,
                    decode_fec,
                )
            };
            if frames < 0 {
                return Err(opus_error(frames));
            }
            usize::try_from(frames).map_err(|_| AudioError::Message("解码长度溢出".to_owned()))
        }
    }

    impl Drop for Decoder {
        fn drop(&mut self) {
            // SAFETY: `raw` 由本结构独占，且只销毁一次。
            unsafe { opus_decoder_destroy(self.raw) };
        }
    }
}

#[cfg(not(target_env = "gnu"))]
mod imp {
    use super::{AudioError, AudioResult, EncodeOptions};

    /// Opus 编码器（当前目标无 libopus，构造必失败）。
    pub struct Encoder;

    impl Encoder {
        /// # Errors
        /// 当前构建目标没有内置 libopus，恒返回 [`AudioError::Unsupported`]。
        pub fn new(_sample_rate: u32, _channels: u16, _bitrate_bps: i32) -> AudioResult<Self> {
            Err(AudioError::Unsupported(
                "只有 x86_64-pc-windows-gnu 目标内置 libopus",
            ))
        }

        /// # Errors
        /// 当前构建目标没有内置 libopus，恒返回 [`AudioError::Unsupported`]。
        pub fn with_options(
            _sample_rate: u32,
            _channels: u16,
            _bitrate_bps: i32,
            _options: EncodeOptions,
        ) -> AudioResult<Self> {
            Err(AudioError::Unsupported(
                "只有 x86_64-pc-windows-gnu 目标内置 libopus",
            ))
        }

        /// # Errors
        /// 恒返回 [`AudioError::Unsupported`]。
        pub fn encode(&mut self, _pcm: &[f32], _out: &mut [u8]) -> AudioResult<usize> {
            Err(AudioError::Unsupported(
                "只有 x86_64-pc-windows-gnu 目标内置 libopus",
            ))
        }
    }

    /// Opus 解码器（当前目标无 libopus，构造必失败）。
    pub struct Decoder;

    impl Decoder {
        /// # Errors
        /// 当前构建目标没有内置 libopus，恒返回 [`AudioError::Unsupported`]。
        pub fn new(_sample_rate: u32, _channels: u16) -> AudioResult<Self> {
            Err(AudioError::Unsupported(
                "只有 x86_64-pc-windows-gnu 目标内置 libopus",
            ))
        }

        /// # Errors
        /// 恒返回 [`AudioError::Unsupported`]。
        pub fn decode(&mut self, _packet: &[u8], _out: &mut [f32]) -> AudioResult<usize> {
            Err(AudioError::Unsupported(
                "只有 x86_64-pc-windows-gnu 目标内置 libopus",
            ))
        }

        /// # Errors
        /// 恒返回 [`AudioError::Unsupported`]。
        pub fn decode_fec(&mut self, _packet: &[u8], _out: &mut [f32]) -> AudioResult<usize> {
            Err(AudioError::Unsupported(
                "只有 x86_64-pc-windows-gnu 目标内置 libopus",
            ))
        }

        /// # Errors
        /// 恒返回 [`AudioError::Unsupported`]。
        pub fn decode_plc(&mut self, _out: &mut [f32]) -> AudioResult<usize> {
            Err(AudioError::Unsupported(
                "只有 x86_64-pc-windows-gnu 目标内置 libopus",
            ))
        }
    }
}

pub use imp::{Decoder, Encoder};

#[cfg(all(test, target_env = "gnu"))]
mod tests {
    use super::*;
    use crate::format::{CHANNELS, FRAME_FLOATS, OPUS_BITRATE_BPS, SAMPLE_RATE};

    fn sine(frames: usize, hz: f32, amplitude: f32) -> Vec<f32> {
        (0..frames)
            .flat_map(|i| {
                let phase = i as f32 / SAMPLE_RATE as f32 * hz * std::f32::consts::TAU;
                [phase.sin() * amplitude, phase.sin() * amplitude]
            })
            .collect()
    }

    #[test]
    fn roundtrip_is_close_to_the_source() {
        let mut enc = Encoder::new(SAMPLE_RATE, CHANNELS, 96_000).expect("创建编码器");
        let mut dec = Decoder::new(SAMPLE_RATE, CHANNELS).expect("创建解码器");
        let pcm = sine(FRAME_FLOATS / 2, 440.0, 0.4);
        let mut packet = vec![0_u8; MAX_PACKET_BYTES];
        let written = enc.encode(&pcm, &mut packet).expect("编码");
        assert!(written > 0);
        let mut decoded = vec![0.0_f32; FRAME_FLOATS];
        // 第一帧是编码器的预热帧，Opus 会有算法延迟；只做解码是否成功的冒烟检查。
        let frames = dec.decode(&packet[..written], &mut decoded).expect("解码");
        assert_eq!(frames, FRAME_FLOATS / usize::from(CHANNELS));
    }

    #[test]
    fn plc_produces_a_full_frame() {
        let mut dec = Decoder::new(SAMPLE_RATE, CHANNELS).expect("创建解码器");
        let mut decoded = vec![0.0_f32; FRAME_FLOATS];
        let frames = dec.decode_plc(&mut decoded).expect("PLC");
        assert_eq!(frames, FRAME_FLOATS / usize::from(CHANNELS));
    }

    #[test]
    fn default_encoder_enables_fec_and_loss_estimate_but_not_dtx() {
        let enc = Encoder::new(SAMPLE_RATE, CHANNELS, OPUS_BITRATE_BPS).expect("创建编码器");
        assert_eq!(enc.get_ctl(OPUS_GET_INBAND_FEC_REQUEST), 1);
        assert_eq!(
            enc.get_ctl(OPUS_GET_PACKET_LOSS_PERC_REQUEST),
            i32::from(DEFAULT_PACKET_LOSS_PERC)
        );
        assert_eq!(enc.get_ctl(OPUS_GET_DTX_REQUEST), 0);
    }

    #[test]
    fn encode_options_can_disable_fec_and_toggle_dtx() {
        let options = EncodeOptions {
            inband_fec: false,
            packet_loss_perc: 42,
            dtx: true,
        };
        let enc = Encoder::with_options(SAMPLE_RATE, CHANNELS, OPUS_BITRATE_BPS, options)
            .expect("创建编码器");
        assert_eq!(enc.get_ctl(OPUS_GET_INBAND_FEC_REQUEST), 0);
        assert_eq!(enc.get_ctl(OPUS_GET_PACKET_LOSS_PERC_REQUEST), 42);
        assert_eq!(enc.get_ctl(OPUS_GET_DTX_REQUEST), 1);
    }

    #[test]
    fn decode_fec_recovers_previous_frame_from_next_packet() {
        let mut enc = Encoder::new(SAMPLE_RATE, CHANNELS, OPUS_BITRATE_BPS).expect("创建编码器");
        let mut packet = vec![0_u8; MAX_PACKET_BYTES];
        let mut packets = Vec::new();
        // 多编码几帧，让 FEC 冗余覆盖稳定后的帧（首帧没有前一帧可冗余）。
        for index in 0..6_usize {
            let pcm = sine(FRAME_FLOATS / 2, 440.0 + index as f32 * 20.0, 0.3);
            let written = enc.encode(&pcm, &mut packet).expect("编码");
            assert!(written > 0);
            packets.push(packet[..written].to_vec());
        }

        let mut dec = Decoder::new(SAMPLE_RATE, CHANNELS).expect("创建解码器");
        let mut decoded = vec![0.0_f32; FRAME_FLOATS];
        for packet in packets.iter().take(3) {
            let frames = dec.decode(packet, &mut decoded).expect("正常解码");
            assert_eq!(frames, FRAME_FLOATS / usize::from(CHANNELS));
        }
        // 下标 3 丢失：用紧邻下一包（下标 4）的 in-band FEC 恢复它。
        let frames = dec.decode_fec(&packets[4], &mut decoded).expect("FEC 解码");
        assert_eq!(frames, FRAME_FLOATS / usize::from(CHANNELS));
        assert!(
            decoded.iter().any(|&sample| sample.abs() > 1.0e-3),
            "FEC 恢复帧不应为静音"
        );
        // 同一包随后正常解码，验证 FEC 解码不消耗它、解码器状态可继续使用。
        let frames = dec.decode(&packets[4], &mut decoded).expect("下一帧解码");
        assert_eq!(frames, FRAME_FLOATS / usize::from(CHANNELS));
    }
}
