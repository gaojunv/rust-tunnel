//! 零拷贝直出上屏的**客户端侧收件箱与帧生命周期**（W4-1 第二阶段）。
//!
//! # 数据通路
//!
//! ```text
//! MfVideoDecoder(GpuShared) ──GpuSharedFrame──▶ MfDecoderAdapter（win_video）
//!      │ push(InboxFrame)                            │ 返回零拷贝占位帧（rgba 空 / nv12 None）
//!      ▼                                             ▼
//!   收件箱（本模块） ──pop──▶ GuiFrameSink::on_frame ──▶ FrameState.gpu ──upload()──▶ FramePaint::Gpu
//!      │ pop + 立即 release（on_frame_stale / 重置）        │
//!      ▼                                                   ▼
//!   release_gpu / release_present（raw D3D12 queue Signal）  ZeroCopyCallback（wgpu DX12 导入 + 着色器采样）
//! ```
//!
//! # 为什么需要收件箱
//!
//! `crates/remote` 的 `DecodedVideoFrame` 是跨平台的数据面类型，不能携带平台相关的 GPU 句柄。
//! 解码适配器（[`super::win_video::MfDecoderAdapter`]）在 `GpuShared` 模式解出 GPU 共享帧后，
//! 把 [`GpuFrameInfo`] 压进本模块的进程级 FIFO 收件箱，同时向上返回 `rgba` 为空、`nv12` 为
//! `None` 的**零拷贝占位帧**（`is_surface_frame() == true`）。控制器照常把它交给
//! `FrameSink::on_frame`（正常呈现）或 `FrameSink::on_frame_stale`（被呈现节流跳过、不呈现）：
//!
//! - `on_frame`：按 FIFO 从收件箱取出对应帧，包成 [`GpuPresentFrame`] 放进 `FrameState.gpu`；
//! - `on_frame_stale`：取出后**立即**补发 release 信号（像素不上屏）；
//! - 会话复位 / 解码器重置：清空收件箱（逐帧补发 release）、清掉消费端按句柄缓存的对象。
//!
//! # 释放协议（防解码器 slot 卡死）
//!
//! 解码器有 3 个 slot 的共享纹理环：复用同一 slot 前会在 D3D11 上排队 GPU 侧
//! `Wait(release_fence, 上一帧 release_value)`。所以**每一帧**最终都必须
//! `Signal(release_fence, release_value)`（丢弃、被新帧替换、被节流跳过、会话复位都不例外）。
//! [`GpuPresentFrame`] 用 `released` 原子位保证「释放权」只被取走一次（重复释放是 no-op）。
//!
//! 被实际画过的帧（[`GpuPresentFrame::mark_drawn`]）在补发 release 前，还要先在 raw D3D12 队列
//! 上把导入纹理从读状态转回 `COMMON`（D3D11 写入的共享纹理在 D3D12 侧必须以 `COMMON` 交还；
//! 协议与 win-video 第一阶段测试一致）。这一步由 Windows 消费端（[`imp`]）完成。
//!
//! # 失败回退
//!
//! 只有「环境变量未禁用 + 启动时登记了 wgpu DX12 上屏适配器的 LUID + 运行期未失败」三者同时
//! 成立，[`present_enabled`] 才为真——解码适配器据此决定是否请求 `H264OutputMode::GpuShared`。
//! 渲染回调里任何导入失败都会调用 [`report_present_failure`] 单向锁存（只打一条 warn），解码器
//! 下一次 `decode` 时把按 `GpuShared` 建的解码器重建为 `Nv12`，本会话后续走紧包 NV12 路径。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use egui_wgpu::wgpu;

/// 真机 GPU 集成测试（Windows + D3D12；`#[cfg(test)]` 才编译）。
#[cfg(all(test, windows))]
#[path = "zero_copy_gpu_test.rs"]
mod gpu_test;

#[cfg(windows)]
#[path = "zero_copy_dx12.rs"]
mod imp;
/// 非 Windows 平台：零拷贝直出不可用（没有 D3D11/D3D12 共享纹理），所有接口退化为空操作/失败。
#[cfg(not(windows))]
mod imp {
    use super::{wgpu, GpuFrameInfo, GpuPresentFrame};

