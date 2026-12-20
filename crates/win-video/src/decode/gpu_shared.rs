//! GPU 共享帧：把 DXVA 解码结果留在 D3D11 设备上，用 VideoProcessor 转成 BGRA8，
//! 再通过 NT 共享句柄 + 共享栅栏（`ID3D11Fence`）交给 D3D12/wgpu 零拷贝消费。
//!
//! # 数据通路
//!
//! `MSH264DecoderMFT` 的 DXVA 输出是一张 NV12 纹理（`IMFDXGIBuffer`）。以前的路径用
//! staging 纹理把它拷回 CPU（`Map` 会阻塞等 GPU），再在 CPU 上做 BT.709→RGBA。本模块
//! 改为：
//!
//! 1. `ID3D11VideoProcessor` 在**同一块 D3D11 设备**上把解码输出纹理（按可见区域裁剪）
//!    转成 BGRA8，写进 slot 环里的一张共享纹理（`D3D11_RESOURCE_MISC_SHARED_NTHANDLE`）；
//! 2. 产帧完成用 `produce_fence`（共享栅栏）signal 一个递增的值；消费方（D3D12/wgpu）
//!    在 GPU 队列上 wait 该值后采样纹理；
//! 3. 消费方用完（或决定丢弃）后把 `release_fence` signal 回本帧的 `release_value`；
//!    解码器复用同一 slot 前会在 D3D11 上下文上排队一条 GPU 侧 `Wait`，不会阻塞 CPU。
//!
//! # slot 环与防死锁
//!
//! 固定 [`SLOT_COUNT`] = 3 张 BGRA8 纹理轮转（[`SlotScheduler`] 只做纯逻辑，单测锁住）。
//! 每个 slot 记着「上一张发给消费方的帧的 release 值」：
//!
//! - **首次使用**某 slot 时没有历史帧，跳过 `Wait`（初始 release 栅栏值 0 也不会被等）；
//! - 之后复用 slot 时 `context4.Wait(release_fence, 上一帧的 release_value)`——这是一条
//!   **GPU 侧等待命令**，CPU 立即返回；命令按顺序排在 `VideoProcessorBlt` 之前。
//! - 本帧 `produce_value = release_value = 上一帧 produce_value + 1`（全局单调递增）。
//! - `Signal(produce_fence, produce_value)` 之后必须 `Flush()`：D3D11 立即上下文是延后
//!   提交的，不 Flush 的话 D3D12 队列等不到 signal（死等）。
//!
//! **消费方契约**：每帧读完后（包括丢帧）必须 `queue.Signal(release_fence, release_value)`；
//! 只要消费方少 signal 一帧，解码器在复用该 slot 时就会卡在 GPU 侧 `Wait` 上，之后
//! 队列填满会拖住整个 D3D11 上下文。
//!
//! # 失败即永久回退
//!
//! GPU 共享路径是**尽力而为**：初始化任一步（找不到 `ID3D11Device5`、创建共享纹理/
//! 共享栅栏失败、VideoProcessor 不支持 NV12→BGRA8）或运行期任一帧失败，调用方
//! （[`super::MfVideoDecoder`]）会记录 [`GpuSharedFrame`] 的降级原因
//! （`gpu_fallback_reason()`），本帧及以后都走原有 CPU NV12 回读路径。GPU 输出对象
//! 一旦失败就被丢弃（不半死不活地重试）。
//!
//! # 色彩空间
//!
//! 输入 NV12 是 **BT.709 limited**（与解码侧/编码端 VUI 一致），输出 BGRA8 是
//! **full-range RGB**（`RGB_RANGE=0`）。`VideoProcessorSetStreamColorSpace` /
//! `VideoProcessorSetOutputColorSpace` 与 `...ColorSpace1`（`DXGI_COLOR_SPACE_*`）
//! 同时设置：老驱动认前者，新驱动按后者精确走 studio/full 范围。与
//! [`crate::mft_encoder::video_processor`] 的编码方向相反，别照抄那边的 `Nominal_Range`。

use crate::d3d11::D3d11;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr;
use windows::core::{Interface as _, BOOL, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE, RECT};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device5, ID3D11DeviceContext, ID3D11DeviceContext4, ID3D11Fence, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_FENCE_FLAG_SHARED,
    D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_TEX2D_VPIV,
    D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGIResource1;
use windows::Win32::Media::MediaFoundation::IMFDXGIBuffer;

/// slot 环里的共享纹理张数。
///
/// 3 张：一帧在被消费方采样、一帧刚产出待采样、一帧在解码器里写，覆盖典型流水线
/// 深度；超过 3 帧在途时解码器的 GPU `Wait` 会自然限流（不丢帧、不阻塞 CPU）。
pub const SLOT_COUNT: usize = 3;

/// 名义帧率（只用于 VideoProcessor 内容描述，不影响转换正确性）。
const NOMINAL_FPS: u32 = 60;

/// 输入视图缓存上限（DXVA 解码器的 DPB 纹理数组可能有多达十几到几十个切片；
/// 超了整表清空重建，避免无限增长）。
const MAX_CACHED_INPUT_VIEWS: usize = 64;

/// 一帧留在 GPU 上的解码结果（D3D11 产出、D3D12/wgpu 消费的零拷贝直出帧）。
///
/// 所有句柄都是 **NT 共享句柄**（`CreateSharedHandle`，`GENERIC_ALL`）：
///
/// - `texture_handle`：`ID3D11Texture2D`（`DXGI_FORMAT_B8G8R8A8_UNORM`，
///   `D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED`）。消费方用
///   `ID3D12Device::OpenSharedHandle(handle, IID_ID3D12Resource)` 打开，读写前按需做
///   `COMMON` ↔ `COPY_SOURCE`/`PIXEL_SHADER_RESOURCE` 的状态屏障。
/// - `produce_fence_handle` / `release_fence_handle`：`ID3D12Fence` 侧的共享栅栏
///   （`ID3D11Fence` 创建时带 `D3D11_FENCE_FLAG_SHARED`）。消费方用
///   `ID3D12Device::OpenSharedHandle(handle, IID_ID3D12Fence)` 打开。
///
/// 句柄由解码器缓存并持有到解码器销毁（`reconfigure`/drop 时关闭）；消费方只应在
/// 打开后自己持有 COM 对象，**不要** `CloseHandle` 这些句柄。
///
/// 同步协议（每帧）：
///
/// 1. 消费方 `queue.Wait(produce_fence, produce_value)`；
/// 2. 消费方采样/拷贝纹理；
/// 3. 消费方 `queue.Signal(release_fence, release_value)`（**丢帧也必须 signal**）。
///
/// 解码器在复用同一个 `slot` 前会等 `release_fence >= 该 slot 上一帧的 release_value`。
/// `produce_value` 与 `release_value` 对本帧相等、跨帧全局单调递增（1, 2, 3, …）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuSharedFrame {
    /// 可见宽度（已按显示光圈裁掉宏块填充）。
    pub width: u32,
    /// 可见高度。
    pub height: u32,
    /// NT 共享句柄：`ID3D11Texture2D`，BGRA8（`DXGI_FORMAT_B8G8R8A8_UNORM`）。
    pub texture_handle: isize,
    /// NT 共享句柄：`ID3D11Fence`（产帧完成信号）。
    pub produce_fence_handle: isize,
    /// 本帧产帧完成值：解码器在本帧 GPU 写完后 signal 到该值，消费方需 wait >= 该值才能采样。
    pub produce_value: u64,
    /// NT 共享句柄：`ID3D11Fence`（消费方用完释放信号）。
    pub release_fence_handle: isize,
    /// 本帧的释放值：消费方采样完后必须 signal 该 fence 到该值（帧丢弃也要 signal）。
    pub release_value: u64,
    /// 本帧占用的 slot 序号（`0..SLOT_COUNT`）。
    pub slot: u16,
}

/// [`SlotScheduler::reserve`] 的结果：本帧要用哪个 slot、等哪个 release 值、发哪个值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SlotReservation {
    /// 本帧写入的 slot 序号（`0..SLOT_COUNT`）。
    pub(super) slot: usize,
    /// 本帧的产帧完成值（同时也是 `release_value`）。
    pub(super) produce_value: u64,
    /// 本帧的释放值（消费方采样后 signal 到该值）。
    pub(super) release_value: u64,
    /// 复用 slot 前要等待的 release 值；首次使用该 slot 时为 `None`（不 wait）。
    pub(super) wait_for: Option<u64>,
}

