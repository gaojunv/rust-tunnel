//! GPU 纹理缩放：用 `ID3D11VideoProcessor` 把采集纹理缩到编码尺寸，**全程不落 CPU**。
//!
//! # 为什么需要它
//!
//! NVENC 的 `inputWidth/Height` **只做左上角裁剪、不做缩放**（实测码流逐字节相同），
//! 所以「4K 采集 → 1920×1080 编码」过去只能先把 4K BGRA 回读成 32 MB 内存、CPU
//! 盒式下采样、再上传。真机实测这条路合计 **~43 ms/帧**（NVENC 本身只要 3.4 ms、
//! CPU 缩放 4.5 ms），瓶颈就是 4K 回读。
//!
//! 采集纹理与编码器**同设备**时（Windows GUI 被控端默认就是 NVIDIA 采集 + NVENC），
//! 可以用 D3D11 的 VideoProcessor 在 GPU 上把整帧缩到编码尺寸，再把结果纹理直接
//! 注册给 NVENC（零拷贝）。本模块就是这一步缩放器；与 [`crate::capture::change`]
//! 的变化检测共用同一套 VideoProcessor 调用（枚举器 / 处理器 / 输入视图 / 输出
//! 视图 / `VideoProcessorBlt`），只是输出换成 BGRA 而不是 NV12 网格。
//!
//! # 输出纹理环
//!
//! - 同一组输入/输出尺寸对应一个**输出纹理环**（[`TextureScaler::new_pooled`]，容量
//!   `ring`，缺省/推荐 [`OUTPUT_RING`] = 3，与 NVENC 异步在飞上限对齐）：每张输出纹理
//!   各有自己的 `ID3D11Texture2D` 与 VideoProcessor 输出视图，[`TextureScaler::scale_next`]
//!   按 round-robin 选下一张做 Blt 并返回 `(纹理, slot)`。这样 NVENC 可以同时让多张
//!   缩放输出纹理在飞（纹理直通异步提交），逐帧编码不再互相覆盖。
//! - 旧接口 [`TextureScaler::new`] 是 `ring = 1` 的兼容形态：每次 `scale` 覆盖同一张
//!   持久输出纹理，调用方必须在本帧编码完成后再采下一帧；[`TextureScaler::scale`]
//!   等价于 `scale_next` 取纹理（`ring > 1` 时同样轮转，只是不暴露 slot）。
//! - `D3D11_USAGE_DEFAULT` + `RENDER_TARGET`（VideoProcessor 输出的硬要求）；部分
//!   驱动/编码器还要求 `VIDEO_ENCODER` 绑定位，创建失败时**不带它重试一次**
//!   （与 [`crate::mft_encoder::video_processor`] 的输出纹理同一策略）。
//! - **输出格式优先与输入一致**：输入是 `_SRGB` 时尽量输出 `_SRGB`，避免驱动在
//!   SRGB ↔ UNORM 之间做传输曲线转换（桌面颜色会整体变化）；驱动不支持 SRGB 输出
//!   时退回 `_UNORM`。NVENC 两条都接受（见 `nvenc::NvencEncoder::direct_input`）。
//!
//! # 尺寸相等
//!
//! 源/目标尺寸相同时不做 Blt，直接返回源纹理的克隆（COM 引用计数，不拷贝像素），
//! `slot` 为哨兵 [`EQUAL_SIZE_SLOT`]（`u8::MAX`）。
//!
//! # 复用安全
//!
//! `scale_next` 只负责「选下一张并 Blt」；**调用方必须保证该 slot 的上一帧已被
//! 消费者释放**（例如 NVENC 已 collect 并把纹理解映射）后才能再次使用它。持有
//! `ring` 张不同输出纹理是这条保证的前提：异步流水最多 `ring` 帧在飞时每帧各占
//! 一张，不会覆盖仍在被 NVENC 读取的纹理。
//!
//! # 失败语义
//!
//! 设备不支持 VideoProcessor、格式不被接受、`Blt` 失败时返回 [`WinVideoError`]。
//! 调用方（NVENC 适配器）据此**回退回读路径**，只影响本帧/本会话的零拷贝，
//! 绝不会关闭 GPU 采集或把画面降级到 CPU 采集。

use crate::d3d11::D3d11;
use crate::WinVideoError;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use windows::core::Interface as _;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_VIDEO_ENCODER,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_RATIONAL,
    DXGI_SAMPLE_DESC,
};

/// 输入视图缓存上限。采集纹理池是 4 张纹理，8 个条目足够覆盖池重建前后的过渡期；
/// 超了就整表清空重建，避免无限增长。
const MAX_CACHED_INPUT_VIEWS: usize = 8;

/// 推荐的多缓冲输出纹理环容量（= NVENC 异步在飞上限 3；每帧各占一张，互不覆盖）。
pub const OUTPUT_RING: usize = 3;

/// 输出环容量的上限（`slot` 用 `u8` 编码，`u8::MAX` 留给 [`EQUAL_SIZE_SLOT`]）。
const MAX_OUTPUT_RING: usize = u8::MAX as usize;

/// 尺寸相等快路径的哨兵 slot（未做 Blt、返回源纹理）。
pub const EQUAL_SIZE_SLOT: u8 = u8::MAX;

/// 缩放器绑定的设备与当前尺寸/格式对应的 VideoProcessor 状态。
pub struct TextureScaler {
    /// 采集/编码共用的 D3D11 设备（设备必须与输出纹理、NVENC 编码器一致）。
    device: Arc<D3d11>,
    /// VideoProcessor 的设备/上下文接口（构造时即校验，失败早暴露）。
    video_device: ID3D11VideoDevice,
    /// 立即上下文（`VideoProcessorBlt` 走它）。
    video_context: ID3D11VideoContext,
    /// 输出纹理环容量（1..=`MAX_OUTPUT_RING`）。
    ring: usize,
    /// 当前尺寸/格式对应的枚举器、处理器与输出纹理环；尺寸变化时整组重建。
    state: Option<ScalerState>,
}