    /// 非 Windows 没有共享句柄可打开：忽略释放请求。
    pub(super) fn release_info(_info: &GpuFrameInfo, _barrier: bool) {}

    /// 没有按句柄缓存的对象可清。
    pub(super) fn invalidate_decoder_cache(_decoder: u64) {}

    /// 非 Windows 不安装消费端。
    pub(super) fn install(_device: &wgpu::Device) -> bool {
        false
    }

    /// 非 Windows 不支持导入共享纹理。
    pub(super) fn import_texture(
        _device: &wgpu::Device,
        _frame: &GpuPresentFrame,
        _usage: wgpu::TextureUsages,
    ) -> Result<wgpu::Texture, String> {
        Err("零拷贝直出上屏仅支持 Windows DX12".to_owned())
    }

    /// 非 Windows 拿不到 DX12 适配器 LUID。
    pub(super) fn adapter_luid(_adapter: &wgpu::Adapter) -> Option<u64> {
        None
    }
}

/// 收件箱容量上限：超过时丢弃最旧的一帧并立刻补发 release 信号。
///
/// 正常情况下解码线程每压入一帧，控制器随即同步调用 `on_frame` / `on_frame_stale` 把它取走，
/// 收件箱长度始终 ≤1；上限只是防御（任何意外堆积都不该无限增长或占死 3 个 slot）。
const INBOX_CAPACITY: usize = 8;

/// 环境变量：`RUST_TUNNEL_ZERO_COPY_PRESENT=0|off|false|no` 禁用零拷贝直出（默认启用）。
const ENV_SWITCH: &str = "RUST_TUNNEL_ZERO_COPY_PRESENT";

/// 解码器 GPU 共享帧的元数据（与 `win-video` 的 `GpuSharedFrame` 字段一一对应）。
///
/// 这里刻意不直接引用 `rust-tunnel-win-video` 的类型：本模块要三平台编译（单测也跑），
/// 而 win-video 只在 Windows 上存在；解码适配器在压入收件箱时逐字段转换。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuFrameInfo {
    /// 可见宽度（像素）。
    pub width: u32,
    /// 可见高度（像素）。
    pub height: u32,
    /// NT 共享句柄：`ID3D11Texture2D`（`DXGI_FORMAT_B8G8R8A8_UNORM`）。
    pub texture_handle: isize,
    /// NT 共享句柄：产帧完成栅栏（`ID3D11Fence`）。
    pub produce_fence_handle: isize,
    /// 本帧产帧完成值：消费方必须 `Wait(produce_fence, produce_value)` 后才能采样纹理。
    pub produce_value: u64,
    /// NT 共享句柄：消费释放栅栏（`ID3D11Fence`）。
    pub release_fence_handle: isize,
    /// 本帧释放值：消费方用完（或丢弃）后必须 `Signal(release_fence, release_value)`。
    pub release_value: u64,
    /// 本帧占用的 slot 序号（`0..3`）。
    pub slot: u16,
    /// 产出本帧的解码适配器编号：多会话并流时按它隔离消费端缓存（重建/销毁只清自己的）。
    pub decoder: u64,
}

impl GpuFrameInfo {
    /// 尺寸与三个句柄是否自洽（零尺寸/空句柄的帧无法导入，直接视为非法）。
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.texture_handle != 0
            && self.produce_fence_handle != 0
            && self.release_fence_handle != 0
    }
}

/// 收件箱里的一个条目：GPU 帧描述 + 产出它的解码器标识 + 适配器 LUID。
#[derive(Debug, Clone, Copy)]
pub struct InboxFrame {
    /// GPU 帧描述（句柄 / 栅栏值 / 尺寸）。
    pub gpu: GpuFrameInfo,
    /// 产出该帧的解码适配器实例编号（[`next_decoder_id`]）；解码器重置/销毁时按它清理遗留帧。
    pub decoder: u64,
    /// 解码器 DXVA 设备的适配器 LUID（`HighPart<<32 | LowPart`）；与 wgpu 上屏适配器比对。
    pub adapter_luid: Option<u64>,
}