/// slot 环 + 栅栏值的纯逻辑状态机（不碰任何 GPU 对象，便于单测锁住协议）。
///
/// 规则：
/// - slot 轮转 `0, 1, 2, 0, 1, 2, …`；
/// - `produce_value` 从 1 开始每帧 +1（0 留给栅栏初值，避免「初值即已完成」的歧义）；
/// - 每帧 `release_value == produce_value`（消费方把同一个值 signal 回 release 栅栏）；
/// - slot 首次使用不 wait，之后 wait 该 slot 上一帧的 `release_value`。
///
/// 失败语义：`reserve` 立即记账（即使随后 GPU 转换失败）。因为任一帧失败后调用方会
/// **永久**禁用 GPU 共享输出并丢弃整个对象，这个状态不会再被复用。
#[derive(Debug)]
pub(super) struct SlotScheduler {
    /// 下一个要分配的 slot。
    next_slot: usize,
    /// 最近一次分配的 produce 值（0 = 还没发过帧）。
    produce_value: u64,
    /// 每个 slot 最近一次发出的 release 值（`None` = 还没发过帧）。
    expected_release: [Option<u64>; SLOT_COUNT],
}

impl Default for SlotScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl SlotScheduler {
    /// 新建一个空环（所有 slot 都是首次使用）。
    pub(super) const fn new() -> Self {
        Self {
            next_slot: 0,
            produce_value: 0,
            expected_release: [None; SLOT_COUNT],
        }
    }

    /// 为下一帧预留 slot 与栅栏值。
    pub(super) fn reserve(&mut self) -> SlotReservation {
        let slot = self.next_slot % SLOT_COUNT;
        self.next_slot = (slot + 1) % SLOT_COUNT;
        let produce_value = self.produce_value.saturating_add(1);
        self.produce_value = produce_value;
        let wait_for = self.expected_release[slot];
        self.expected_release[slot] = Some(produce_value);
        SlotReservation {
            slot,
            produce_value,
            release_value: produce_value,
            wait_for,
        }
    }

    /// 每个 slot 当前记录的待释放值（测试用）。
    #[cfg(test)]
    pub(super) fn expected_release(&self) -> [Option<u64>; SLOT_COUNT] {
        self.expected_release
    }
}

/// 挂在 [`super::dxva::HardwareContext`] 上的 GPU 共享输出对象（惰性创建）。
pub(super) struct GpuSharedOutput {
    /// D3D11 立即上下文（只用来 `Flush` 提交 Wait/Blt/Signal）。
    context: ID3D11DeviceContext,
    /// 支持栅栏操作（`Wait` / `Signal`）的上下文接口。
    context4: ID3D11DeviceContext4,
    /// 创建输入视图用的 VideoDevice。
    video_device: ID3D11VideoDevice,
    /// VideoProcessor 调用入口。
    video_context: ID3D11VideoContext,
    /// 支持 `VideoProcessorSet*ColorSpace1`（DXGI 颜色空间枚举）的上下文入口。
    video_context1: ID3D11VideoContext1,
    /// VideoProcessor 枚举器（输入视图/输出视图都绑定它）。
    enumerator: ID3D11VideoProcessorEnumerator,
    /// NV12（可见区域裁剪）→ BGRA8 的转换器。
    processor: ID3D11VideoProcessor,
    /// slot 环里的共享 BGRA8 纹理（按 slot 索引）。
    ///
    /// 只用于保活：VideoProcessor 输出视图虽然持有底层资源，但显式持有纹理引用能
    /// 保证共享资源生命周期清晰（句柄关闭前纹理不被释放）。
    _textures: [ID3D11Texture2D; SLOT_COUNT],
    /// 每张共享纹理对应的 VideoProcessor 输出视图。
    output_views: [ID3D11VideoProcessorOutputView; SLOT_COUNT],
    /// 解码输出纹理的输入视图缓存。
    ///
    /// 键 = `(纹理裸指针, MipSlice, ArraySlice)`：DXVA 解码器输出的是纹理数组
    /// （DPB），每帧的 `IMFDXGIBuffer::GetSubresourceIndex` 指向不同数组切片，视图必须
    /// 按切片分别创建。同时持有纹理引用，防止地址复用后命中旧视图。
    input_views: Vec<(
        usize,
        u32,
        u32,
        ID3D11Texture2D,
        ID3D11VideoProcessorInputView,
    )>,
    /// 产帧完成栅栏（解码器 `Signal`，消费方 `Wait`）。
    produce_fence: ID3D11Fence,
    /// 消费释放栅栏（消费方 `Signal`，解码器复用 slot 前 `Wait`）。
    release_fence: ID3D11Fence,
    /// slot 环与栅栏值状态机。
    scheduler: SlotScheduler,
    /// 编码尺寸（输入 NV12 纹理尺寸，含宏块填充）。
    coded_width: u32,
    /// 编码尺寸（输入 NV12 纹理高度）。
    coded_height: u32,
    /// 可见区域左上角 x（源矩形左边界）。
    display_x: u32,
    /// 可见区域左上角 y（源矩形上边界）。
    display_y: u32,
    /// 可见宽度（也是共享 BGRA 纹理宽度）。
    width: u32,
    /// 可见高度（也是共享 BGRA 纹理高度）。
    height: u32,
    /// 每个 slot 共享纹理的 NT 句柄（以 `isize` 缓存，直接填进 [`GpuSharedFrame`]）。
    texture_handles: [isize; SLOT_COUNT],
    /// 产帧栅栏的 NT 共享句柄。
    produce_fence_handle: isize,
    /// 释放栅栏的 NT 共享句柄。
    release_fence_handle: isize,
    /// 本对象拥有的全部 NT 句柄（Drop 时 `CloseHandle`）。
    owned_handles: Vec<HANDLE>,
}

impl std::fmt::Debug for GpuSharedOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuSharedOutput")
            .field("coded", &(self.coded_width, self.coded_height))
            .field("display", &(self.width, self.height))
            .field("slot", &self.scheduler.next_slot)
            .finish_non_exhaustive()
    }
}

impl Drop for GpuSharedOutput {
    fn drop(&mut self) {
        for handle in self.owned_handles.drain(..) {
            // SAFETY: 句柄由 `CreateSharedHandle` 返回、只在 Drop 里关闭一次。
            let _ = unsafe { CloseHandle(handle) };
        }
    }
}

impl GpuSharedOutput {
    /// 在指定 D3D11 设备上创建 VideoProcessor、slot 环共享纹理与两条共享栅栏。
    ///
    /// `coded_width × coded_height` 是解码输出 NV12 纹理尺寸；`(display_x, display_y,
    /// width, height)` 是可见区域（VideoProcessor 的源矩形与共享 BGRA 纹理尺寸）。
    ///
    /// 所有参数都是 u32 而不是借用 [`super::OutputFormat`]，是为了让本模块只依赖
    /// 普通数值；越界/零尺寸由构造时校验。
    ///
    /// # Errors
    /// 设备不支持 `ID3D11Device5`/视频处理、VideoProcessor 不支持 NV12→BGRA8、纹理或
    /// 栅栏或共享句柄创建失败时返回带上下文的错误字符串（调用方据此整体回退 CPU）。
    pub(super) fn create(
        device: &D3d11,
        coded_width: u32,
        coded_height: u32,
        display_rect: (u32, u32, u32, u32),
    ) -> Result<Self, String> {
        let (display_x, display_y, width, height) = display_rect;
        if width == 0 || height == 0 {
            return Err(format!("GPU 共享输出尺寸不能为 0：{width}x{height}"));
        }
        if coded_width == 0 || coded_height == 0 {
            return Err(format!(
                "GPU 共享输出编码尺寸不能为 0：{coded_width}x{coded_height}"
            ));
        }
        if display_x
            .checked_add(width)
            .is_none_or(|end| end > coded_width)
        {
            return Err(format!(
                "GPU 共享输出可见区域 x={display_x} 宽={width} 超出编码宽度 {coded_width}"
            ));
        }
        if display_y
            .checked_add(height)
            .is_none_or(|end| end > coded_height)
        {
            return Err(format!(
                "GPU 共享输出可见区域 y={display_y} 高={height} 超出编码高度 {coded_height}"
            ));
        }

        let mut owned_handles: Vec<HANDLE> = Vec::new();
        let created = Self::create_with_handles(
            device,
            (coded_width, coded_height),
            display_rect,
            &mut owned_handles,
        );
        match created {
            Ok(mut output) => {
                output.owned_handles = owned_handles;
                Ok(output)
            }
            Err(err) => {
                // 失败路径：把已经创建出来的共享句柄逐个关闭，不泄漏内核句柄。
                for handle in owned_handles {
                    // SAFETY: 句柄由 `CreateSharedHandle` 返回，此处是唯一关闭点。
                    let _ = unsafe { CloseHandle(handle) };
                }
                Err(err)
            }
        }
    }