/// 输出环里的一张纹理及其 VideoProcessor 输出视图。
struct OutputSlot {
    /// 持久输出纹理（BGRA，目标尺寸）。
    texture: ID3D11Texture2D,
    /// 输出纹理的 VP 输出视图。
    view: ID3D11VideoProcessorOutputView,
}

/// 一组输入尺寸/格式 + 目标尺寸对应的 VideoProcessor 状态。
struct ScalerState {
    /// 缓存键：输入尺寸、输入格式、输出尺寸。任一项变化都要重建。
    key: ScaleKey,
    /// VideoProcessor 设备接口（创建输入视图用）。
    video_device: ID3D11VideoDevice,
    /// 格式枚举器。
    enumerator: ID3D11VideoProcessorEnumerator,
    /// 实际做缩放/格式转换的处理器。
    processor: ID3D11VideoProcessor,
    /// 持久输出纹理环（长度 = 缩放器 ring 容量，至少 1 张）。
    outputs: Vec<OutputSlot>,
    /// 下一次 Blt 使用的 slot（round-robin）。
    next_slot: usize,
    /// 按纹理裸指针缓存的输入视图（同时持有纹理引用，指针不会悬空）。
    input_views: Vec<(usize, ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
}

/// 触发重建的缓存键。
type ScaleKey = (u32, u32, DXGI_FORMAT, u32, u32);

impl std::fmt::Debug for TextureScaler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextureScaler")
            .field("adapter", &self.device.adapter.name)
            .field("state", &self.state.as_ref().map(|state| state.key))
            .finish_non_exhaustive()
    }
}

impl TextureScaler {
    /// 在给定设备上创建**单缓冲**缩放器（`ring = 1`，旧兼容语义）。
    ///
    /// 每次 [`Self::scale`] 都覆盖同一张持久输出纹理；调用方必须在本帧编码完成后再
    /// 采下一帧（同步 `encode_texture` 满足这一点）。需要多张缩放纹理同时在飞时用
    /// [`Self::new_pooled`]。
    ///
    /// # Errors
    /// 设备/上下文不支持视频处理（`ID3D11VideoDevice` / `ID3D11VideoContext` 转换
    /// 失败）时返回 [`WinVideoError`]。调用方据此回退回读路径。
    pub fn new(device: Arc<D3d11>) -> Result<Self, WinVideoError> {
        Self::new_pooled(device, 1)
    }

    /// 在给定设备上创建**多缓冲（环）**缩放器：同一尺寸组合持有 `ring` 张输出纹理，
    /// [`Self::scale_next`] 按 round-robin 轮转。
    ///
    /// `ring` 会被钳到 `1..=MAX_OUTPUT_RING`（传 0 按 1 处理，不报错）；推荐用
    /// [`OUTPUT_RING`]（= 3，与 NVENC 异步在飞上限对齐）。
    ///
    /// # Errors
    /// 同 [`Self::new`]。输出纹理本身惰性创建（首次缩放时才知道尺寸）。
    pub fn new_pooled(device: Arc<D3d11>, ring: usize) -> Result<Self, WinVideoError> {
        let video_device: ID3D11VideoDevice = device
            .device
            .cast()
            .map_err(|err| WinVideoError::Config(format!("设备不支持视频处理: {err}")))?;
        let video_context: ID3D11VideoContext = device
            .context
            .cast()
            .map_err(|err| WinVideoError::Config(format!("上下文不支持视频处理: {err}")))?;
        let ring = ring.clamp(1, MAX_OUTPUT_RING);
        Ok(Self {
            device,
            video_device,
            video_context,
            ring,
            state: None,
        })
    }

    /// 把 `source` 的**整帧**缩放到 `target_size`，返回下一张输出纹理（BGRA）。
    ///
    /// 等价于 [`Self::scale_next`] 只取纹理；`ring > 1` 时同样轮转，但调用方拿不到
    /// slot、难以做复用安全判断，多缓冲请直接用 `scale_next`。
    ///
    /// 源纹理与目标尺寸**相等时直接返回源纹理的克隆**，不做 Blt。
    ///
    /// # Errors
    /// 同 [`Self::scale_next`]。
    pub fn scale(
        &mut self,
        source: &ID3D11Texture2D,
        source_size: (u32, u32),
        target_size: (u32, u32),
    ) -> Result<ID3D11Texture2D, WinVideoError> {
        self.scale_next(source, source_size, target_size)
            .map(|(texture, _slot)| texture)
    }

    /// 把 `source` 的**整帧**缩放到 `target_size`，从输出环里按 round-robin 取下一张
    /// 输出纹理做 Blt，返回 `(输出纹理, slot)`。
    ///
    /// - 尺寸相等：不做 Blt，返回 `(源纹理克隆, EQUAL_SIZE_SLOT)`（不轮转输出环）。
    /// - 调用方**必须保证返回的 slot 上一次交给消费者的帧已不再被读取**（NVENC 已
    ///   collect 并解映射）后才能再次使用同一 slot；否则 Blt 会覆盖仍在飞的纹理。
    /// - 尺寸/格式组合变化（`ScaleKey` 变）时整组状态与输出环重建，slot 从 0 重新开始。
    ///
    /// # Errors
    /// 源纹理不是 BGRA8、尺寸为 0、调用方给的 `source_size` 与纹理实际尺寸不符、
    /// 输入/输出格式不被 VideoProcessor 接受、输出纹理/视图创建失败或 `Blt` 失败时
    /// 返回 [`WinVideoError`]。
    pub fn scale_next(
        &mut self,
        source: &ID3D11Texture2D,
        source_size: (u32, u32),
        target_size: (u32, u32),
    ) -> Result<(ID3D11Texture2D, u8), WinVideoError> {
        let Some(key) = Self::scale_key(source, source_size, target_size)? else {
            // 尺寸相等：不做任何 GPU 工作，直接共享源纹理（COM 引用计数）。
            return Ok((source.clone(), EQUAL_SIZE_SLOT));
        };
        if self.state.as_ref().is_none_or(|state| state.key != key) {
            self.state = Some(ScalerState::new(
                &self.device,
                &self.video_device,
                &self.video_context,
                key,
                self.ring,
            )?);
        }
        let state = self
            .state
            .as_mut()
            .ok_or_else(|| WinVideoError::Config("缩放器状态缺失".to_owned()))?;
        let slot = state.next_slot % state.outputs.len();
        state.next_slot = (slot + 1) % state.outputs.len();
        state.blit(source, slot, &self.video_context)?;

        // NVENC 在同一块设备上消费输出纹理，但 D3D11 的立即上下文与 NVENC 引擎
        // 是两条队列：把已提交的 Blt 立刻刷给驱动，确保 `nvEncMapInputResource`
        // 看到的是这一帧的内容（`Flush` 只提交、不阻塞 CPU）。
        // SAFETY: 立即上下文的 `Flush` 没有前置条件。
        unsafe { self.device.context.Flush() };

        let texture = state
            .outputs
            .get(slot)
            .map(|output| output.texture.clone())
            .ok_or_else(|| WinVideoError::Config("缩放输出环下标越界".to_owned()))?;
        let slot = u8::try_from(slot)
            .map_err(|_| WinVideoError::Config("缩放输出环容量超出 u8".to_owned()))?;
        Ok((texture, slot))
    }