/// 已从收件箱取出、交给 UI 呈现的 GPU 帧（`Arc` 在 UI / 渲染线程之间共享）。
///
/// 生命周期三态：
/// 1. `FrameState.gpu` 里等待 `upload()` 取走（未画过）；
/// 2. `FramePaint::Gpu` / `ZeroCopyResources.current` 里作为「当前呈现帧」被反复重绘；
/// 3. 被新帧替换 / 会话复位后释放（[`release_present`]）。
pub struct GpuPresentFrame {
    /// GPU 帧描述。
    info: GpuFrameInfo,
    /// 产出本帧的解码器编号（多会话隔离；与 `info.decoder` 相同，单独存一份便于直读）。
    decoder: u64,
    /// 解码器适配器 LUID。
    adapter_luid: Option<u64>,
    /// 进程内唯一编号（渲染回调据此判断「还是同一帧」）。
    generation: u64,
    /// 是否真的被渲染回调画过（画过才需要在释放前把纹理状态转回 `COMMON`）。
    drawn: AtomicBool,
    /// 是否已取走释放权（保证每帧只补发一次 release 信号）。
    released: AtomicBool,
}

impl std::fmt::Debug for GpuPresentFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuPresentFrame")
            .field("generation", &self.generation)
            .field("info", &self.info)
            .field("drawn", &self.drawn.load(Ordering::Relaxed))
            .field("released", &self.released.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl GpuPresentFrame {
    /// 用收件箱条目构造一个呈现帧（分配进程内唯一的 `generation`）。
    #[must_use]
    pub fn new(entry: InboxFrame) -> Self {
        static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
        Self {
            info: entry.gpu,
            decoder: entry.decoder,
            adapter_luid: entry.adapter_luid,
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            drawn: AtomicBool::new(false),
            released: AtomicBool::new(false),
        }
    }

    /// GPU 帧描述（句柄 / 栅栏值 / 尺寸）。
    #[must_use]
    pub fn info(&self) -> GpuFrameInfo {
        self.info
    }

    /// 可见宽度（像素）。
    #[must_use]
    pub fn width(&self) -> u32 {
        self.info.width
    }

    /// 可见高度（像素）。
    #[must_use]
    pub fn height(&self) -> u32 {
        self.info.height
    }

    /// 产出本帧的解码器编号（多会话隔离：消费端缓存按它分区）。
    #[must_use]
    pub fn decoder(&self) -> u64 {
        self.decoder
    }

    /// 解码器 DXVA 设备的适配器 LUID。
    #[must_use]
    pub fn adapter_luid(&self) -> Option<u64> {
        self.adapter_luid
    }

    /// 进程内唯一编号（同一帧重复重绘时不变）。
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// 标记「本帧已被渲染回调实际画过」（释放前需要把纹理状态转回 `COMMON`）。
    pub fn mark_drawn(&self) {
        self.drawn.store(true, Ordering::Release);
    }

    /// 本帧是否被渲染回调画过。
    #[must_use]
    pub fn is_drawn(&self) -> bool {
        self.drawn.load(Ordering::Acquire)
    }

    /// 本帧是否已经释放（release 信号已补发 / 已排入队列）。
    #[must_use]
    pub fn is_released(&self) -> bool {
        self.released.load(Ordering::Acquire)
    }

    /// 原子地取走「释放权」：只有第一次返回 `true`（之后的重复释放是 no-op）。
    #[must_use]
    pub fn claim_release(&self) -> bool {
        !self.released.swap(true, Ordering::AcqRel)
    }
}

/// 收件箱内部状态（队列 + 计数）。
struct InboxState {
    /// FIFO 队列。
    queue: VecDeque<InboxFrame>,
    /// 累计压入帧数。
    pushed: u64,
    /// 累计被取走帧数（含被丢弃释放的）。
    taken: u64,
    /// 因超过 [`INBOX_CAPACITY`] 被丢弃并立即释放的最旧帧数。
    overflow_dropped: u64,
}

impl InboxState {
    /// 空收件箱。
    const fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            pushed: 0,
            taken: 0,
            overflow_dropped: 0,
        }
    }

    /// 压入一帧；超过容量时丢弃最旧一帧并把它返回给调用方补发 release。
    fn push(&mut self, entry: InboxFrame) -> Option<InboxFrame> {
        self.pushed = self.pushed.saturating_add(1);
        self.queue.push_back(entry);
        if self.queue.len() > INBOX_CAPACITY {
            self.overflow_dropped = self.overflow_dropped.saturating_add(1);
            self.queue.pop_front()
        } else {
            None
        }
    }

    /// 取走最旧一帧（FIFO）。
    fn pop(&mut self) -> Option<InboxFrame> {
        let entry = self.queue.pop_front();
        if entry.is_some() {
            self.taken = self.taken.saturating_add(1);
        }
        entry
    }

    /// 取走**指定解码器**最早的一帧（多会话并流：每个 FrameSink 只认领自己那条会话的帧）。
    fn pop_for_decoder(&mut self, decoder: u64) -> Option<InboxFrame> {
        let index = self
            .queue
            .iter()
            .position(|entry| entry.decoder == decoder)?;
        let entry = self.queue.remove(index);
        self.taken = self.taken.saturating_add(1);
        entry
    }

    /// 取出全部帧（清空）。
    #[cfg(test)]
    fn clear(&mut self) -> Vec<InboxFrame> {
        let drained: Vec<InboxFrame> = self.queue.drain(..).collect();
        self.taken = self.taken.saturating_add(drained.len() as u64);
        drained
    }

    /// 取出指定解码器的全部遗留帧（按原顺序）。
    fn remove_decoder(&mut self, decoder: u64) -> Vec<InboxFrame> {
        let mut kept = VecDeque::with_capacity(self.queue.len());
        let mut removed = Vec::new();
        while let Some(entry) = self.queue.pop_front() {
            if entry.decoder == decoder {
                removed.push(entry);
            } else {
                kept.push_back(entry);
            }
        }
        self.queue = kept;
        self.taken = self.taken.saturating_add(removed.len() as u64);
        removed
    }
}