    /// [`Self::create`] 的本体（句柄统一记进 `owned_handles`，失败由调用方清理）。
    fn create_with_handles(
        device: &D3d11,
        coded: (u32, u32),
        display: (u32, u32, u32, u32),
        owned_handles: &mut Vec<HANDLE>,
    ) -> Result<Self, String> {
        let (coded_width, coded_height) = coded;
        let (display_x, display_y, width, height) = display;

        // 共享纹理/栅栏都要求 ID3D11Device5。
        let device5: ID3D11Device5 = device.device.cast().map_err(|err| {
            format!("D3D11 设备不支持 ID3D11Device5（无法创建共享栅栏/共享纹理）: {err}")
        })?;
        let context4: ID3D11DeviceContext4 = device.context.cast().map_err(|err| {
            format!("D3D11 上下文不支持 ID3D11DeviceContext4（无法 Wait/Signal 栅栏）: {err}")
        })?;
        let video_device: ID3D11VideoDevice = device
            .device
            .cast()
            .map_err(|err| format!("D3D11 设备不支持视频处理（ID3D11VideoDevice）: {err}"))?;
        let video_context: ID3D11VideoContext = device
            .context
            .cast()
            .map_err(|err| format!("D3D11 上下文不支持视频处理（ID3D11VideoContext）: {err}"))?;
        let video_context1: ID3D11VideoContext1 = device
            .context
            .cast()
            .map_err(|err| format!("D3D11 上下文不支持 ID3D11VideoContext1: {err}"))?;

        // 1) VideoProcessor 枚举器 + 转换器（输入编码尺寸 NV12，输出可见尺寸 BGRA8）。
        let rate = DXGI_RATIONAL {
            Numerator: NOMINAL_FPS,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: coded_width,
            InputHeight: coded_height,
            OutputFrameRate: rate,
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: `content` 指向本栈帧，`video_device` 有效。
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&raw const content) }
            .map_err(|err| format!("CreateVideoProcessorEnumerator 失败: {err}"))?;
        check_processor_format(&enumerator, DXGI_FORMAT_NV12, true)?;
        check_processor_format(&enumerator, DXGI_FORMAT_B8G8R8A8_UNORM, false)?;
        // SAFETY: `enumerator` 由本设备创建；速率转换索引 0 是默认模式。
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|err| format!("CreateVideoProcessor 失败: {err}"))?;

        // 2) 两条共享栅栏：produce（解码器 Signal / 消费方 Wait）、release（反向）。
        let produce_fence = create_shared_fence(&device5)?;
        let produce_handle = shared_handle_fence(&produce_fence)?;
        owned_handles.push(produce_handle);
        let release_fence = create_shared_fence(&device5)?;
        let release_handle = shared_handle_fence(&release_fence)?;
        owned_handles.push(release_handle);

        // 3) slot 环共享 BGRA8 纹理 + 各自的 VideoProcessor 输出视图。
        let mut textures = Vec::with_capacity(SLOT_COUNT);
        let mut output_views = Vec::with_capacity(SLOT_COUNT);
        let mut handle_values = [0isize; SLOT_COUNT];
        for handle_slot in &mut handle_values {
            let texture = create_shared_bgra_texture(&device.device, width, height)?;
            let handle = shared_handle_texture(&texture)?;
            owned_handles.push(handle);
            *handle_slot = handle_to_isize(handle);
            let view = create_output_view(&video_device, &enumerator, &texture)?;
            textures.push(texture);
            output_views.push(view);
        }
        let textures: [ID3D11Texture2D; SLOT_COUNT] = textures
            .try_into()
            .map_err(|_| "共享纹理数量与 slot 数不一致".to_owned())?;
        let output_views: [ID3D11VideoProcessorOutputView; SLOT_COUNT] = output_views
            .try_into()
            .map_err(|_| "输出视图数量与 slot 数不一致".to_owned())?;

        Ok(Self {
            context: device.context.clone(),
            context4,
            video_device,
            video_context,
            video_context1,
            enumerator,
            processor,
            _textures: textures,
            output_views,
            input_views: Vec::new(),
            produce_fence,
            release_fence,
            scheduler: SlotScheduler::new(),
            coded_width,
            coded_height,
            display_x,
            display_y,
            width,
            height,
            texture_handles: handle_values,
            produce_fence_handle: handle_to_isize(produce_handle),
            release_fence_handle: handle_to_isize(release_handle),
            owned_handles: Vec::new(),
        })
    }

    /// 把一帧解码输出（`IMFDXGIBuffer` 里的 NV12 纹理）转成 slot 里的一张共享 BGRA8
    /// 纹理并返回描述符。
    ///
    /// 本方法只做**CPU 侧提交**：选 slot →（复用则 GPU 侧 Wait release）→
    /// `VideoProcessorBlt` → `Signal(produce)` → `Flush`。真正的像素转换与等待都在
    /// GPU 队列上按顺序完成。
    ///
    /// # Errors
    /// 解码输出纹理不是 NV12/尺寸不符、输入视图或 `VideoProcessorBlt` 失败、栅栏
    /// Wait/Signal 失败时返回错误字符串；调用方据此永久回退 CPU 路径。
    pub(super) fn convert(&mut self, buffer: &IMFDXGIBuffer) -> Result<GpuSharedFrame, String> {
        let texture = dxgi_texture(buffer)?;
        // SAFETY: `buffer` 有效；subresource 索引由 MFT 给出。
        let subresource = unsafe { buffer.GetSubresourceIndex() }
            .map_err(|err| format!("IMFDXGIBuffer::GetSubresourceIndex 失败: {err}"))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `texture` 有效；`desc` 指向本栈帧。
        unsafe { texture.GetDesc(&raw mut desc) };
        if desc.Format != DXGI_FORMAT_NV12 {
            return Err(format!(
                "DXGI 解码输出不是 NV12（{:?}），无法走 GPU 共享输出",
                desc.Format
            ));
        }
        if desc.Width != self.coded_width || desc.Height != self.coded_height {
            return Err(format!(
                "DXGI 解码输出 {}x{} 与协商的编码尺寸 {}x{} 不一致",
                desc.Width, desc.Height, self.coded_width, self.coded_height
            ));
        }

        // DXVA 解码器把参考帧排在纹理数组里，subresource 随帧变化：拆成 Mip/Array 切片。
        let mip_levels = desc.MipLevels.max(1);
        let mip_slice = subresource % mip_levels;
        let array_slice = subresource / mip_levels;
        let input_view = self.input_view(&texture, mip_slice, array_slice)?;
        let reservation = self.scheduler.reserve();
        let slot = reservation.slot;

        // 复用 slot：等消费方把上一帧释放掉（GPU 侧等待，不阻塞 CPU）。
        if let Some(previous) = reservation.wait_for {
            // SAFETY: `release_fence`/`context4` 有效；Wait 是 GPU 侧等待命令，
            // 顺序排在后面的 VideoProcessorBlt 之前。
            unsafe { self.context4.Wait(&self.release_fence, previous) }.map_err(|err| {
                format!("ID3D11DeviceContext4::Wait(release_fence={previous}) 失败: {err}")
            })?;
        }
        self.blt(&input_view, slot)?;
        // SAFETY: `produce_fence` 有效；Signal 在本帧写入命令之后记录完成值。
        unsafe {
            self.context4
                .Signal(&self.produce_fence, reservation.produce_value)
        }
        .map_err(|err| {
            format!(
                "ID3D11DeviceContext4::Signal(produce_fence={}) 失败: {err}",
                reservation.produce_value
            )
        })?;
        // 立即上下文是延后提交的：必须 Flush 才能让 D3D12 队列观察到 produce signal。
        // SAFETY: 立即上下文有效；`Flush` 只把已提交命令推给驱动。
        unsafe { self.context.Flush() };

        let texture_handle = self
            .texture_handles
            .get(slot)
            .copied()
            .ok_or_else(|| format!("slot {slot} 越界"))?;
        Ok(GpuSharedFrame {
            width: self.width,
            height: self.height,
            texture_handle,
            produce_fence_handle: self.produce_fence_handle,
            produce_value: reservation.produce_value,
            release_fence_handle: self.release_fence_handle,
            release_value: reservation.release_value,
            slot: u16::try_from(slot).map_err(|_| format!("slot {slot} 无法转为 u16"))?,
        })
    }

    /// 一次 `VideoProcessorBlt`：NV12 输入视图（按可见区域裁源矩形）→ slot 的 BGRA8。
    fn blt(&self, input_view: &ID3D11VideoProcessorInputView, slot: usize) -> Result<(), String> {
        let output_view = self
            .output_views
            .get(slot)
            .ok_or_else(|| format!("VideoProcessor 输出视图缺少 slot {slot}"))?;
        let left = i32::try_from(self.display_x).map_err(|_| "源矩形 x 溢出".to_owned())?;
        let top = i32::try_from(self.display_y).map_err(|_| "源矩形 y 溢出".to_owned())?;
        let right = i32::try_from(
            self.display_x
                .checked_add(self.width)
                .ok_or_else(|| "源矩形右边界溢出".to_owned())?,
        )
        .map_err(|_| "源矩形右边界溢出".to_owned())?;
        let bottom = i32::try_from(
            self.display_y
                .checked_add(self.height)
                .ok_or_else(|| "源矩形下边界溢出".to_owned())?,
        )
        .map_err(|_| "源矩形下边界溢出".to_owned())?;
        let source = RECT {
            left,
            top,
            right,
            bottom,
        };
        let target = RECT {
            left: 0,
            top: 0,
            right: right.saturating_sub(left),
            bottom: bottom.saturating_sub(top),
        };

        // 输入是 BT.709 limited（16–235），输出是 full-range RGB。
        let limited = u32::try_from(D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235.0).unwrap_or(1);
        let input_space = color_space(0, false, true, limited);
        let output_space = color_space(0, false, false, 0);

        // `pInputSurface` 是 ManuallyDrop：Blt 不接管所有权，调用后手动取出释放。
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: BOOL(1),
            OutputIndex: 0,
            InputFrameOrField: 0,
            ..Default::default()
        };
        stream.pInputSurface = ManuallyDrop::new(Some(input_view.clone()));

        // SAFETY: 所有接口都由本对象持有且来自同一设备；rect/stream 都指向本栈帧。
        // 颜色空间/矩形都是设备状态写入，Blt 失败时返回错误，调用方永久回退 CPU。
        let result = unsafe {
            self.video_context.VideoProcessorSetStreamFrameFormat(
                &self.processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            self.video_context.VideoProcessorSetStreamSourceRect(
                &self.processor,
                0,
                true,
                Some(&raw const source),
            );
            self.video_context.VideoProcessorSetStreamDestRect(
                &self.processor,
                0,
                true,
                Some(&raw const target),
            );
            self.video_context.VideoProcessorSetOutputTargetRect(
                &self.processor,
                true,
                Some(&raw const target),
            );
            self.video_context.VideoProcessorSetStreamColorSpace(
                &self.processor,
                0,
                &raw const input_space,
            );
            self.video_context
                .VideoProcessorSetOutputColorSpace(&self.processor, &raw const output_space);
            self.video_context1.VideoProcessorSetStreamColorSpace1(
                &self.processor,
                0,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
            self.video_context1.VideoProcessorSetOutputColorSpace1(
                &self.processor,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            self.video_context.VideoProcessorBlt(
                &self.processor,
                output_view,
                0,
                std::slice::from_ref(&stream),
            )
        };
        // SAFETY: 与上面的 ManuallyDrop::new 配对，释放本函数持有的接口引用。
        unsafe { drop(ManuallyDrop::take(&mut stream.pInputSurface)) };
        result.map_err(|err| format!("VideoProcessorBlt(NV12→BGRA8) 失败: {err}"))
    }

    /// 取得（或创建并缓存）解码输出纹理指定切片的 VideoProcessor 输入视图。
    fn input_view(
        &mut self,
        texture: &ID3D11Texture2D,
        mip_slice: u32,
        array_slice: u32,
    ) -> Result<ID3D11VideoProcessorInputView, String> {
        let key = texture.as_raw() as usize;
        if let Some((_, _, _, _, view)) =
            self.input_views.iter().find(|(pointer, mip, array, _, _)| {
                *pointer == key && *mip == mip_slice && *array == array_slice
            })
        {
            return Ok(view.clone());
        }
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: mip_slice,
                    ArraySlice: array_slice,
                },
            },
        };
        let mut view: Option<ID3D11VideoProcessorInputView> = None;
        // SAFETY: `texture` 是本设备上的 NV12 2D 纹理（格式/尺寸已校验），`desc` 与
        // 输出指针都在本栈帧。
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                texture,
                &self.enumerator,
                &raw const desc,
                Some(&raw mut view),
            )
        }
        .map_err(|err| format!("CreateVideoProcessorInputView(NV12) 失败: {err}"))?;
        let view = view.ok_or_else(|| "CreateVideoProcessorInputView 返回空接口".to_owned())?;
        if self.input_views.len() >= MAX_CACHED_INPUT_VIEWS {
            self.input_views.clear();
        }
        // 同时持有纹理引用：缓存键是裸指针，纹理必须活到视图被移除。
        self.input_views
            .push((key, mip_slice, array_slice, texture.clone(), view.clone()));
        Ok(view)
    }
}