    /// 预取下一次 [`Self::scale_next`] 将写入的输出环 slot（**不 Blt、不推进环**）。
    ///
    /// 给需要在 Blt **之前**确认「该 slot 上一帧已被消费者释放」的调用方用（否则 Blt
    /// 会覆盖仍在编码的纹理）。契约：返回后必须紧接着调用同一组参数的 `scale_next`；
    /// 两者之间不要插入其它 `scale_next`/`scale` 调用。尺寸相等（走快路径）返回
    /// `Ok(None)`；需要重建状态时在此建立（slot 从 0 重新开始）。
    ///
    /// # Errors
    /// 同 [`Self::scale_next`]（校验失败或状态/输出环建立失败）。
    pub fn plan_next_slot(
        &mut self,
        source: &ID3D11Texture2D,
        source_size: (u32, u32),
        target_size: (u32, u32),
    ) -> Result<Option<u8>, WinVideoError> {
        let Some(key) = Self::scale_key(source, source_size, target_size)? else {
            return Ok(None);
        };
        let state = self.ensure_state(key)?;
        let slot = state.next_slot % state.outputs.len();
        let slot = u8::try_from(slot)
            .map_err(|_| WinVideoError::Config("缩放输出环容量超出 u8".to_owned()))?;
        Ok(Some(slot))
    }

    /// 校验输入尺寸/格式并算出缩放键；源与目标尺寸相等返回 `Ok(None)`。
    fn scale_key(
        source: &ID3D11Texture2D,
        source_size: (u32, u32),
        target_size: (u32, u32),
    ) -> Result<Option<ScaleKey>, WinVideoError> {
        let (target_width, target_height) = target_size;
        if target_width == 0 || target_height == 0 {
            return Err(WinVideoError::Config(format!(
                "缩放目标尺寸不能为 0：{target_width}x{target_height}"
            )));
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `source` 是调用方保证有效的纹理；`desc` 指向本栈帧。
        unsafe { source.GetDesc(&raw mut desc) };
        if desc.Width == 0 || desc.Height == 0 {
            return Err(WinVideoError::Config("缩放源纹理尺寸为 0".to_owned()));
        }
        if (desc.Width, desc.Height) != source_size {
            return Err(WinVideoError::Config(format!(
                "缩放源尺寸不一致：调用方给 {}x{}，纹理实际 {}x{}",
                source_size.0, source_size.1, desc.Width, desc.Height
            )));
        }
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        {
            return Err(WinVideoError::Config(format!(
                "缩放只接受 BGRA8 纹理，收到 {:?}",
                desc.Format
            )));
        }
        if source_size == target_size {
            return Ok(None);
        }
        Ok(Some((
            desc.Width,
            desc.Height,
            desc.Format,
            target_width,
            target_height,
        )))
    }

    /// 确保当前 `ScaleKey` 的状态/输出环已建立并返回它。
    ///
    /// 键变化时整组替换（旧环随旧 `ScalerState` 释放；调用方此时不应有仍用旧环的
    /// 在飞帧——已有在飞帧持有的纹理引用由消费者自己保活）。
    fn ensure_state(&mut self, key: ScaleKey) -> Result<&mut ScalerState, WinVideoError> {
        if self.state.as_ref().is_none_or(|state| state.key != key) {
            self.state = Some(ScalerState::new(
                &self.device,
                &self.video_device,
                &self.video_context,
                key,
                self.ring,
            )?);
        }
        self.state
            .as_mut()
            .ok_or_else(|| WinVideoError::Config("缩放器状态缺失".to_owned()))
    }
}

impl ScalerState {
    /// 按缓存键建立枚举器 / 处理器 / 输出纹理 / 输出视图。
    ///
    /// 输出格式优先跟随输入（见模块文档的 SRGB 说明）；两者都不被支持时返回错误。
    fn new(
        device: &D3d11,
        video_device: &ID3D11VideoDevice,
        video_context: &ID3D11VideoContext,
        key: ScaleKey,
        ring: usize,
    ) -> Result<Self, WinVideoError> {
        let (input_width, input_height, input_format, output_width, output_height) = key;
        let rate = DXGI_RATIONAL {
            Numerator: 30,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: input_width,
            InputHeight: input_height,
            OutputFrameRate: rate,
            OutputWidth: output_width,
            OutputHeight: output_height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: `content` 指向本栈帧，`video_device` 有效。
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&raw const content) }
            .map_err(|err| {
                WinVideoError::Config(format!("CreateVideoProcessorEnumerator 失败: {err}"))
            })?;
        if !format_supported(&enumerator, input_format, true)? {
            // 部分驱动只声明 `_UNORM`、但接受 `_SRGB` 纹理（字节布局相同），
            // 反之亦然；这里按「同字节布局的兄弟格式」再查一次，真正能否建视图
            // 由后续 `CreateVideoProcessorInputView` 决定。
            let sibling = sibling_format(input_format);
            if !format_supported(&enumerator, sibling, true)? {
                return Err(WinVideoError::Config(format!(
                    "VideoProcessor 不支持输入格式 {input_format:?}"
                )));
            }
        }
        // 输出格式优先与输入一致：`_SRGB` 输入若输出成 `_UNORM`，部分驱动会做
        // 传输曲线转换，桌面颜色整体变化。不支持时退回 `_UNORM`。
        let output_format = if format_supported(&enumerator, input_format, false)? {
            input_format
        } else if format_supported(&enumerator, DXGI_FORMAT_B8G8R8A8_UNORM, false)? {
            DXGI_FORMAT_B8G8R8A8_UNORM
        } else {
            return Err(WinVideoError::Config(
                "VideoProcessor 不支持 BGRA8 输出".to_owned(),
            ));
        };