/// 进程级收件箱（解码线程写、引擎回调线程读）。
static INBOX: Mutex<InboxState> = Mutex::new(InboxState::new());

/// 加锁收件箱（锁中毒时取回内部状态，不 panic）。
fn inbox() -> MutexGuard<'static, InboxState> {
    INBOX.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 分配一个新的解码适配器实例编号（进程内单调递增，从 1 开始）。
#[must_use]
pub fn next_decoder_id() -> u64 {
    static NEXT_DECODER: AtomicU64 = AtomicU64::new(1);
    NEXT_DECODER.fetch_add(1, Ordering::Relaxed)
}

/// 把解码器产出的一帧压进收件箱（FIFO）。超过容量时丢弃最旧一帧并立即补发它的 release 信号。
pub fn push(entry: InboxFrame) {
    let overflow = inbox().push(entry);
    if let Some(old) = overflow {
        release_gpu(&old.gpu);
    }
}

/// 从收件箱取走**指定解码器**最早的一帧（多会话并流用；`decoder == 0` 时退回全局 FIFO）。
#[must_use]
pub fn pop_for_decoder(decoder: u64) -> Option<InboxFrame> {
    if decoder == 0 {
        inbox().pop()
    } else {
        inbox().pop_for_decoder(decoder)
    }
}

/// 把指定解码器遗留在收件箱里的帧全部取出并补发 release（解码器重置 / 销毁前调用）。
pub fn release_inbox_for_decoder(decoder: u64) {
    let removed = inbox().remove_decoder(decoder);
    for entry in removed {
        release_gpu(&entry.gpu);
    }
}

/// 对一帧**从未画过**的 GPU 帧（收件箱残留 / 被 stale 跳过 / 被新帧替换）补发 release 信号。
///
/// 不涉及纹理状态回退（从未被 wgpu 转到读状态，物理上仍是 `COMMON`）。
pub fn release_gpu(info: &GpuFrameInfo) {
    imp::release_info(info, false);
}

/// 释放一个 [`GpuPresentFrame`]：每帧只生效一次；被画过的帧先把纹理转回 `COMMON` 再补发 release。
pub fn release_present(frame: &GpuPresentFrame) {
    if !frame.claim_release() {
        return;
    }
    imp::release_info(&frame.info, frame.is_drawn());
}