/// 组装 `D3D11_VIDEO_PROCESSOR_COLOR_SPACE` 位域。
///
/// 布局：bit0 `Usage`、bit1 `RGB_Range`（1 = limited）、bit2 `YCbCr_Matrix`
/// （1 = BT.709）、bit3 `YCbCr_xvYCC`、bit4–5 `Nominal_Range`。
fn color_space(
    usage: u32,
    rgb_limited: bool,
    bt709: bool,
    nominal_range: u32,
) -> D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
        _bitfield: (usage & 1)
            | (u32::from(rgb_limited) << 1)
            | (u32::from(bt709) << 2)
            | ((nominal_range & 0b11) << 4),
    }
}

/// 校验 VideoProcessor 是否支持指定输入/输出格式。
fn check_processor_format(
    enumerator: &ID3D11VideoProcessorEnumerator,
    format: DXGI_FORMAT,
    input: bool,
) -> Result<(), String> {
    // SAFETY: `enumerator` 有效；只查询能力。
    let flags = unsafe { enumerator.CheckVideoProcessorFormat(format) }
        .map_err(|err| format!("CheckVideoProcessorFormat({format:?}) 失败: {err}"))?;
    let needed = if input {
        D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0
    } else {
        D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0
    };
    let needed = u32::try_from(needed).unwrap_or(0);
    if flags & needed == 0 {
        return Err(format!(
            "VideoProcessor 不支持该{}格式 {format:?}（support flags = {flags:#x}）",
            if input { "输入" } else { "输出" }
        ));
    }
    Ok(())
}

/// 创建一条共享栅栏（初值 0，`D3D11_FENCE_FLAG_SHARED`）。
fn create_shared_fence(device5: &ID3D11Device5) -> Result<ID3D11Fence, String> {
    let mut fence: Option<ID3D11Fence> = None;
    // SAFETY: `device5` 有效；`fence` 指向本栈帧。
    unsafe { device5.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &raw mut fence) }
        .map_err(|err| format!("ID3D11Device5::CreateFence(shared) 失败: {err}"))?;
    fence.ok_or_else(|| "CreateFence(shared) 返回空接口".to_owned())
}

/// 取栅栏的 NT 共享句柄（`GENERIC_ALL`）。
fn shared_handle_fence(fence: &ID3D11Fence) -> Result<HANDLE, String> {
    // SAFETY: `fence` 创建时带 `D3D11_FENCE_FLAG_SHARED`；无安全属性、无名字。
    unsafe { fence.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null()) }
        .map_err(|err| format!("ID3D11Fence::CreateSharedHandle 失败: {err}"))
}

/// 创建一张可共享的 BGRA8 纹理（`D3D11_RESOURCE_MISC_SHARED_NTHANDLE | SHARED`）。
fn create_shared_bgra_texture(
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, String> {
    let bind = u32::try_from(D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0)
        .map_err(|_| "BGRA 共享纹理绑定标志溢出".to_owned())?;
    let misc = u32::try_from(D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED.0)
        .map_err(|_| "BGRA 共享纹理 MiscFlags 溢出".to_owned())?;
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
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: misc,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: `desc` 指向本栈帧；`texture` 是输出槽。
    unsafe { device.CreateTexture2D(&raw const desc, None, Some(&raw mut texture)) }
        .map_err(|err| format!("CreateTexture2D(共享 BGRA {width}x{height}) 失败: {err}"))?;
    texture.ok_or_else(|| "CreateTexture2D(共享 BGRA) 返回空纹理".to_owned())
}

/// 取共享纹理的 NT 句柄（`GENERIC_ALL`）。
fn shared_handle_texture(texture: &ID3D11Texture2D) -> Result<HANDLE, String> {
    let resource: IDXGIResource1 = texture
        .cast()
        .map_err(|err| format!("共享纹理不支持 IDXGIResource1: {err}"))?;
    // SAFETY: 纹理带 `D3D11_RESOURCE_MISC_SHARED_NTHANDLE`；无安全属性、无名字。
    unsafe { resource.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null()) }
        .map_err(|err| format!("IDXGIResource1::CreateSharedHandle 失败: {err}"))
}

/// 创建共享纹理的 VideoProcessor 输出视图。
fn create_output_view(
    video_device: &ID3D11VideoDevice,
    enumerator: &ID3D11VideoProcessorEnumerator,
    texture: &ID3D11Texture2D,
) -> Result<ID3D11VideoProcessorOutputView, String> {
    let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
        },
    };
    let mut view: Option<ID3D11VideoProcessorOutputView> = None;
    // SAFETY: `texture` 是有效的 BGRA8 2D 纹理，`desc` 与输出指针都在本栈帧。
    unsafe {
        video_device.CreateVideoProcessorOutputView(
            texture,
            enumerator,
            &raw const desc,
            Some(&raw mut view),
        )
    }
    .map_err(|err| format!("CreateVideoProcessorOutputView 失败: {err}"))?;
    view.ok_or_else(|| "CreateVideoProcessorOutputView 返回空接口".to_owned())
}