        // SAFETY: `enumerator` 由本设备创建；rate conversion index 0 是标准模式。
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|err| WinVideoError::Config(format!("CreateVideoProcessor 失败: {err}")))?;
        // 输入/输出都是 RGB full range：位域全 0（不做范围压缩、不做 YCbCr 矩阵）。
        // 与 [`crate::capture::change`] 的检测器一致——那里也只比较，不改颜色。
        let space = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
        // SAFETY: `processor` 有效；纯设置，无副作用。
        unsafe {
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &raw const space);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &raw const space);
        }

        let ring = ring.max(1);
        let mut outputs = Vec::with_capacity(ring);
        for _ in 0..ring {
            let texture =
                create_output_texture(&device.device, output_width, output_height, output_format)?;
            let view = create_output_view(video_device, &enumerator, &texture)?;
            outputs.push(OutputSlot { texture, view });
        }
        tracing::debug!(
            input = %format!("{input_width}x{input_height} {input_format:?}"),
            output = %format!("{output_width}x{output_height} {output_format:?}"),
            ring,
            "GPU 纹理缩放器已就绪"
        );
        Ok(Self {
            key,
            video_device: video_device.clone(),
            enumerator,
            processor,
            outputs,
            next_slot: 0,
            input_views: Vec::new(),
        })
    }

    /// 把 `source` 整帧 Blt 到输出环里第 `slot` 张输出纹理上。
    fn blit(
        &mut self,
        source: &ID3D11Texture2D,
        slot: usize,
        video_context: &ID3D11VideoContext,
    ) -> Result<(), WinVideoError> {
        let view = self.input_view(source)?;
        let output_view = self
            .outputs
            .get(slot)
            .ok_or_else(|| WinVideoError::Config(format!("缩放输出环下标 {slot} 越界")))?
            .view
            .clone();
        // `pInputSurface` 是 ManuallyDrop：Blt 不接管所有权，调用后手动取出来释放。
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: windows::core::BOOL(1),
            OutputIndex: 0,
            InputFrameOrField: 0,
            ..Default::default()
        };
        stream.pInputSurface = ManuallyDrop::new(Some(view));
        // SAFETY: `processor`/`output_view` 有效且由同一设备创建，`stream` 指向本栈帧。
        let result = unsafe {
            video_context.VideoProcessorBlt(
                &self.processor,
                &output_view,
                0,
                std::slice::from_ref(&stream),
            )
        };
        // SAFETY: 与上面的 ManuallyDrop::new 配对，释放我们持有的接口引用。
        unsafe { drop(ManuallyDrop::take(&mut stream.pInputSurface)) };
        result.map_err(|err| WinVideoError::Encode(format!("GPU 缩放 Blt 失败: {err}")))
    }

    /// 取得（或创建并缓存）给定纹理的 VideoProcessor 输入视图。
    fn input_view(
        &mut self,
        source: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorInputView, WinVideoError> {
        let raw = source.as_raw() as usize;
        if let Some((_, _, view)) = self
            .input_views
            .iter()
            .find(|(pointer, _, _)| *pointer == raw)
        {
            return Ok(view.clone());
        }
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut view: Option<ID3D11VideoProcessorInputView> = None;
        // SAFETY: `source` 是有效 2D 纹理（尺寸/格式已由调用方校验）。
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                source,
                &self.enumerator,
                &raw const desc,
                Some(&raw mut view),
            )
        }
        .map_err(|err| {
            WinVideoError::Config(format!("CreateVideoProcessorInputView 失败: {err}"))
        })?;
        let view = view.ok_or_else(|| WinVideoError::Config("输入视图返回空接口".to_owned()))?;
        if self.input_views.len() >= MAX_CACHED_INPUT_VIEWS {
            self.input_views.clear();
        }
        // 同时持有纹理引用：缓存键是裸指针，纹理必须活到视图被移除。
        self.input_views.push((raw, source.clone(), view.clone()));
        Ok(view)
    }
}

/// `_SRGB` ↔ `_UNORM` 的兄弟格式（其余格式原样返回）。
fn sibling_format(format: DXGI_FORMAT) -> DXGI_FORMAT {
    if format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB {
        DXGI_FORMAT_B8G8R8A8_UNORM
    } else {
        DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
    }
}

/// 查询 VideoProcessor 是否支持某个方向上的格式。
fn format_supported(
    enumerator: &ID3D11VideoProcessorEnumerator,
    format: DXGI_FORMAT,
    input: bool,
) -> Result<bool, WinVideoError> {
    // SAFETY: `enumerator` 有效；只查询能力。
    let flags = unsafe { enumerator.CheckVideoProcessorFormat(format) }
        .map_err(|err| WinVideoError::Config(format!("CheckVideoProcessorFormat 失败: {err}")))?;
    let needed = if input {
        D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0
    } else {
        D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0
    };
    let needed = u32::try_from(needed).unwrap_or(0);
    Ok(flags & needed != 0)
}