/// 清掉指定解码器在消费端缓存的已打开纹理/栅栏（解码器重建、句柄数值可能被复用前调用）。
///
/// 多会话并流时**只清自己**：其它会话的帧还在用各自的缓存条目（尤其 `release_info` 要靠
/// 缓存里的纹理做 COMMON 屏障回退，清掉会漏屏障）。
pub fn invalidate_consumer_cache_for(decoder: u64) {
    imp::invalidate_decoder_cache(decoder);
}

/// 把渲染回调拿到的 wgpu 设备登记为 D3D12 消费端（幂等；首次 `prepare` 调用）。
///
/// 返回 `false` 表示 wgpu 设备不是 DX12 后端或 D3D12 对象创建失败（调用方应回退 CPU 路径）。
#[must_use]
pub fn install_consumer(device: &wgpu::Device) -> bool {
    imp::install(device)
}

/// 把收件箱里的 GPU 帧导入成可采样的 `wgpu::Texture`（`Bgra8Unorm`）。
///
/// 内部先 `Wait(produce_fence, produce_value)`，保证后续采样/拷贝命令排在解码器写完纹理之后。
///
/// # Errors
/// 消费端未安装、LUID 不匹配、帧元数据非法、`OpenSharedHandle` 或队列 `Wait` 失败时返回原因。
pub fn import_texture(
    device: &wgpu::Device,
    frame: &GpuPresentFrame,
    usage: wgpu::TextureUsages,
) -> Result<wgpu::Texture, String> {
    if !frame.info.is_valid() {
        return Err(format!(
            "GPU 帧元数据非法（{}x{} 纹理句柄 {:#x} 栅栏 {:#x}/{}）",
            frame.info.width,
            frame.info.height,
            frame.info.texture_handle,
            frame.info.produce_fence_handle,
            frame.info.produce_value
        ));
    }
    imp::import_texture(device, frame, usage)
}

/// 读取一个 wgpu 适配器在 DX12 后端下的真实适配器 LUID（非 DX12 / 非 Windows 返回 `None`）。
///
/// 启动时对 eframe 选中的上屏适配器调用一次并登记到 [`set_present_adapter_luid`]。
#[must_use]
pub fn adapter_luid(adapter: &wgpu::Adapter) -> Option<u64> {
    imp::adapter_luid(adapter)
}

/// 已登记的 wgpu 上屏适配器 LUID（未登记或非 DX12 为 `None`）。
#[must_use]
pub fn present_adapter_luid() -> Option<u64> {
    PRESENT_LUID.get().copied().flatten()
}

/// 登记 wgpu 上屏适配器的 LUID（启动时调用一次；重复调用忽略）。
///
/// `eframe` 在 `CreationContext::wgpu_render_state` 里给出选中的适配器；`Glow` 渲染器下没有
/// wgpu render state，登记 `None`，零拷贝直出整体关闭（解码器继续请求紧包 NV12）。
pub fn set_present_adapter_luid(luid: Option<u64>) {
    let _ = PRESENT_LUID.set(luid);
}

/// 启动登记的 wgpu 上屏适配器 LUID（进程内只写一次）。
static PRESENT_LUID: OnceLock<Option<u64>> = OnceLock::new();

/// 运行期零拷贝上屏失败锁存（单向）：置位后 [`present_enabled`] 恒为 `false`，解码器退回 CPU NV12。
static PRESENT_FAILED: AtomicBool = AtomicBool::new(false);

/// 记录一次零拷贝上屏失败（单向锁存；只在第一次打 warn），让解码器下一次 `decode` 退回 NV12。
pub fn report_present_failure(reason: &str) {
    if !PRESENT_FAILED.swap(true, Ordering::AcqRel) {
        tracing::warn!("零拷贝直出上屏不可用，回退 CPU NV12 路径：{reason}");
    }
}

/// 零拷贝上屏是否已失败锁存（诊断用）。
#[must_use]
pub fn present_failed() -> bool {
    PRESENT_FAILED.load(Ordering::Acquire)
}