/// 从 `IMFDXGIBuffer` 取出底层 `ID3D11Texture2D`。
fn dxgi_texture(buffer: &IMFDXGIBuffer) -> Result<ID3D11Texture2D, String> {
    let mut raw: *mut c_void = ptr::null_mut();
    // SAFETY: IID 与 `ID3D11Texture2D` 匹配；`raw` 指向本栈帧，成功后由
    // `Type::from_abi` 接管引用计数。
    unsafe { buffer.GetResource(&ID3D11Texture2D::IID, &raw mut raw) }
        .map_err(|err| format!("IMFDXGIBuffer::GetResource 失败: {err}"))?;
    if raw.is_null() {
        return Err("IMFDXGIBuffer::GetResource 返回空纹理".to_owned());
    }
    // SAFETY: 成功路径的 `raw` 非空且引用计数为 1。
    unsafe { windows::core::Type::from_abi(raw) }
        .map_err(|err| format!("IMFDXGIBuffer 资源接口转换失败: {err}"))
}

/// 把 Win32 `HANDLE` 转成对外暴露的 `isize`（指针宽度的稳定数值表示）。
fn handle_to_isize(handle: HANDLE) -> isize {
    handle.0 as isize
}

#[cfg(test)]
mod tests {
    //! 纯逻辑单测 + **真机** GPU 互操作测试（D3D11 共享纹理/共享栅栏 → D3D12 读回）。

    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::print_stdout,
        clippy::print_stderr,
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::too_many_lines,
        clippy::ptr_as_ptr,
        clippy::indexing_slicing
    )]

    use super::*;
    use crate::codec::CodecKind;
    use crate::decode::{
        nv12_to_rgba, DecodedH264Frame, H264DecodePath, H264HardwarePreference, H264OutputMode,
        MfVideoDecoder,
    };
    use crate::mft_encoder::MfVideoEncoder;
    use std::collections::{HashMap, VecDeque};
    use std::time::Instant;
    use windows::core::{IUnknown, Interface};
    use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
    use windows::Win32::Graphics::Direct3D12::{
        D3D12CreateDevice, ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue,
        ID3D12Device, ID3D12Fence, ID3D12GraphicsCommandList, ID3D12PipelineState, ID3D12Resource,
        D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_COMMAND_QUEUE_FLAG_NONE,
        D3D12_FENCE_FLAG_NONE, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES,
        D3D12_HEAP_TYPE_READBACK, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_RANGE,
        D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_FLAG_NONE,
        D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC,
        D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATES,
        D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_TRANSITION_BARRIER,
        D3D12_SUBRESOURCE_FOOTPRINT, D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
        D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
    };
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    /// slot 环：轮转 `0,1,2,0,…`、值从 1 递增、首次不 wait、复用时 wait 上一帧 release。
    #[test]
    fn slot_scheduler_rotates_slots_and_pairs_fence_values() {
        let mut scheduler = SlotScheduler::new();
        let frames: Vec<SlotReservation> = (0..8).map(|_| scheduler.reserve()).collect();
        for (index, frame) in frames.iter().enumerate() {
            assert_eq!(
                frame.slot,
                index % SLOT_COUNT,
                "第 {index} 帧 slot 轮转错误"
            );
            assert_eq!(frame.produce_value, index as u64 + 1, "produce 值从 1 递增");
            assert_eq!(
                frame.release_value, frame.produce_value,
                "release_value 必须等于本帧 produce_value"
            );
            let expected_wait = if index < SLOT_COUNT {
                None
            } else {
                Some((index - SLOT_COUNT) as u64 + 1)
            };
            assert_eq!(
                frame.wait_for, expected_wait,
                "第 {index} 帧应等待上一轮同 slot 的 release 值"
            );
        }
        // 8 帧后各 slot 最近一次发出的值：slot0=7、slot1=8、slot2=6。
        assert_eq!(scheduler.expected_release(), [Some(7), Some(8), Some(6)]);
    }

    /// 空环默认状态与 `new()` 一致。
    #[test]
    fn slot_scheduler_default_matches_new() {
        let mut from_default = SlotScheduler::default();
        let mut from_new = SlotScheduler::new();
        assert_eq!(from_default.reserve(), from_new.reserve());
    }

    /// 测试画面：8 条竖向纯色条 + 随帧移动的白色方块（保证帧间内容变化明显）。
    fn test_pattern(width: u32, height: u32, frame: usize) -> Vec<u8> {
        const BARS: [(u8, u8, u8); 8] = [
            (235, 30, 30),
            (30, 200, 40),
            (40, 60, 220),
            (230, 220, 40),
            (40, 210, 220),
            (210, 50, 200),
            (240, 240, 240),
            (90, 90, 90),
        ];
        let bar_width = (width / 8).max(1);
        let block_x = (frame as u32 * 53) % (width - 64);
        let block_y = (frame as u32 * 29) % (height - 64);
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let (mut r, mut g, mut b) = BARS[(x / bar_width) as usize % BARS.len()];
                if x >= block_x && x < block_x + 64 && y >= block_y && y < block_y + 64 {
                    r = 250;
                    g = 250;
                    b = 250;
                }
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
        }
        rgba
    }

    /// D3D12 侧的共享帧消费器（测试专用）：打开 NT 句柄、按栅栏同步、拷到回读缓冲读回。
    struct D3d12Harness {
        device: ID3D12Device,
        queue: ID3D12CommandQueue,
        allocator: ID3D12CommandAllocator,
        list: ID3D12GraphicsCommandList,
        list_base: ID3D12CommandList,
        readback: ID3D12Resource,
        completion_fence: ID3D12Fence,
        event: HANDLE,
        completion_value: u64,
        textures: HashMap<isize, ID3D12Resource>,
        fences: HashMap<isize, ID3D12Fence>,
        width: u32,
        height: u32,
        row_pitch: u32,
    }

    impl Drop for D3d12Harness {
        fn drop(&mut self) {
            // SAFETY: `event` 由 CreateEventW 创建，只在这里关闭一次。
            let _ = unsafe { CloseHandle(self.event) };
        }
    }

    impl D3d12Harness {
        /// 按 LUID 选同一块适配器建 D3D12 设备，并建队列/命令列表/回读缓冲/完成栅栏。
        fn new(adapter_luid: u64, width: u32, height: u32) -> Self {
            // SAFETY: 无参工厂创建；枚举到末尾返回错误即结束。
            let factory: IDXGIFactory1 =
                unsafe { CreateDXGIFactory1() }.expect("CreateDXGIFactory1");
            let mut chosen = None;
            for index in 0..16u32 {
                let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
                    break;
                };
                // SAFETY: `adapter` 是枚举得到的有效 COM 接口。
                let desc = unsafe { adapter.GetDesc1() }.expect("IDXGIAdapter1::GetDesc1");
                let luid = (u64::from(desc.AdapterLuid.HighPart.cast_unsigned()) << 32)
                    | u64::from(desc.AdapterLuid.LowPart);
                if luid == adapter_luid {
                    chosen = Some(adapter);
                    break;
                }
            }
            let adapter = chosen.unwrap_or_else(|| {
                panic!("未找到 LUID {adapter_luid:#x} 对应的 DXGI 适配器（无法与解码器同卡）")
            });
            let unknown: IUnknown = adapter.cast().expect("IDXGIAdapter1 -> IUnknown");
            let mut device: Option<ID3D12Device> = None;
            // SAFETY: `unknown` 有效；输出指针指向栈上 Option。
            unsafe { D3D12CreateDevice(&unknown, D3D_FEATURE_LEVEL_11_0, &raw mut device) }
                .expect("D3D12CreateDevice（按解码器适配器 LUID）");
            let device = device.expect("D3D12CreateDevice 返回空设备");

            let queue_desc = D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                Priority: 0,
                Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
                NodeMask: 0,
            };
            // SAFETY: `queue_desc` 指向本栈帧；返回接口引用计数为 1。
            let queue: ID3D12CommandQueue =
                unsafe { device.CreateCommandQueue::<ID3D12CommandQueue>(&raw const queue_desc) }
                    .expect("CreateCommandQueue");
            // SAFETY: 纯枚举参数创建对象。
            let allocator: ID3D12CommandAllocator = unsafe {
                device.CreateCommandAllocator::<ID3D12CommandAllocator>(
                    D3D12_COMMAND_LIST_TYPE_DIRECT,
                )
            }
            .expect("CreateCommandAllocator");
            // SAFETY: allocator 有效、初始 PSO 传空（只做 Copy + Barrier）。
            let list: ID3D12GraphicsCommandList = unsafe {
                device.CreateCommandList::<_, _, ID3D12GraphicsCommandList>(
                    0,
                    D3D12_COMMAND_LIST_TYPE_DIRECT,
                    &allocator,
                    None::<&ID3D12PipelineState>,
                )
            }
            .expect("CreateCommandList");
            let list_base: ID3D12CommandList =
                list.cast().expect("GraphicsCommandList -> CommandList");
            // CreateCommandList 返回的列表处于录制中；首帧 Reset 分配器前必须先 Close。
            // SAFETY: 列表刚创建、尚未录制任何命令，直接 Close 是标准初始化步骤。
            unsafe { list.Close() }.expect("初始 Close 命令列表");

            let row_pitch = (width * 4).div_ceil(256) * 256;
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_READBACK,
                CPUPageProperty:
                    windows::Win32::Graphics::Direct3D12::D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
                MemoryPoolPreference:
                    windows::Win32::Graphics::Direct3D12::D3D12_MEMORY_POOL_UNKNOWN,
                CreationNodeMask: 1,
                VisibleNodeMask: 1,
            };
            // 回读目标用线性 Buffer（最常见的 READBACK 用法）：CopyTextureRegion 的
            // PLACED_FOOTPRINT 描述的是同一块内存里的行距排布，没必要再建 Texture2D。
            let resource_desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Alignment: 0,
                Width: u64::from(row_pitch) * u64::from(height),
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_NONE,
            };
            let mut readback: Option<ID3D12Resource> = None;
            // SAFETY: heap/desc 都指向本栈帧；输出指针是栈上 Option。
            unsafe {
                device.CreateCommittedResource::<ID3D12Resource>(
                    &raw const heap,
                    D3D12_HEAP_FLAG_NONE,
                    &raw const resource_desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &raw mut readback,
                )
            }
            .expect("CreateCommittedResource(READBACK)");
            let readback = readback.expect("回读缓冲返回空资源");

            // SAFETY: 完成栅栏初值 0、非共享。
            let completion_fence: ID3D12Fence = unsafe {
                device
                    .CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE)
                    .expect("CreateFence")
            };
            // SAFETY: 匿名自动复位事件，初值未触发。
            let event =
                unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.expect("CreateEventW");

            Self {
                device,
                queue,
                allocator,
                list,
                list_base,
                readback,
                completion_fence,
                event,
                completion_value: 0,
                textures: HashMap::new(),
                fences: HashMap::new(),
                width,
                height,
                row_pitch,
            }
        }

        /// 打开（或取缓存的）共享纹理 NT 句柄。
        fn texture(&mut self, handle: isize) -> ID3D12Resource {
            if let Some(texture) = self.textures.get(&handle) {
                return texture.clone();
            }
            let mut texture: Option<ID3D12Resource> = None;
            // SAFETY: `handle` 是解码器持有的 NT 共享句柄；输出指针指向栈上 Option。
            unsafe {
                self.device.OpenSharedHandle::<ID3D12Resource>(
                    HANDLE(handle as *mut c_void),
                    &raw mut texture,
                )
            }
            .unwrap_or_else(|err| panic!("D3D12 OpenSharedHandle(纹理 {handle:#x}) 失败: {err}"));
            let texture = texture.expect("OpenSharedHandle(纹理) 返回空资源");
            self.textures.insert(handle, texture.clone());
            texture
        }

        /// 打开（或取缓存的）共享栅栏 NT 句柄。
        fn fence(&mut self, handle: isize) -> ID3D12Fence {
            if let Some(fence) = self.fences.get(&handle) {
                return fence.clone();
            }
            let mut fence: Option<ID3D12Fence> = None;
            // SAFETY: `handle` 是解码器持有的 NT 共享栅栏句柄；输出指针指向栈上 Option。
            unsafe {
                self.device
                    .OpenSharedHandle::<ID3D12Fence>(HANDLE(handle as *mut c_void), &raw mut fence)
            }
            .unwrap_or_else(|err| panic!("D3D12 OpenSharedHandle(栅栏 {handle:#x}) 失败: {err}"));
            let fence = fence.expect("OpenSharedHandle(栅栏) 返回空对象");
            self.fences.insert(handle, fence.clone());
            fence
        }

        /// 按栅栏协议消费一帧：等 produce → 拷到回读缓冲 → signal release → 等完成 → Map。
        ///
        /// 所有 GPU 等待都有 5 s 超时：坏实现只会让测试失败，不会永久挂住。
        fn read_frame(&mut self, frame: &GpuSharedFrame) -> Vec<u8> {
            assert_eq!(
                (frame.width, frame.height),
                (self.width, self.height),
                "GPU 共享帧尺寸应与测试尺寸一致"
            );
            let texture = self.texture(frame.texture_handle);
            let produce = self.fence(frame.produce_fence_handle);
            let release = self.fence(frame.release_fence_handle);

            // 1) queue.Wait(produce_fence, produce_value)
            // SAFETY: produce 栅栏有效；Wait 是队列上的 GPU 等待。
            unsafe { self.queue.Wait(&produce, frame.produce_value) }
                .expect("ID3D12CommandQueue::Wait(produce)");
            // 2) 录制：COMMON → COPY_SOURCE → CopyTextureRegion → COPY_SOURCE → COMMON
            // SAFETY: 上一帧已完成（每次 read_frame 末尾都等过完成栅栏），可以 Reset。
            unsafe { self.allocator.Reset() }.expect("ID3D12CommandAllocator::Reset");
            // SAFETY: allocator 有效、无 PSO。
            unsafe {
                self.list
                    .Reset(&self.allocator, None::<&ID3D12PipelineState>)
            }
            .expect("ID3D12GraphicsCommandList::Reset");
            transition(
                &self.list,
                &texture,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            );
            copy_to_readback(
                &self.list,
                &texture,
                &self.readback,
                self.width,
                self.height,
                self.row_pitch,
            );
            transition(
                &self.list,
                &texture,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_COMMON,
            );
            // SAFETY: 命令列表有效且已录制完毕。
            unsafe { self.list.Close() }.expect("ID3D12GraphicsCommandList::Close");
            // SAFETY: `list_base` 是同一个命令列表的基接口，已 Close。
            unsafe {
                self.queue
                    .ExecuteCommandLists(&[Some(self.list_base.clone())]);
            }
            // 3) 消费释放信号（本测试对着同一 queue 顺序执行，读完即释放）。
            // SAFETY: release 栅栏有效；Signal 排在拷贝命令之后。
            unsafe { self.queue.Signal(&release, frame.release_value) }
                .expect("ID3D12CommandQueue::Signal(release)");

            // 4) 用完成栅栏 + 事件等待 GPU 执行完毕（5 s 超时）。
            self.completion_value = self.completion_value.saturating_add(1);
            let value = self.completion_value;
            // SAFETY: 完成栅栏有效。
            unsafe { self.queue.Signal(&self.completion_fence, value) }
                .expect("ID3D12CommandQueue::Signal(completion)");
            // SAFETY: 事件句柄有效；value 已排在队列上。
            unsafe {
                self.completion_fence
                    .SetEventOnCompletion(value, self.event)
            }
            .expect("ID3D12Fence::SetEventOnCompletion");
            // SAFETY: 事件句柄由本结构体持有，5 s 超时不会永久阻塞。
            let wait = unsafe { WaitForSingleObject(self.event, 5_000) };
            if wait != WAIT_OBJECT_0 {
                // SAFETY: 纯查询，无副作用。
                let completed = unsafe { self.completion_fence.GetCompletedValue() };
                panic!(
                    "等待 D3D12 帧读回超时（slot={} produce={} release={} completion={value} completed={completed} wait={} WAIT_TIMEOUT={}）",
                    frame.slot, frame.produce_value, frame.release_value, wait.0, WAIT_TIMEOUT.0
                );
            }

            // 5) Map 回读缓冲，按 RowPitch 拷成紧包 BGRA。
            let mut data: *mut c_void = ptr::null_mut();
            // SAFETY: 回读缓冲为 READBACK 堆；Map 的成功路径返回可读指针。
            unsafe { self.readback.Map(0, None, Some(&raw mut data)) }
                .expect("ID3D12Resource::Map(readback)");
            assert!(!data.is_null(), "回读缓冲 Map 返回空指针");
            let row_bytes = usize::try_from(self.width * 4).expect("行字节数");
            let rows = usize::try_from(self.height).expect("行数");
            let pitch = usize::try_from(self.row_pitch).expect("RowPitch");
            let mut bgra = vec![0u8; row_bytes * rows];
            for row in 0..rows {
                // SAFETY: Map 保证回读缓冲至少 RowPitch × Height 字节可读；源与目标不重叠。
                unsafe {
                    ptr::copy_nonoverlapping(
                        data.cast::<u8>().add(row * pitch),
                        bgra.as_mut_ptr().add(row * row_bytes),
                        row_bytes,
                    );
                }
            }
            let written_range = D3D12_RANGE { Begin: 0, End: 0 };
            // SAFETY: 与上面的 Map 配对；CPU 未写，写入范围传空区间。
            unsafe { self.readback.Unmap(0, Some(&raw const written_range)) };
            bgra
        }
    }

    /// 在命令列表上录一条资源状态转换屏障，并及时释放我们自己 clone 的引用。
    fn transition(
        list: &ID3D12GraphicsCommandList,
        resource: &ID3D12Resource,
        before: D3D12_RESOURCE_STATES,
        after: D3D12_RESOURCE_STATES,
    ) {
        let mut barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: ManuallyDrop::new(Some(resource.clone())),
                    Subresource: 0,
                    StateBefore: before,
                    StateAfter: after,
                }),
            },
        };
        // SAFETY: barrier 指向本栈帧；命令列表有效。
        unsafe { list.ResourceBarrier(std::slice::from_ref(&barrier)) };
        // SAFETY: 手动取出并释放 `ManuallyDrop` 里 clone 的引用，避免引用计数泄漏。
        unsafe {
            let mut inner = ManuallyDrop::take(&mut barrier.Anonymous.Transition);
            drop(ManuallyDrop::take(&mut inner.pResource));
        }
    }

    /// 录一条共享纹理 → 回读缓冲的 `CopyTextureRegion`，并释放 clone 的引用。
    fn copy_to_readback(
        list: &ID3D12GraphicsCommandList,
        shared: &ID3D12Resource,
        readback: &ID3D12Resource,
        width: u32,
        height: u32,
        row_pitch: u32,
    ) {
        let mut source = D3D12_TEXTURE_COPY_LOCATION {
            pResource: ManuallyDrop::new(Some(shared.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        let mut destination = D3D12_TEXTURE_COPY_LOCATION {
            pResource: ManuallyDrop::new(Some(readback.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        Width: width,
                        Height: height,
                        Depth: 1,
                        RowPitch: row_pitch,
                    },
                },
            },
        };
        // SAFETY: 两张资源有效且格式/尺寸匹配；位置结构指向本栈帧。
        unsafe {
            list.CopyTextureRegion(&raw const destination, 0, 0, 0, &raw const source, None);
        }
        // SAFETY: 手动释放 `ManuallyDrop` 里 clone 的引用。
        unsafe {
            drop(ManuallyDrop::take(&mut source.pResource));
            drop(ManuallyDrop::take(&mut destination.pResource));
        }
    }

    /// GPU 帧与 CPU 参考帧的 RGB 误差统计。
    struct ColorError {
        /// 全帧 RGB 通道平均绝对差。
        mean: f64,
        /// 单通道最大绝对差。
        max: u32,
        /// 差值 > 8 的通道占比。
        over8_fraction: f64,
        /// 最大差所在像素 `(x, y, GPU RGB, CPU RGB)`。
        max_pixel: (u32, u32, [u8; 3], [u8; 3]),
    }

    /// 逐像素比较 GPU 帧（BGRA8）与 CPU NV12→RGBA 参考（RGBA8）的 RGB。
    fn rgb_error_stats(gpu_bgra: &[u8], cpu_rgba: &[u8], width: u32) -> ColorError {
        assert_eq!(gpu_bgra.len(), cpu_rgba.len(), "GPU/CPU 帧字节数应一致");
        let mut sum = 0u64;
        let mut max = 0u32;
        let mut over8 = 0u64;
        let mut channels = 0u64;
        let mut max_index = 0usize;
        for (index, (gpu, cpu)) in gpu_bgra
            .as_chunks::<4>()
            .0
            .iter()
            .zip(cpu_rgba.as_chunks::<4>().0.iter())
            .enumerate()
        {
            for (gpu_value, cpu_value) in [(gpu[0], cpu[2]), (gpu[1], cpu[1]), (gpu[2], cpu[0])] {
                let diff = u32::from(gpu_value.abs_diff(cpu_value));
                sum += u64::from(diff);
                if diff > 8 {
                    over8 += 1;
                }
                if diff > max {
                    max = diff;
                    max_index = index;
                }
                channels += 1;
            }
        }
        let width_usize = usize::try_from(width).unwrap_or(1).max(1);
        let gpu_pixel = &gpu_bgra[max_index * 4..max_index * 4 + 4];
        let cpu_pixel = &cpu_rgba[max_index * 4..max_index * 4 + 4];
        ColorError {
            mean: sum as f64 / channels as f64,
            max,
            over8_fraction: over8 as f64 / channels as f64,
            max_pixel: (
                (max_index % width_usize) as u32,
                (max_index / width_usize) as u32,
                [gpu_pixel[2], gpu_pixel[1], gpu_pixel[0]],
                [cpu_pixel[0], cpu_pixel[1], cpu_pixel[2]],
            ),
        }
    }

    /// 两帧 BGRA 之间「任一 RGB 通道差 > 24」的像素数（验证帧内容确实更新）。
    fn changed_pixels(previous: &[u8], current: &[u8]) -> usize {
        previous
            .as_chunks::<4>()
            .0
            .iter()
            .zip(current.as_chunks::<4>().0.iter())
            .filter(|(a, b)| {
                a[0].abs_diff(b[0]) > 24 || a[1].abs_diff(b[1]) > 24 || a[2].abs_diff(b[2]) > 24
            })
            .count()
    }

    /// 平均耗时（微秒）。
    fn average_us(values: &[u64]) -> f64 {
        if values.is_empty() {
            return 0.0;
        }
        let sum: u64 = values.iter().copied().sum();
        sum as f64 / values.len() as f64
    }

    /// **真机 GPU 互操作主测**：软件 MFT 编出已知画面的 H.264 → `MfVideoDecoder`
    /// `GpuShared` 模式解码（DXVA/D3D11）→ D3D12 按 LUID 同卡打开共享纹理/共享栅栏
    /// → 连续 8 帧（> 3 slot，覆盖 slot 复用 wait）读回并与 NV12 对照逐像素比对。
    #[test]
    fn gpu_shared_decode_d3d12_interop_real_gpu() {
        const WIDTH: u32 = 640;
        const HEIGHT: u32 = 360;
        const FRAMES: usize = 8;

        // a) 软件 H.264 编码器生成已知画面（每帧一个 4 字节长度前缀 + Annex B 访问单元）。
        let mut encoder = MfVideoEncoder::new_software(WIDTH, HEIGHT, 30, 4000)
            .expect("系统自带软件 H.264 编码器应可用");
        let mut packets: Vec<Vec<u8>> = Vec::new();
        for index in 0..FRAMES {
            let rgba = test_pattern(WIDTH, HEIGHT, index);
            let packet = encoder
                .encode_rgba(&rgba, index == 0)
                .expect("软件 H.264 编码失败");
            if packet.data.is_empty() {
                continue;
            }
            packets.push(packet.data);
        }
        assert!(
            packets.len() >= 6,
            "编码产帧不足（{} 帧），无法覆盖 3-slot 复用",
            packets.len()
        );
        println!(
            "编出 {} 个访问单元（{}x{}，共 {} 字节）",
            packets.len(),
            WIDTH,
            HEIGHT,
            packets.iter().map(Vec::len).sum::<usize>()
        );

        // b) 对照（NV12 回读）+ GpuShared 两个硬件解码器（同 MFT、同输入）。
        // CI 的 Windows runner 没有 GPU（只有 WARP/基础显示适配器，DXVA 建不起来
        // 返回 `DXGI_ERROR_UNSUPPORTED`）：与 capture 层的真机测试同口径，硬件不可用
        // 就跳过，不 panic。
        let mut reference = match MfVideoDecoder::new_with_codec_preference_and_output(
            WIDTH,
            HEIGHT,
            CodecKind::H264,
            H264HardwarePreference::RequireHardware,
            H264OutputMode::Nv12,
        ) {
            Ok(decoder) => decoder,
            Err(err) => {
                eprintln!("跳过 GPU 共享直出真机测试：本机没有可用的 DXVA 硬件解码器（{err}）");
                return;
            }
        };
        let mut gpu_decoder = MfVideoDecoder::new_with_codec_preference_and_output(
            WIDTH,
            HEIGHT,
            CodecKind::H264,
            H264HardwarePreference::RequireHardware,
            H264OutputMode::GpuShared,
        )
        .expect("DXVA 硬件解码器（GpuShared）应可用");
        assert_eq!(reference.path(), H264DecodePath::Dxva);
        assert_eq!(gpu_decoder.path(), H264DecodePath::Dxva);
        let luid = gpu_decoder
            .gpu_adapter_luid()
            .expect("DXVA 解码器必须给出适配器 LUID");
        assert_eq!(reference.gpu_adapter_luid(), Some(luid));
        let adapter_name = gpu_decoder.adapter_name().unwrap_or("?").to_owned();
        println!("解码适配器：{adapter_name}（LUID {luid:#x}）");

        // c) D3D12 侧按 LUID 选同一块卡。
        let mut harness = D3d12Harness::new(luid, WIDTH, HEIGHT);
        let mut references: VecDeque<DecodedH264Frame> = VecDeque::new();
        let mut gpu_frames = 0usize;
        let mut error_mean_sum = 0.0f64;
        let mut error_max = 0u32;
        let mut prev_gpu: Option<Vec<u8>> = None;
        let mut min_changed_pixels = usize::MAX;
        let mut slot_handles: [Option<isize>; SLOT_COUNT] = [None; SLOT_COUNT];
        let mut produce_fence_handle: Option<isize> = None;
        let mut release_fence_handle: Option<isize> = None;
        let mut gpu_path_us: Vec<u64> = Vec::new();
        let mut cpu_readback_color_us: Vec<u64> = Vec::new();
        let mut gpu_decode_wall_us: Vec<u64> = Vec::new();
        let mut cpu_decode_wall_us: Vec<u64> = Vec::new();

        for packet in &packets {
            let cpu_started = Instant::now();
            let cpu_frame = reference.decode(packet).expect("NV12 对照解码失败");
            let cpu_wall_us = u64::try_from(cpu_started.elapsed().as_micros()).unwrap_or(u64::MAX);
            if let Some(frame) = cpu_frame {
                references.push_back(frame);
            }

            let gpu_started = Instant::now();
            let gpu_frame = gpu_decoder.decode(packet).expect("GpuShared 解码失败");
            let gpu_wall_us = u64::try_from(gpu_started.elapsed().as_micros()).unwrap_or(u64::MAX);
            let Some(frame) = gpu_frame else {
                continue;
            };
            assert!(
                gpu_decoder.gpu_fallback_reason().is_none(),
                "GpuShared 路径不应降级：{:?}",
                gpu_decoder.gpu_fallback_reason()
            );
            let gpu = frame.gpu.expect("GpuShared 模式必须返回 GPU 共享帧");
            assert!(
                frame.nv12.is_none() && frame.rgba.is_empty(),
                "GPU 帧不应同时携带 CPU 像素"
            );
            assert_eq!((frame.width, frame.height), (WIDTH, HEIGHT));
            assert_eq!((gpu.width, gpu.height), (WIDTH, HEIGHT));

            // slot 环 / 栅栏值 / 句柄稳定性协议。
            assert_eq!(
                usize::from(gpu.slot),
                gpu_frames % SLOT_COUNT,
                "第 {gpu_frames} 帧 slot 应按 0,1,2 轮转"
            );
            assert_eq!(
                gpu.produce_value,
                gpu_frames as u64 + 1,
                "produce 值应逐帧 +1"
            );
            assert_eq!(
                gpu.release_value, gpu.produce_value,
                "release 值应等于本帧 produce 值"
            );
            match produce_fence_handle {
                Some(expected) => {
                    assert_eq!(gpu.produce_fence_handle, expected, "produce 栅栏句柄应固定")
                }
                None => produce_fence_handle = Some(gpu.produce_fence_handle),
            }
            match release_fence_handle {
                Some(expected) => {
                    assert_eq!(gpu.release_fence_handle, expected, "release 栅栏句柄应固定")
                }
                None => release_fence_handle = Some(gpu.release_fence_handle),
            }
            let slot_index = usize::from(gpu.slot);
            match slot_handles[slot_index] {
                Some(expected) => {
                    assert_eq!(gpu.texture_handle, expected, "同一 slot 的纹理句柄应复用")
                }
                None => slot_handles[slot_index] = Some(gpu.texture_handle),
            }
            assert_ne!(slot_handles[slot_index], None, "slot 纹理句柄必须已记录");

            // D3D12 消费：等 produce → 拷贝 → signal release → 读回 BGRA。
            let bgra = harness.read_frame(&gpu);

            // 与 NV12 对照帧的 CPU 转换逐像素比较（同一段码流 → 同一份 NV12）。
            let reference_frame = references.pop_front().unwrap_or_else(|| {
                panic!("第 {gpu_frames} 帧缺少对应的 NV12 参考帧（两解码器输出节拍不一致）")
            });
            assert_eq!(
                (reference_frame.width, reference_frame.height),
                (WIDTH, HEIGHT)
            );
            let nv12 = reference_frame.nv12.expect("NV12 对照帧应携带紧包 NV12");
            let rgba = nv12_to_rgba(&nv12.y, &nv12.uv, WIDTH, HEIGHT).expect("CPU NV12→RGBA 失败");
            let error = rgb_error_stats(&bgra, &rgba, WIDTH);
            let alpha_unexpected = bgra
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[3] != 255)
                .count();
            println!(
                "帧 {gpu_frames} slot={} produce={} 误差均值={:.3} 最大={} 差>8占比={:.3}% 最大差像素=({},{}) GPU={:?} CPU={:?} alpha≠255={alpha_unexpected}",
                gpu.slot,
                gpu.produce_value,
                error.mean,
                error.max,
                error.over8_fraction * 100.0,
                error.max_pixel.0,
                error.max_pixel.1,
                error.max_pixel.2,
                error.max_pixel.3,
            );
            // 容差：VideoProcessor 的色度上采样是滤波插值，CPU BT.709 转换是最近邻，
            // 在纯色条边界像素上会出现单点大差；全帧平均误差应 ≤3/255。
            assert!(
                error.mean <= 3.0,
                "第 {gpu_frames} 帧 GPU/CPU 平均颜色误差 {} 超容差（应 ≤3.0/255）",
                error.mean
            );
            error_mean_sum += error.mean;
            error_max = error_max.max(error.max);

            if let Some(previous) = &prev_gpu {
                let changed = changed_pixels(previous, &bgra);
                min_changed_pixels = min_changed_pixels.min(changed);
                assert!(
                    changed >= 2_000,
                    "第 {gpu_frames} 帧与上一帧相比只有 {changed} 个像素变化（应 ≥2000，白色方块 64×64）"
                );
            }
            prev_gpu = Some(bgra);

            // 耗时对照（同一解码循环）：GPU 路径 CPU 侧耗时 vs 原回读+转换。
            let timings = reference.last_phase_timings();
            let gpu_us = gpu_decoder.last_gpu_us();
            let nv12_us = timings.readback_us.saturating_add(timings.color_us);
            println!(
                "帧 {gpu_frames} 耗时: gpu_path={gpu_us}us（decode 壁钟 {gpu_wall_us}us） vs NV12 回读+转换={nv12_us}us（decode 壁钟 {cpu_wall_us}us）"
            );
            if gpu_frames > 0 {
                // 跳过首帧：GPU 路径首帧含共享纹理/栅栏/VideoProcessor 惰性初始化。
                gpu_path_us.push(gpu_us);
                cpu_readback_color_us.push(nv12_us);
                gpu_decode_wall_us.push(gpu_wall_us);
                cpu_decode_wall_us.push(cpu_wall_us);
            }
            gpu_frames += 1;
        }

        assert!(
            references.is_empty(),
            "NV12 对照帧应全部配对消费（剩余 {} 帧）",
            references.len()
        );
        assert!(
            gpu_frames >= 6,
            "至少需要 6 帧才能覆盖 3-slot 复用（实际 {gpu_frames} 帧）"
        );
        assert!(
            gpu_decoder.hardware_buffers_seen(),
            "GpuShared 路径必须真的走 DXVA 硬件输出（IMFDXGIBuffer）"
        );
        assert!(gpu_decoder.gpu_fallback_reason().is_none());
        assert!(
            gpu_decoder.last_gpu_us() > 0,
            "GPU 路径耗时应被统计（last_gpu_us > 0）"
        );
        // 三个 slot 的纹理句柄必须互不相同。
        let distinct: std::collections::HashSet<isize> =
            slot_handles.iter().flatten().copied().collect();
        assert_eq!(
            distinct.len(),
            SLOT_COUNT,
            "三个 slot 应各有一张独立共享纹理"
        );

        println!(
            "\n=== GPU 共享直出真机结果 ===\n适配器：{adapter_name}（LUID {luid:#x}）\n成功帧数：{gpu_frames}（slot 复用 {} 次）\n颜色误差：均值 {:.3}/255，最大 {error_max}/255\n帧间最小变化像素数：{min_changed_pixels}\nGPU 路径 CPU 耗时（跳过首帧）：平均 {:.1} us（壁钟平均 {:.1} us）\nNV12 回读+转换耗时：平均 {:.1} us（decode 壁钟平均 {:.1} us）",
            gpu_frames.saturating_sub(SLOT_COUNT),
            error_mean_sum / gpu_frames as f64,
            average_us(&gpu_path_us),
            average_us(&gpu_decode_wall_us),
            average_us(&cpu_readback_color_us),
            average_us(&cpu_decode_wall_us),
        );
    }
}