/// 创建持久输出纹理（BGRA，目标尺寸）。
///
/// `RENDER_TARGET` 是 VideoProcessor 输出的硬要求；部分驱动/编码器还要求
/// `VIDEO_ENCODER` 绑定位，创建失败时带上它重试一次（与 MFT 的 NV12 输出一致）。
fn create_output_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<ID3D11Texture2D, WinVideoError> {
    let render_target = u32::try_from(D3D11_BIND_RENDER_TARGET.0).unwrap_or(0);
    let with_encoder = u32::try_from(D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0)
        .unwrap_or(render_target);
    let mut last_error = None;
    for bind in [render_target, with_encoder] {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: `desc` 合法；输出指针指向栈上 Option。
        match unsafe { device.CreateTexture2D(&raw const desc, None, Some(&raw mut texture)) } {
            Ok(()) => {
                return texture.ok_or_else(|| {
                    WinVideoError::Config("CreateTexture2D(BGRA) 返回空纹理".to_owned())
                });
            }
            Err(err) => last_error = Some(err),
        }
    }
    Err(WinVideoError::Config(format!(
        "创建 BGRA 缩放输出纹理 {width}x{height} 失败: {}",
        last_error.map_or_else(|| "未知原因".to_owned(), |err| err.to_string())
    )))
}

/// 创建一张 BGRA8 默认用途纹理并上传初始像素（供测试/探针构造缩放源或直通纹理）。
///
/// `bgra` 是自顶向下紧凑排列，长度必须为 `width * height * 4`；纹理带
/// `RENDER_TARGET | SHADER_RESOURCE` 绑定位（VideoProcessor 输入与 NVENC 纹理直通都接受）。
///
/// # Errors
/// 尺寸为 0、像素长度不符、创建或上传失败时返回 [`WinVideoError`]。
pub fn create_bgra_texture(
    device: &D3d11,
    width: u32,
    height: u32,
    bgra: &[u8],
) -> Result<ID3D11Texture2D, WinVideoError> {
    if width == 0 || height == 0 {
        return Err(WinVideoError::Config(format!(
            "BGRA 纹理尺寸不能为 0：{width}x{height}"
        )));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| WinVideoError::Config("BGRA 纹理尺寸溢出".to_owned()))?;
    if bgra.len() != expected {
        return Err(WinVideoError::Config(format!(
            "BGRA 像素长度 {} 与 {width}x{height} 不符（应为 {expected}）",
            bgra.len()
        )));
    }
    let bind = D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: u32::try_from(bind).unwrap_or(0),
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: `desc` 合法；输出指针指向本栈帧。
    unsafe {
        device
            .device
            .CreateTexture2D(&raw const desc, None, Some(&raw mut texture))
    }
    .map_err(|err| WinVideoError::Config(format!("创建 BGRA 纹理失败: {err}")))?;
    let texture =
        texture.ok_or_else(|| WinVideoError::Config("CreateTexture2D 返回空纹理".to_owned()))?;
    update_bgra_texture(device, &texture, width, height, bgra)?;
    Ok(texture)
}

/// 用 `bgra` 覆盖一张 BGRA8 默认用途纹理的全部像素（[`create_bgra_texture`] 的配套上传）。
///
/// # Errors
/// 尺寸/长度非法或 `UpdateSubresource` 失败时返回 [`WinVideoError`]。
pub fn update_bgra_texture(
    device: &D3d11,
    texture: &ID3D11Texture2D,
    width: u32,
    height: u32,
    bgra: &[u8],
) -> Result<(), WinVideoError> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| WinVideoError::Config("BGRA 纹理尺寸溢出".to_owned()))?;
    if bgra.len() != expected {
        return Err(WinVideoError::Config(format!(
            "BGRA 像素长度 {} 与 {width}x{height} 不符（应为 {expected}）",
            bgra.len()
        )));
    }
    // SAFETY: `texture` 是有效 2D 纹理；`bgra` 在调用期间存活且按行紧凑排列，
    // 源行距 = 宽 × 4。
    unsafe {
        device
            .context
            .UpdateSubresource(texture, 0, None, bgra.as_ptr().cast(), width * 4, 0);
    }
    Ok(())
}

/// 创建输出纹理的 VideoProcessor 输出视图。
fn create_output_view(
    video_device: &ID3D11VideoDevice,
    enumerator: &ID3D11VideoProcessorEnumerator,
    texture: &ID3D11Texture2D,
) -> Result<ID3D11VideoProcessorOutputView, WinVideoError> {
    let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
        },
    };
    let mut view: Option<ID3D11VideoProcessorOutputView> = None;
    // SAFETY: `texture` 是有效的 BGRA 2D 纹理，`desc` 与输出指针都在本栈帧。
    unsafe {
        video_device.CreateVideoProcessorOutputView(
            texture,
            enumerator,
            &raw const desc,
            Some(&raw mut view),
        )
    }
    .map_err(|err| WinVideoError::Config(format!("CreateVideoProcessorOutputView 失败: {err}")))?;
    view.ok_or_else(|| WinVideoError::Config("输出视图返回空接口".to_owned()))
}