/// 纯逻辑：给定「环境变量开关 / 已登记 LUID / 失败锁存」三个条件，零拷贝上屏是否可用。
///
/// 解码适配器据此决定是否请求 `GpuShared` 输出模式；三者任一不满足都走 CPU 紧包 NV12。
#[must_use]
pub fn present_enabled_for(env_enabled: bool, adapter_luid: Option<u64>, failed: bool) -> bool {
    env_enabled && adapter_luid.is_some() && !failed
}

/// 零拷贝上屏此刻是否可用（环境变量启用 + 已登记同卡 wgpu DX12 适配器 + 未失败锁存）。
#[must_use]
pub fn present_enabled() -> bool {
    present_enabled_for(
        env_zero_copy_enabled(),
        present_adapter_luid(),
        present_failed(),
    )
}

/// 环境变量 `RUST_TUNNEL_ZERO_COPY_PRESENT` 是否未禁用零拷贝（默认启用；进程内缓存一次）。
#[must_use]
pub fn env_zero_copy_enabled() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let Some(raw) = std::env::var_os(ENV_SWITCH) else {
            return true;
        };
        parse_switch_enabled(&raw.to_string_lossy())
    })
}

/// 纯逻辑：解析 `RUST_TUNNEL_ZERO_COPY_PRESENT` 的取值（`0`/`off`/`false`/`no` 视为禁用）。
#[must_use]
pub fn parse_switch_enabled(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    !matches!(value.as_str(), "0" | "off" | "false" | "no")
}

#[cfg(test)]
mod tests {
    //! 只覆盖纯逻辑（收件箱 FIFO / 溢出 / 清理、占位帧判定、释放权一次性、开关与可用性判定）；
    //! 真机 GPU 导入测试在末尾（需要 Windows + D3D12 硬件）。

    use super::*;

    fn info(value: u64, slot: u16) -> GpuFrameInfo {
        GpuFrameInfo {
            width: 640,
            height: 360,
            texture_handle: 0x1000 + isize::try_from(slot).unwrap_or(0),
            produce_fence_handle: 0x2000,
            produce_value: value,
            release_fence_handle: 0x3000,
            release_value: value,
            slot,
            decoder: 0,
        }
    }

    fn entry(decoder: u64, value: u64, slot: u16) -> InboxFrame {
        let mut gpu = info(value, slot);
        gpu.decoder = decoder;
        InboxFrame {
            gpu,
            decoder,
            adapter_luid: Some(0x1234),
        }
    }

    /// 单元测试一律用**局部** `InboxState`（不碰进程级 `INBOX`）：同进程并行跑的其他测试会
    /// 走 `RemoteView::reset_session` → `zero_copy::reset_session` 清空全局收件箱。
    #[test]
    fn inbox_is_fifo_and_counts_taken() {
        let mut state = InboxState::new();
        for value in 1..=3 {
            assert!(state
                .push(entry(7, value, u16::try_from(value - 1).unwrap_or(0)))
                .is_none());
        }
        assert_eq!(state.queue.len(), 3);
        let first = state.pop().expect("第一帧");
        let second = state.pop().expect("第二帧");
        let third = state.pop().expect("第三帧");
        assert_eq!(
            (
                first.gpu.produce_value,
                second.gpu.produce_value,
                third.gpu.produce_value
            ),
            (1, 2, 3),
            "收件箱必须按 FIFO 顺序出队"
        );
        assert!(state.pop().is_none(), "取空后应返回 None");
        assert_eq!(state.pushed, 3);
        assert_eq!(state.taken, 3);
        assert_eq!(state.overflow_dropped, 0);
    }

    #[test]
    fn inbox_overflow_drops_oldest_and_keeps_latest() {
        let mut state = InboxState::new();
        let total = u64::try_from(INBOX_CAPACITY).unwrap_or(8) + 3;
        assert!(state.push(entry(1, 1, 0)).is_none());
        // 前 3 帧入队时未超限；第 4 帧起每帧挤掉最旧一帧。
        let mut dropped = Vec::new();
        for value in 2..=total {
            let slot = u16::try_from((value - 1) % 3).unwrap_or(0);
            if let Some(old) = state.push(entry(1, value, slot)) {
                dropped.push(old.gpu.produce_value);
            }
        }
        assert_eq!(dropped, vec![1, 2, 3], "被挤掉的是最旧的 1..=3");
        assert_eq!(state.queue.len(), INBOX_CAPACITY, "超过容量应保持上限");
        assert_eq!(state.overflow_dropped, 3);
        let first = state.pop().expect("应还有帧");
        assert_eq!(first.gpu.produce_value, 4, "队首应是最旧的未丢弃帧");
        let mut last = first;
        while let Some(next) = state.pop() {
            last = next;
        }
        assert_eq!(last.gpu.produce_value, total, "最新一帧必须保留");
    }