// 编译期断言：缩放器要能随 NVENC 适配器移进 `spawn_blocking`。
const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<TextureScaler>();
};

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_SUBRESOURCE_DATA, D3D11_USAGE_STAGING,
    };

    /// 测试源尺寸：现场就是 4K 采集缩到 1080p。
    const SOURCE_WIDTH: u32 = 3840;
    /// 测试源高度。
    const SOURCE_HEIGHT: u32 = 2160;
    /// 测试目标宽度。
    const TARGET_WIDTH: u32 = 1920;
    /// 测试目标高度。
    const TARGET_HEIGHT: u32 = 1080;

    /// 纯色 BGRA 像素（alpha 恒为 255）。
    fn solid_pixels(color: [u8; 4]) -> Vec<u8> {
        let len = usize::try_from(SOURCE_WIDTH * SOURCE_HEIGHT * 4).expect("尺寸应能放进 usize");
        color.repeat(len / 4)
    }

    /// 四象限测试图案（BGRA）：四块高饱和纯色，缩放后各象限中心应保持对应颜色。
    fn quadrant_pixels() -> Vec<u8> {
        const TOP_LEFT: [u8; 4] = [0x20, 0x30, 0xD0, 0xFF];
        const TOP_RIGHT: [u8; 4] = [0xD0, 0x30, 0x20, 0xFF];
        const BOTTOM_LEFT: [u8; 4] = [0x20, 0xD0, 0x30, 0xFF];
        const BOTTOM_RIGHT: [u8; 4] = [0xD0, 0xD0, 0x20, 0xFF];
        let mut pixels = vec![0_u8; (SOURCE_WIDTH * SOURCE_HEIGHT * 4) as usize];
        let stride = (SOURCE_WIDTH * 4) as usize;
        for y in 0..SOURCE_HEIGHT {
            let bottom = y >= SOURCE_HEIGHT / 2;
            for x in 0..SOURCE_WIDTH {
                let right = x >= SOURCE_WIDTH / 2;
                let color = match (bottom, right) {
                    (false, false) => TOP_LEFT,
                    (false, true) => TOP_RIGHT,
                    (true, false) => BOTTOM_LEFT,
                    (true, true) => BOTTOM_RIGHT,
                };
                let offset = y as usize * stride + x as usize * 4;
                pixels[offset..offset + 4].copy_from_slice(&color);
            }
        }
        pixels
    }

    /// 把输出纹理拷到 staging 并采样若干坐标的 BGRA 字节。
    fn read_samples(
        device: &D3d11,
        texture: &ID3D11Texture2D,
        points: &[(u32, u32)],
    ) -> Vec<[u8; 4]> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `texture` 有效；`desc` 指向本栈帧。
        unsafe { texture.GetDesc(&raw mut desc) };
        let cpu_access =
            u32::try_from(D3D11_CPU_ACCESS_READ.0).expect("D3D11_CPU_ACCESS_READ 应非负");
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: desc.Width,
            Height: desc.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: desc.Format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: cpu_access,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        // SAFETY: 描述合法；输出指针指向本栈帧。
        unsafe {
            device
                .device
                .CreateTexture2D(&raw const staging_desc, None, Some(&raw mut staging))
        }
        .expect("创建 staging 纹理应成功");
        let staging = staging.expect("staging 纹理不应为空");
        // SAFETY: 两张纹理尺寸/格式一致（staging 按源描述创建）；CopyResource 在同一上下文排序。
        unsafe { device.context.CopyResource(&staging, texture) };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging` 是 STAGING 纹理；`mapped` 指向本栈帧。
        unsafe {
            device
                .context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped))
        }
        .expect("Map staging 应成功");
        let mut samples = Vec::with_capacity(points.len());
        for &(x, y) in points {
            let offset = y as usize * mapped.RowPitch as usize + x as usize * 4;
            // SAFETY: (x, y) 在纹理范围内，offset 落在本次映射的有效行/像素内。
            let bytes =
                unsafe { std::slice::from_raw_parts((mapped.pData as *const u8).add(offset), 4) };
            samples.push([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }
        // SAFETY: 与上面的 `Map` 严格配对。
        unsafe { device.context.Unmap(&staging, 0) };
        samples
    }

    /// 颜色容差（sRGB/UNORM 通道、双线性/盒式采样的舍入余量）。
    const COLOR_TOLERANCE: i32 = 24;

    fn assert_color(actual: [u8; 4], expected: [u8; 4], what: &str) {
        for channel in 0..3 {
            let diff = i32::from(actual[channel]) - i32::from(expected[channel]);
            assert!(
                diff.abs() <= COLOR_TOLERANCE,
                "{what}：期望 BGRA {expected:?}，实际 {actual:?}"
            );
        }
    }

    /// 创建一张 4K BGRA 纹理（VideoProcessor 输入视图要求有绑定标志）。
    fn create_source_texture(device: &ID3D11Device, data: &[u8]) -> Option<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: SOURCE_WIDTH,
            Height: SOURCE_HEIGHT,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: u32::try_from(D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0)
                .unwrap_or(0),
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: data.as_ptr().cast(),
            SysMemPitch: SOURCE_WIDTH * 4,
            SysMemSlicePitch: 0,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: `desc`/`init` 指向本栈帧，`data` 在调用期间存活；输出指针有效。
        unsafe {
            device.CreateTexture2D(
                &raw const desc,
                Some(&raw const init),
                Some(&raw mut texture),
            )
        }
        .ok()?;
        texture
    }

    /// CI 的 Windows runner 可能只有 WARP：设备建不起来就跳过，不 panic。
    fn hardware_device() -> Option<Arc<D3d11>> {
        match crate::d3d11::create(None) {
            Ok(device) => Some(Arc::new(device)),
            Err(err) => {
                eprintln!("跳过缩放器测试：没有可用的 D3D11 硬件适配器（{err}）");
                None
            }
        }
    }

    /// 4K → 1080p 的缩放必须产出与目标尺寸一致的 BGRA 纹理。
    #[test]
    fn scales_4k_to_1080p() {
        let Some(device) = hardware_device() else {
            return;
        };
        let data = solid_pixels([0x20, 0x40, 0x80, 0xFF]);
        let Some(source) = create_source_texture(&device.device, &data) else {
            eprintln!("跳过缩放器测试：创建 4K 测试纹理失败");
            return;
        };
        let Ok(mut scaler) = TextureScaler::new(Arc::clone(&device)) else {
            eprintln!("跳过缩放器测试：本端不支持 VideoProcessor");
            return;
        };
        let output = match scaler.scale(
            &source,
            (SOURCE_WIDTH, SOURCE_HEIGHT),
            (TARGET_WIDTH, TARGET_HEIGHT),
        ) {
            Ok(texture) => texture,
            Err(err) => {
                eprintln!("跳过缩放器测试：VideoProcessor 缩放不可用（{err}）");
                return;
            }
        };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `output` 是有效纹理；`desc` 指向本栈帧。
        unsafe { output.GetDesc(&raw mut desc) };
        assert_eq!((desc.Width, desc.Height), (TARGET_WIDTH, TARGET_HEIGHT));
        assert!(
            desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
                || desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
            "缩放输出必须是 BGRA8（实际 {:?}）",
            desc.Format
        );
        assert_ne!(
            desc.BindFlags & u32::try_from(D3D11_BIND_RENDER_TARGET.0).unwrap_or(0),
            0,
            "VideoProcessor 输出纹理必须带 RENDER_TARGET 绑定位"
        );
    }

    /// 同一尺寸时不做 Blt，直接返回源纹理的克隆（同一 COM 对象）。
    #[test]
    fn same_size_returns_source_texture() {
        let Some(device) = hardware_device() else {
            return;
        };
        let data = solid_pixels([0x20, 0x40, 0x80, 0xFF]);
        let Some(source) = create_source_texture(&device.device, &data) else {
            eprintln!("跳过缩放器测试：创建 4K 测试纹理失败");
            return;
        };
        let Ok(mut scaler) = TextureScaler::new(Arc::clone(&device)) else {
            eprintln!("跳过缩放器测试：本端不支持 VideoProcessor");
            return;
        };
        let returned = scaler
            .scale(
                &source,
                (SOURCE_WIDTH, SOURCE_HEIGHT),
                (SOURCE_WIDTH, SOURCE_HEIGHT),
            )
            .expect("同尺寸缩放不应失败");
        assert_eq!(
            returned.as_raw(),
            source.as_raw(),
            "同尺寸必须直接共享源纹理，不应创建新纹理"
        );
    }

    /// 源尺寸与纹理实际尺寸不一致时必须报错（调用方传错参数要早暴露）。
    #[test]
    fn rejects_mismatched_source_size() {
        let Some(device) = hardware_device() else {
            return;
        };
        let data = solid_pixels([0x20, 0x40, 0x80, 0xFF]);
        let Some(source) = create_source_texture(&device.device, &data) else {
            eprintln!("跳过缩放器测试：创建 4K 测试纹理失败");
            return;
        };
        let Ok(mut scaler) = TextureScaler::new(Arc::clone(&device)) else {
            eprintln!("跳过缩放器测试：本端不支持 VideoProcessor");
            return;
        };
        assert!(
            scaler.scale(&source, (1920, 1080), (960, 540)).is_err(),
            "源尺寸与纹理实际尺寸不一致时必须报错"
        );
    }

    /// 真机：pooled ring=3 连续缩放 4K→1080p，必须产出 3 张**互不相同**的输出纹理、
    /// slot 按 0→1→2→0 轮转，内容各自保持正确（Blt 只写当前 slot），复用 slot 时只
    /// 覆盖那一张。
    #[test]
    fn pooled_ring_rotates_distinct_output_textures_4k_to_1080p() {
        let Some(device) = hardware_device() else {
            return;
        };
        let data = quadrant_pixels();
        let Some(source) = create_source_texture(&device.device, &data) else {
            eprintln!("跳过缩放器测试：创建 4K 测试纹理失败");
            return;
        };
        let Ok(mut scaler) = TextureScaler::new_pooled(Arc::clone(&device), OUTPUT_RING) else {
            eprintln!("跳过缩放器测试：本端不支持 VideoProcessor");
            return;
        };
        let mut textures = Vec::new();
        let mut slots = Vec::new();
        assert_eq!(
            scaler
                .plan_next_slot(
                    &source,
                    (SOURCE_WIDTH, SOURCE_HEIGHT),
                    (TARGET_WIDTH, TARGET_HEIGHT)
                )
                .expect("预取 slot 应成功"),
            Some(0),
            "首次缩放预取 slot 0"
        );
        for _ in 0..OUTPUT_RING {
            match scaler.scale_next(
                &source,
                (SOURCE_WIDTH, SOURCE_HEIGHT),
                (TARGET_WIDTH, TARGET_HEIGHT),
            ) {
                Ok((texture, slot)) => {
                    textures.push(texture);
                    slots.push(slot);
                }
                Err(err) => {
                    eprintln!("跳过缩放器测试：VideoProcessor 缩放不可用（{err}）");
                    return;
                }
            }
        }
        assert_eq!(slots, vec![0, 1, 2], "ring=3 的 slot 必须按 0,1,2 轮转");
        for i in 0..OUTPUT_RING {
            for j in (i + 1)..OUTPUT_RING {
                assert_ne!(
                    textures[i].as_raw(),
                    textures[j].as_raw(),
                    "ring 里第 {i} 与第 {j} 张输出必须是不同纹理对象"
                );
            }
        }
        for (i, texture) in textures.iter().take(OUTPUT_RING).enumerate() {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: texture 有效；desc 指向本栈帧。
            unsafe { texture.GetDesc(&raw mut desc) };
            assert_eq!(
                (desc.Width, desc.Height),
                (TARGET_WIDTH, TARGET_HEIGHT),
                "slot {i} 输出尺寸必须是目标尺寸"
            );
            assert!(
                desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
                    || desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
                "slot {i} 输出必须是 BGRA8（实际 {:?}）",
                desc.Format
            );
            assert_ne!(
                desc.BindFlags & u32::try_from(D3D11_BIND_RENDER_TARGET.0).unwrap_or(0),
                0,
                "slot {i} 输出纹理必须带 RENDER_TARGET"
            );
        }
        // 四个象限中心（输出 1920x1080）：各自颜色必须正确。
        let probes = [(480, 270), (1440, 270), (480, 810), (1440, 810)];
        let expected = [
            [0x20, 0x30, 0xD0, 0xFF],
            [0xD0, 0x30, 0x20, 0xFF],
            [0x20, 0xD0, 0x30, 0xFF],
            [0xD0, 0xD0, 0x20, 0xFF],
        ];
        for (i, texture) in textures.iter().take(OUTPUT_RING).enumerate() {
            let samples = read_samples(&device, texture, &probes);
            for (probe, (got, want)) in samples.iter().zip(expected.iter()).enumerate() {
                assert_color(*got, *want, &format!("slot {i} 象限 {probe}"));
            }
        }
        // 改写源纹理为纯色后第 4 次缩放（回到 slot 0）：只有 slot 0 变，slot 1 仍是旧图案。
        let new_color = [0x11, 0x22, 0x33, 0xFF];
        let solid = solid_pixels(new_color);
        // SAFETY: 源纹理与 solid 尺寸/格式匹配；solid 在调用期间存活。
        unsafe {
            device.context.UpdateSubresource(
                &source,
                0,
                None,
                solid.as_ptr().cast(),
                SOURCE_WIDTH * 4,
                0,
            )
        };
        assert_eq!(
            scaler
                .plan_next_slot(
                    &source,
                    (SOURCE_WIDTH, SOURCE_HEIGHT),
                    (TARGET_WIDTH, TARGET_HEIGHT)
                )
                .expect("复用前预取 slot 应成功"),
            Some(0),
            "第 4 次缩放预取必须仍是 slot 0（plan 不推进环）"
        );
        let (reused, slot) = scaler
            .scale_next(
                &source,
                (SOURCE_WIDTH, SOURCE_HEIGHT),
                (TARGET_WIDTH, TARGET_HEIGHT),
            )
            .expect("复用 slot 0 的缩放应成功");
        assert_eq!(slot, 0, "第 4 次缩放必须轮转回 slot 0");
        assert_eq!(reused.as_raw(), textures[0].as_raw());
        let updated = read_samples(&device, &reused, &[(960, 540)]);
        assert_color(updated[0], new_color, "slot 0 复用后应为新纯色");
        let untouched = read_samples(&device, &textures[1], &[(480, 270)]);
        assert_color(
            untouched[0],
            expected[0],
            "slot 1 不应被 slot 0 的 Blt 覆盖",
        );
    }

    /// 兼容语义：`new()` 恒为单缓冲（slot 恒 0、同一纹理对象）；`new_pooled(..., 0)`
    /// 钳到 1；同尺寸快路径返回源纹理 + 哨兵 slot 且不轮转；尺寸组合变化时重建环。
    #[test]
    fn legacy_single_buffer_and_equal_size_fast_path() {
        let Some(device) = hardware_device() else {
            return;
        };
        let data = solid_pixels([0x20, 0x40, 0x80, 0xFF]);
        let Some(source) = create_source_texture(&device.device, &data) else {
            eprintln!("跳过缩放器测试：创建 4K 测试纹理失败");
            return;
        };
        let Ok(mut single) = TextureScaler::new(Arc::clone(&device)) else {
            eprintln!("跳过缩放器测试：本端不支持 VideoProcessor");
            return;
        };
        let first = match single.scale_next(
            &source,
            (SOURCE_WIDTH, SOURCE_HEIGHT),
            (TARGET_WIDTH, TARGET_HEIGHT),
        ) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("跳过缩放器测试：VideoProcessor 缩放不可用（{err}）");
                return;
            }
        };
        let second = single
            .scale_next(
                &source,
                (SOURCE_WIDTH, SOURCE_HEIGHT),
                (TARGET_WIDTH, TARGET_HEIGHT),
            )
            .expect("第二次缩放应成功");
        assert_eq!(first.1, 0);
        assert_eq!(second.1, 0, "单缓冲 new() 的 slot 恒为 0");
        assert_eq!(
            first.0.as_raw(),
            second.0.as_raw(),
            "单缓冲 new() 每次返回同一张输出纹理"
        );
        let via_scale = single
            .scale(
                &source,
                (SOURCE_WIDTH, SOURCE_HEIGHT),
                (TARGET_WIDTH, TARGET_HEIGHT),
            )
            .expect("scale 应等价于 scale_next");
        assert_eq!(via_scale.as_raw(), first.0.as_raw());

        // 同尺寸快路径：返回源纹理 + 哨兵，且不占用/轮转输出环。
        let Ok(mut pooled) = TextureScaler::new_pooled(Arc::clone(&device), OUTPUT_RING) else {
            eprintln!("跳过缩放器测试：本端不支持 VideoProcessor");
            return;
        };
        let (same, same_slot) = pooled
            .scale_next(
                &source,
                (SOURCE_WIDTH, SOURCE_HEIGHT),
                (SOURCE_WIDTH, SOURCE_HEIGHT),
            )
            .expect("同尺寸应走快路径");
        assert_eq!(same.as_raw(), source.as_raw());
        assert_eq!(same_slot, EQUAL_SIZE_SLOT);
        let (next, next_slot) = pooled
            .scale_next(
                &source,
                (SOURCE_WIDTH, SOURCE_HEIGHT),
                (TARGET_WIDTH, TARGET_HEIGHT),
            )
            .expect("缩放应成功");
        assert_eq!(next_slot, 0, "同尺寸快路径不得推进输出环");
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: next 有效；desc 指向本栈帧。
        unsafe { next.GetDesc(&raw mut desc) };
        assert_eq!((desc.Width, desc.Height), (TARGET_WIDTH, TARGET_HEIGHT));

        // 目标尺寸变化 → 重建输出环（slot 从 0 重新开始、纹理对象换新）。
        let (smaller, smaller_slot) = pooled
            .scale_next(&source, (SOURCE_WIDTH, SOURCE_HEIGHT), (1280, 720))
            .expect("目标尺寸变化后应重建并成功");
        assert_eq!(smaller_slot, 0);
        assert_ne!(smaller.as_raw(), next.as_raw(), "尺寸变化必须重建输出环");
        let mut smaller_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: smaller 有效；desc 指向本栈帧。
        unsafe { smaller.GetDesc(&raw mut smaller_desc) };
        assert_eq!((smaller_desc.Width, smaller_desc.Height), (1280, 720));

        // ring=0 非法值钳到 1（单缓冲行为）。
        let Ok(mut clamped) = TextureScaler::new_pooled(Arc::clone(&device), 0) else {
            eprintln!("跳过缩放器测试：本端不支持 VideoProcessor");
            return;
        };
        let (a, slot_a) = clamped
            .scale_next(
                &source,
                (SOURCE_WIDTH, SOURCE_HEIGHT),
                (TARGET_WIDTH, TARGET_HEIGHT),
            )
            .expect("ring=0 钳到 1 后应可用");
        let (b, slot_b) = clamped
            .scale_next(
                &source,
                (SOURCE_WIDTH, SOURCE_HEIGHT),
                (TARGET_WIDTH, TARGET_HEIGHT),
            )
            .expect("ring=0 钳到 1 后应可用");
        assert_eq!((slot_a, slot_b), (0, 0));
        assert_eq!(a.as_raw(), b.as_raw(), "ring=0 必须钳到单缓冲");
    }
}