    #[test]
    fn release_inbox_for_decoder_only_removes_that_decoder() {
        let mut state = InboxState::new();
        assert!(state.push(entry(1, 1, 0)).is_none());
        assert!(state.push(entry(2, 2, 1)).is_none());
        assert!(state.push(entry(1, 3, 2)).is_none());
        assert!(state.push(entry(2, 4, 0)).is_none());
        let removed: Vec<u64> = state
            .remove_decoder(1)
            .into_iter()
            .map(|e| e.gpu.produce_value)
            .collect();
        assert_eq!(removed, vec![1, 3], "只取出解码器 1 的遗留帧（保持原顺序）");
        let remaining: Vec<u64> = std::iter::from_fn(|| state.pop())
            .map(|e| e.gpu.produce_value)
            .collect();
        assert_eq!(remaining, vec![2, 4], "解码器 2 的帧必须原样保留");
        assert!(state.pop().is_none());
    }

    #[test]
    fn pop_for_decoder_only_takes_that_decoders_frame() {
        let mut state = InboxState::new();
        assert!(state.push(entry(1, 1, 0)).is_none());
        assert!(state.push(entry(2, 2, 1)).is_none());
        assert!(state.push(entry(1, 3, 2)).is_none());
        assert!(state.push(entry(2, 4, 0)).is_none());
        // 解码器 2 先取：只拿自己的最旧一帧（值 2），不动解码器 1 的队首。
        let b1 = state.pop_for_decoder(2).expect("解码器 2 的帧");
        assert_eq!(b1.gpu.produce_value, 2);
        let a1 = state.pop_for_decoder(1).expect("解码器 1 的帧");
        assert_eq!(a1.gpu.produce_value, 1);
        assert_eq!(
            state.pop_for_decoder(1).map(|e| e.gpu.produce_value),
            Some(3),
            "同一解码器内保持 FIFO"
        );
        assert_eq!(
            state.pop_for_decoder(2).map(|e| e.gpu.produce_value),
            Some(4)
        );
        assert!(state.pop_for_decoder(1).is_none());
        assert!(state.queue.is_empty());
    }

    #[test]
    fn clear_inbox_drains_everything() {
        let mut state = InboxState::new();
        for value in 1..=5 {
            assert!(state.push(entry(3, value, 0)).is_none());
        }
        let drained = state.clear();
        assert_eq!(
            drained.len(),
            5,
            "清空应返回全部遗留帧（供逐帧补发 release）"
        );
        assert!(state.queue.is_empty(), "清空后收件箱必须为空");
        assert!(state.pop().is_none());
        assert_eq!(state.taken, 5);
    }

    #[test]
    fn present_frame_release_claim_is_one_shot() {
        let frame = GpuPresentFrame::new(entry(9, 5, 1));
        assert!(!frame.is_drawn());
        assert!(!frame.is_released());
        frame.mark_drawn();
        assert!(frame.is_drawn());
        assert!(frame.claim_release(), "第一次取释放权应成功");
        assert!(frame.is_released());
        assert!(!frame.claim_release(), "第二次取释放权必须是 no-op");
        assert_eq!(frame.info().produce_value, 5);
        assert_eq!((frame.width(), frame.height()), (640, 360));
        assert_eq!(frame.adapter_luid(), Some(0x1234));
    }

    #[test]
    fn present_frame_generations_are_unique() {
        let a = GpuPresentFrame::new(entry(1, 1, 0));
        let b = GpuPresentFrame::new(entry(1, 2, 1));
        assert_ne!(a.generation(), b.generation(), "每帧 generation 必须唯一");
        assert_ne!(a.generation(), 0);
    }

    #[test]
    fn frame_info_validation_rejects_zero_dims_and_null_handles() {
        assert!(info(1, 0).is_valid());
        let mut zero_w = info(1, 0);
        zero_w.width = 0;
        assert!(!zero_w.is_valid());
        let mut zero_h = info(1, 0);
        zero_h.height = 0;
        assert!(!zero_h.is_valid());
        for mutate in [
            (|f: &mut GpuFrameInfo| f.texture_handle = 0) as fn(&mut GpuFrameInfo),
            |f: &mut GpuFrameInfo| f.produce_fence_handle = 0,
            |f: &mut GpuFrameInfo| f.release_fence_handle = 0,
        ] {
            let mut bad = info(1, 0);
            mutate(&mut bad);
            assert!(!bad.is_valid(), "空句柄必须判非法：{bad:?}");
        }
    }

    /// 零拷贝占位帧判定与 `remote::DecodedFrame::is_surface_frame` 同口径：
    /// `rgba` 为空且 `nv12` 为 `None`；带 NV12 或 RGBA 的帧都不是占位帧。
    #[test]
    fn placeholder_frame_is_empty_rgba_and_no_nv12() {
        let placeholder = rust_tunnel_remote::DecodedVideoFrame {
            width: 640,
            height: 360,
            rgba: Vec::new(),
            nv12: None,
            surface_id: 0,
        };
        assert!(placeholder.rgba.is_empty() && placeholder.nv12.is_none());
        let cpu_fallback = rust_tunnel_remote::DecodedVideoFrame {
            width: 640,
            height: 360,
            rgba: Vec::new(),
            nv12: Some(rust_tunnel_remote::DecodedNv12 {
                y: vec![0; 16],
                uv: vec![0; 8],
            }),
            surface_id: 0,
        };
        assert!(
            !(cpu_fallback.rgba.is_empty() && cpu_fallback.nv12.is_none()),
            "CPU 回退帧带 nv12，不是占位帧"
        );
    }

    #[test]
    fn env_switch_parsing_defaults_enabled_and_accepts_disable_words() {
        for disabled in ["0", "off", "OFF", " false ", "No", "no"] {
            assert!(!parse_switch_enabled(disabled), "{disabled:?} 应禁用零拷贝");
        }
        for enabled in ["1", "on", "true", "yes", "", "anything"] {
            assert!(
                parse_switch_enabled(enabled),
                "{enabled:?} 应保持启用零拷贝"
            );
        }
    }

    /// 收件箱按 FIFO 保序地交出 3-slot 环的帧：`produce_value == release_value` 且逐帧 +1、
    /// slot 按 `0,1,2,0,…` 轮转——释放侧按出队顺序补发 release 值即可单调推进（不漏帧）。
    #[test]
    fn inbox_preserves_slot_rotation_and_fence_values() {
        let mut state = InboxState::new();
        for value in 1..=8u64 {
            let slot = u16::try_from((value - 1) % 3).unwrap_or(0);
            assert!(state.push(entry(1, value, slot)).is_none());
        }
        let mut released_values = Vec::new();
        let mut popped_slots = Vec::new();
        while let Some(next) = state.pop() {
            assert_eq!(
                next.gpu.release_value, next.gpu.produce_value,
                "同一帧的 release_value 必须等于 produce_value"
            );
            released_values.push(next.gpu.release_value);
            popped_slots.push(next.gpu.slot);
        }
        assert_eq!(
            released_values,
            vec![1, 2, 3, 4, 5, 6, 7, 8],
            "release 值单调递增"
        );
        assert_eq!(
            popped_slots,
            vec![0, 1, 2, 0, 1, 2, 0, 1],
            "slot 按 3 环轮转出队"
        );
    }

    #[test]
    fn present_enabled_requires_env_luid_and_no_failure() {
        assert!(present_enabled_for(true, Some(0xabc), false));
        assert!(
            !present_enabled_for(false, Some(0xabc), false),
            "环境变量禁用"
        );
        assert!(
            !present_enabled_for(true, None, false),
            "没有 wgpu DX12 LUID"
        );
        assert!(
            !present_enabled_for(true, Some(0xabc), true),
            "运行期失败锁存"
        );
    }
}
