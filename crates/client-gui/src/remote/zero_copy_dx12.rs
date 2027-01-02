//! 零拷贝直出的 Windows DX12 消费端（[`super`] 的 `imp` 模块实现）。
//!
//! # 做什么
//!
//! - **安装**（首次 `ZeroCopyCallback::prepare`）：从 `wgpu::Device::as_hal::<Dx12>` 取 raw
//!   `ID3D12Device` / `ID3D12CommandQueue`（wgpu 的提交队列就是 `raw_queue()` 返回的
//!   `present_queue`，与 `wgpu::Queue::submit` 是同一个对象）。
//! - **导入**：`ID3D12Device::OpenSharedHandle` 打开解码器导出的 NT 共享纹理句柄
//!   （`ID3D12Resource`，`B8G8R8A8_UNORM`）与共享栅栏句柄（`ID3D12Fence`），在 raw 队列上
//!   `Wait(produce_fence, produce_value)` 后把资源包成 `wgpu::hal::dx12::Texture`，再
//!   `Device::create_texture_from_hal::<Dx12>` 变成 `wgpu::Texture`（`Bgra8Unorm`）。
//! - **同步 / 释放**：[`release_info`] 在 raw 队列上 `Signal(release_fence, release_value)`；
//!   被画过的帧（`barrier = true`）先在自有命令列表里录一条 `读状态 → COMMON` 的屏障再
//!   `ExecuteCommandLists`，保证解码器（D3D11）复写该 slot 前纹理已交还 `COMMON`（与 win-video
//!   第一阶段互操作测试同一协议）。wgpu 首次采样导入纹理时自己会录 `COMMON → 读状态`
//!   （`create_texture_from_hal` 把 tracker 状态标成 `UNINITIALIZED`，hal 把它映射成 `COMMON`）。
//!
//! 句柄由解码器持有并关闭（解码器 Drop/重建），这里**只打开不关闭**；按句柄值缓存已打开的
//! COM 对象，解码器重建/销毁时用 [`invalidate_decoder_cache`] 只清该解码器的条目（句柄数值
//! 可能被系统复用）；多会话并流时其它会话的缓存（含状态回退所需的纹理）必须保留。

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::{Mutex, MutexGuard, PoisonError};

use egui_wgpu::wgpu;
use windows::core::Interface as _;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::{
    ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue, ID3D12Device, ID3D12Fence,
    ID3D12GraphicsCommandList, ID3D12PipelineState, ID3D12Resource, D3D12_COMMAND_LIST_TYPE_DIRECT,
    D3D12_FENCE_FLAG_NONE, D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0,
    D3D12_RESOURCE_BARRIER_FLAG_NONE, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
    D3D12_RESOURCE_STATES, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
    D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_TRANSITION_BARRIER,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use super::{GpuFrameInfo, GpuPresentFrame};

/// 状态回退屏障用的命令分配器/命令列表环长度。
///
/// 每释放一帧画过的纹理提交一条单屏障命令列表；环形复用分配器，Reset 前只等 4 帧前那条
/// 命令列表的完成栅栏（几乎总是已完成，不需要真的阻塞 UI/渲染线程）。
const BARRIER_RING: usize = 4;

/// 等待「上一轮屏障命令列表」完成的超时（毫秒）。超时只跳过本次状态回退，不 panic。
const BARRIER_WAIT_TIMEOUT_MS: u32 = 1_000;

/// 一组用于录制状态回退屏障的命令分配器 + 命令列表。
struct BarrierSlot {
    /// 命令分配器（与 `list` 绑定）。
    allocator: ID3D12CommandAllocator,
    /// 命令列表（只录一条 `ResourceBarrier`）。
    list: ID3D12GraphicsCommandList,
    /// `list` 的基接口（`ExecuteCommandLists` 需要 `ID3D12CommandList`）。
    base: ID3D12CommandList,
    /// 最近一次提交后 `Consumer::barrier_fence` 上的完成值（0 = 还没提交过）。
    done_value: u64,
}

/// 已打开的共享纹理对象及其最近一次导入时声明的 usage（决定释放前要回退的读状态位）。
struct OpenedTexture {
    /// 打开的 D3D12 资源（与解码器共享同一块 BGRA8 显存分配）。
    resource: ID3D12Resource,
    /// 最近一次导入时 wgpu 纹理的 usage（`TEXTURE_BINDING` 等）；为 `None` 表示从未导入过。
    usage: Option<wgpu::TextureUsages>,
    /// 产出该共享句柄的解码器编号（按解码器局部失效，避免误清其它会话的缓存）。
    decoder: u64,
}

/// D3D12 消费端（wgpu 的 DX12 设备/队列 + 按句柄缓存的对象 + 屏障命令列表环）。
struct Consumer {
    /// wgpu 所用的 raw D3D12 设备（`GetAdapterLuid` / `OpenSharedHandle` / 创建命令列表）。
    device: ID3D12Device,
    /// wgpu 的提交队列（与 `wgpu::Queue::submit` 同一个对象）。
    queue: ID3D12CommandQueue,
    /// 设备所在适配器的 LUID（与解码器 `gpu_adapter_luid()` 对比）。
    luid: u64,
    /// 已打开的共享纹理（按 NT 句柄值缓存；只按所属解码器清）。
    textures: HashMap<isize, OpenedTexture>,
    /// 已打开的共享栅栏（produce / release 共用一张表，按 NT 句柄值缓存；值为 `(栅栏, 解码器)`）。
    fences: HashMap<isize, (ID3D12Fence, u64)>,
    /// 状态回退屏障用的命令分配器/命令列表环。
    ring: Vec<BarrierSlot>,
    /// 下一次使用的 `ring` 槽位。
    cursor: usize,
    /// 屏障命令列表的完成栅栏（非共享，初值 0）。
    barrier_fence: ID3D12Fence,
    /// 屏障完成栅栏的等待事件（`CreateEventW` 的句柄，存成 `isize` 让 `Consumer: Send`）。
    event_raw: isize,
    /// 屏障完成栅栏的下一个 signal 值。
    next_value: u64,
}

impl std::fmt::Debug for Consumer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Consumer")
            .field("luid", &self.luid)
            .field("textures", &self.textures.len())
            .field("fences", &self.fences.len())
            .finish_non_exhaustive()
    }
}

impl Drop for Consumer {
    fn drop(&mut self) {
        // SAFETY: 事件句柄由 `CreateEventW` 创建，只在进程退出/消费端销毁时关闭一次。
        let _ = unsafe { CloseHandle(event_handle(self.event_raw)) };
    }
}

/// 把 `isize` 还原成 `HANDLE`（`Consumer` 里的事件句柄以整数保存，保持 `Send`）。
fn event_handle(raw: isize) -> HANDLE {
    HANDLE(raw as *mut c_void)
}

/// 取 `LUID` 的 64 位表示（`HighPart << 32 | LowPart`，与 win-video 的 `AdapterInfo::luid` 一致）。
fn luid_to_u64(luid: windows::Win32::Foundation::LUID) -> u64 {
    (u64::from(luid.HighPart.cast_unsigned()) << 32) | u64::from(luid.LowPart)
}

/// 把 wgpu 纹理 usage 映射成 D3D12 资源状态位（与 `wgpu-hal` 的 `map_texture_usage_to_state`
/// 同口径：`TEXTURE_BINDING` → 像素 + 非像素着色器资源；只用于把读状态转回 `COMMON`）。
fn state_for_usage(usage: wgpu::TextureUsages) -> D3D12_RESOURCE_STATES {
    let mut bits = D3D12_RESOURCE_STATE_COMMON.0;
    if usage.contains(wgpu::TextureUsages::COPY_SRC) {
        bits |= D3D12_RESOURCE_STATE_COPY_SOURCE.0;
    }
    if usage.contains(wgpu::TextureUsages::COPY_DST) {
        bits |= D3D12_RESOURCE_STATE_COPY_DEST.0;
    }
    if usage.contains(wgpu::TextureUsages::TEXTURE_BINDING) {
        bits |= D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0
            | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0;
    }
    if usage.contains(wgpu::TextureUsages::STORAGE_BINDING) {
        bits |= D3D12_RESOURCE_STATE_UNORDERED_ACCESS.0;
    }
    if usage.contains(wgpu::TextureUsages::RENDER_ATTACHMENT) {
        bits |= D3D12_RESOURCE_STATE_RENDER_TARGET.0;
    }
    D3D12_RESOURCE_STATES(bits)
}

impl Consumer {
    /// 用 wgpu 的 raw D3D12 设备/队列构造消费端（创建屏障命令列表环、完成栅栏与事件）。
    fn new(device: ID3D12Device, queue: ID3D12CommandQueue) -> Result<Self, String> {
        // SAFETY: `device` 是有效的 D3D12 设备；只查询适配器 LUID。
        let luid = luid_to_u64(unsafe { device.GetAdapterLuid() });
        let mut ring = Vec::with_capacity(BARRIER_RING);
        for index in 0..BARRIER_RING {
            // SAFETY: 纯枚举参数创建对象；返回的 COM 接口引用计数为 1。
            let allocator: ID3D12CommandAllocator = unsafe {
                device.CreateCommandAllocator::<ID3D12CommandAllocator>(
                    D3D12_COMMAND_LIST_TYPE_DIRECT,
                )
            }
            .map_err(|err| format!("CreateCommandAllocator[{index}] 失败: {err}"))?;
            // SAFETY: `allocator` 有效；初始 PSO 传空（只录屏障）。
            let list: ID3D12GraphicsCommandList = unsafe {
                device.CreateCommandList::<_, _, ID3D12GraphicsCommandList>(
                    0,
                    D3D12_COMMAND_LIST_TYPE_DIRECT,
                    &allocator,
                    None::<&ID3D12PipelineState>,
                )
            }
            .map_err(|err| format!("CreateCommandList[{index}] 失败: {err}"))?;
            let base: ID3D12CommandList = list
                .cast()
                .map_err(|err| format!("GraphicsCommandList → CommandList 转换失败: {err}"))?;
            // SAFETY: 列表刚创建、尚未录制命令，Close 是标准初始化步骤。
            unsafe { list.Close() }.map_err(|err| format!("初始 Close 命令列表失败: {err}"))?;
            ring.push(BarrierSlot {
                allocator,
                list,
                base,
                done_value: 0,
            });
        }
        // SAFETY: 完成栅栏初值 0、非共享。
        let barrier_fence: ID3D12Fence = unsafe {
            device
                .CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE)
                .map_err(|err| format!("CreateFence(barrier) 失败: {err}"))?
        };
        // SAFETY: 匿名自动复位事件，初值未触发。
        let event = unsafe { CreateEventW(None, false, false, windows::core::PCWSTR::null()) }
            .map_err(|err| format!("CreateEventW(barrier) 失败: {err}"))?;
        Ok(Self {
            device,
            queue,
            luid,
            textures: HashMap::new(),
            fences: HashMap::new(),
            ring,
            cursor: 0,
            barrier_fence,
            event_raw: event.0 as isize,
            next_value: 0,
        })
    }

    /// 打开（或取缓存的）共享纹理，并记录本次导入的 usage（供释放时的状态回退使用）。
    fn open_texture(
        &mut self,
        decoder: u64,
        handle: isize,
        usage: wgpu::TextureUsages,
    ) -> Result<ID3D12Resource, String> {
        if let Some(opened) = self.textures.get_mut(&handle) {
            // 同解码器复用的句柄直接命中；不同解码器句柄数值相同说明旧对象已销毁、句柄被
            // 系统复用——必须重开，不能拿旧 COM 对象。
            if opened.decoder == decoder {
                opened.usage = Some(usage);
                return Ok(opened.resource.clone());
            }
            self.textures.remove(&handle);
        }
        let mut out: Option<ID3D12Resource> = None;
        // SAFETY: `handle` 是解码器持有的 NT 共享句柄；`out` 指向本栈帧。
        unsafe {
            self.device.OpenSharedHandle::<HANDLE, ID3D12Resource>(
                HANDLE(handle as *mut c_void),
                &raw mut out,
            )
        }
        .map_err(|err| format!("OpenSharedHandle(共享纹理 {handle:#x}) 失败: {err}"))?;
        let resource =
            out.ok_or_else(|| format!("OpenSharedHandle(共享纹理 {handle:#x}) 返回空资源"))?;
        self.textures.insert(
            handle,
            OpenedTexture {
                resource: resource.clone(),
                usage: Some(usage),
                decoder,
            },
        );
        Ok(resource)
    }

    /// 打开（或取缓存的）共享栅栏（produce / release 同一张缓存表）。
    fn open_fence(&mut self, decoder: u64, handle: isize) -> Result<ID3D12Fence, String> {
        if let Some((fence, owner)) = self.fences.get(&handle) {
            if *owner == decoder {
                return Ok(fence.clone());
            }
            self.fences.remove(&handle);
        }
        let mut out: Option<ID3D12Fence> = None;
        // SAFETY: `handle` 是解码器持有的 NT 共享栅栏句柄；D3D12 没有独立的 OpenSharedFence，
        // 统一用 `OpenSharedHandle` + `ID3D12Fence` IID。
        unsafe {
            self.device.OpenSharedHandle::<HANDLE, ID3D12Fence>(
                HANDLE(handle as *mut c_void),
                &raw mut out,
            )
        }
        .map_err(|err| format!("OpenSharedHandle(共享栅栏 {handle:#x}) 失败: {err}"))?;
        let fence =
            out.ok_or_else(|| format!("OpenSharedHandle(共享栅栏 {handle:#x}) 返回空对象"))?;
        self.fences.insert(handle, (fence.clone(), decoder));
        Ok(fence)
    }

    /// 在 raw 队列上排队 `Wait(produce_fence, produce_value)`（GPU 侧等待，不阻塞 CPU）。
    ///
    /// 之后 wgpu `submit` 的采样/拷贝命令排在同一条队列上，因此天然位于 Wait 之后。
    fn wait_produce(&mut self, info: &GpuFrameInfo) -> Result<(), String> {
        let fence = self.open_fence(info.decoder, info.produce_fence_handle)?;
        // SAFETY: 栅栏有效；Wait 排在之后提交的所有队列工作之前。
        unsafe { self.queue.Wait(&fence, info.produce_value) }
            .map_err(|err| format!("队列 Wait(produce={}) 失败: {err}", info.produce_value))
    }

    /// 在 raw 队列上排队 `Signal(release_fence, release_value)`。
    fn signal_release(&mut self, info: &GpuFrameInfo) -> Result<(), String> {
        let fence = self.open_fence(info.decoder, info.release_fence_handle)?;
        // SAFETY: 栅栏有效；Signal 排在此前已提交的队列工作（含本帧的采样绘制）之后。
        unsafe { self.queue.Signal(&fence, info.release_value) }
            .map_err(|err| format!("队列 Signal(release={}) 失败: {err}", info.release_value))
    }

    /// 录一条 `读状态 → COMMON` 的屏障并提交到 raw 队列（`state_before` 必须与 wgpu 留下的
    /// 实际状态一致；`COMMON` 或 `0` 时什么都不做）。
    fn transition_to_common(
        &mut self,
        resource: &ID3D12Resource,
        state_before: D3D12_RESOURCE_STATES,
    ) -> Result<(), String> {
        if state_before.0 == D3D12_RESOURCE_STATE_COMMON.0 {
            return Ok(());
        }
        let index = self.cursor % self.ring.len();
        self.cursor = (index + 1) % self.ring.len();
        let previous = self.ring[index].done_value;
        if previous != 0 {
            // SAFETY: 只查询完成值，无副作用。
            let completed = unsafe { self.barrier_fence.GetCompletedValue() };
            if completed < previous {
                // SAFETY: 事件句柄有效；value 已在此前的 Signal 上排队。
                unsafe {
                    self.barrier_fence
                        .SetEventOnCompletion(previous, event_handle(self.event_raw))
                }
                .map_err(|err| format!("SetEventOnCompletion(barrier={previous}) 失败: {err}"))?;
                // SAFETY: 1 s 超时，不会永久阻塞；超时只放弃本次状态回退（上面内存安全）。
                let waited = unsafe {
                    WaitForSingleObject(event_handle(self.event_raw), BARRIER_WAIT_TIMEOUT_MS)
                };
                if waited != WAIT_OBJECT_0 {
                    return Err(format!(
                        "等待上一轮屏障命令列表完成超时（value={previous}）"
                    ));
                }
            }
        }
        let slot = &mut self.ring[index];
        // SAFETY: 该分配器对应的上一次命令列表已完成（或从未提交）。
        unsafe { slot.allocator.Reset() }.map_err(|err| format!("分配器 Reset 失败: {err}"))?;
        // SAFETY: 分配器有效、无 PSO（只录屏障）。
        unsafe {
            slot.list
                .Reset(&slot.allocator, None::<&ID3D12PipelineState>)
        }
        .map_err(|err| format!("命令列表 Reset 失败: {err}"))?;
        let mut barrier = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: ManuallyDrop::new(Some(resource.clone())),
                    Subresource: 0,
                    StateBefore: state_before,
                    StateAfter: D3D12_RESOURCE_STATE_COMMON,
                }),
            },
        };
        // SAFETY: barrier 指向本栈帧；命令列表处于录制态。
        unsafe { slot.list.ResourceBarrier(std::slice::from_ref(&barrier)) };
        // SAFETY: 与上面的 clone 配对，手动释放 `ManuallyDrop` 里多出来的 COM 引用。
        unsafe {
            let mut inner = ManuallyDrop::take(&mut barrier.Anonymous.Transition);
            drop(ManuallyDrop::take(&mut inner.pResource));
        }
        // SAFETY: 命令列表已录制完毕。
        unsafe { slot.list.Close() }.map_err(|err| format!("命令列表 Close 失败: {err}"))?;
        self.next_value = self.next_value.saturating_add(1);
        let value = self.next_value;
        // SAFETY: `base` 是同一个命令列表的基接口，已 Close；队列有效。
        unsafe { self.queue.ExecuteCommandLists(&[Some(slot.base.clone())]) };
        // SAFETY: 栅栏有效；Signal 排在刚提交的屏障之后。
        unsafe { self.queue.Signal(&self.barrier_fence, value) }
            .map_err(|err| format!("Signal(barrier={value}) 失败: {err}"))?;
        slot.done_value = value;
        Ok(())
    }
}

/// 进程级消费端（首次 `prepare` 安装；常驻直到进程退出）。
static CONSUMER: Mutex<Option<Consumer>> = Mutex::new(None);

/// 消费端尚未安装时收到的 release 请求（`(release_fence_handle, release_value)`）。
///
/// 安装后立即补发；正常情况下不会走到这里（解码器只在登记了 LUID 后才请求 GpuShared）。
static PENDING_RELEASES: Mutex<Vec<(isize, u64)>> = Mutex::new(Vec::new());

fn consumer() -> MutexGuard<'static, Option<Consumer>> {
    CONSUMER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 在 raw 队列上补发一条 release 信号（打开/取缓存的 release 栅栏 → `Signal`）。
fn signal_release_on(consumer: &mut Consumer, info: &GpuFrameInfo) {
    if let Err(err) = consumer.signal_release(info) {
        // 解码器已销毁/重建（句柄已关闭）时打开栅栏会失败：best-effort，不刷屏。
        tracing::debug!(
            "零拷贝直出：补发 release 信号失败（release={}，句柄 {:#x}）：{err}",
            info.release_value,
            info.release_fence_handle
        );
    }
}

/// 消费端安装后把安装前积压的 release 请求补发掉。
fn drain_pending_releases(consumer: &mut Consumer) {
    let pending: Vec<(isize, u64)> = match PENDING_RELEASES.lock() {
        Ok(mut list) => std::mem::take(&mut *list),
        Err(_) => Vec::new(),
    };
    for (handle, value) in pending {
        let info = GpuFrameInfo {
            width: 1,
            height: 1,
            texture_handle: 0,
            produce_fence_handle: 0,
            produce_value: 0,
            release_fence_handle: handle,
            release_value: value,
            slot: 0,
            decoder: 0,
        };
        signal_release_on(consumer, &info);
    }
}

/// 在 raw 队列上补发 release：`barrier` 为真（帧被画过）时先把导入纹理从读状态转回 `COMMON`。
pub(super) fn release_info(info: &GpuFrameInfo, barrier: bool) {
    let mut guard = consumer();
    let Some(consumer) = guard.as_mut() else {
        if let Ok(mut pending) = PENDING_RELEASES.lock() {
            pending.push((info.release_fence_handle, info.release_value));
        }
        return;
    };
    if barrier {
        let opened = consumer
            .textures
            .get(&info.texture_handle)
            .map(|opened| (opened.resource.clone(), opened.usage));
        if let Some((resource, usage)) = opened {
            let state_before = usage.map_or(D3D12_RESOURCE_STATE_COMMON, state_for_usage);
            if let Err(err) = consumer.transition_to_common(&resource, state_before) {
                tracing::debug!(
                    "零拷贝直出：纹理状态回退 COMMON 失败（忽略，不影响 release）：{err}"
                );
            }
        }
    }
    signal_release_on(consumer, info);
}

/// 清掉**指定解码器**的已打开纹理/栅栏缓存（解码器重建 / 销毁时调用；句柄数值可能被复用）。
///
/// 多会话并流时只清自己：其它会话的帧仍在消费端流转，清掉它们的缓存会让 `release_info`
/// 找不到纹理做 COMMON 状态回退（漏屏障可能挂死 GPU 队列）。
pub(super) fn invalidate_decoder_cache(decoder: u64) {
    if let Some(consumer) = consumer().as_mut() {
        consumer.textures.retain(|_, v| v.decoder != decoder);
        consumer.fences.retain(|_, (_, owner)| *owner != decoder);
    }
}

/// 用 wgpu 设备安装 D3D12 消费端（幂等）。非 DX12 后端 / 初始化失败 / LUID 不一致返回 `false`。
pub(super) fn install(device: &wgpu::Device) -> bool {
    if consumer().is_some() {
        return true;
    }
    // SAFETY: `as_hal` 只在设备存活期间借出 HAL 设备引用；这里只克隆 raw COM 接口。
    let created = unsafe {
        device.as_hal::<wgpu::core::api::Dx12, _, _>(|hal| {
            let hal = hal?;
            Some(Consumer::new(
                hal.raw_device().clone(),
                hal.raw_queue().clone(),
            ))
        })
    };
    let Some(result) = created else {
        tracing::warn!(
            "零拷贝直出：wgpu 设备不是 DX12 后端，无法导入 D3D11 共享纹理，回退 CPU NV12"
        );
        return false;
    };
    let mut guard = consumer();
    if guard.is_some() {
        return true;
    }
    match result {
        Ok(consumer) => {
            if let Some(expected) = super::present_adapter_luid() {
                if expected != consumer.luid {
                    tracing::warn!(
                        "零拷贝直出：wgpu 设备 LUID {:#x} 与启动登记的适配器 {expected:#x} 不一致",
                        consumer.luid
                    );
                    return false;
                }
            }
            tracing::info!(
                "零拷贝直出上屏：D3D12 消费端已安装（LUID {:#x}）",
                consumer.luid
            );
            *guard = Some(consumer);
            if let Some(installed) = guard.as_mut() {
                drain_pending_releases(installed);
            }
            true
        }
        Err(err) => {
            tracing::warn!("零拷贝直出：D3D12 消费端初始化失败，回退 CPU NV12：{err}");
            false
        }
    }
}

/// 导入一帧 GPU 共享纹理为 `wgpu::Texture`（`Bgra8Unorm`）；先 `Wait(produce)` 再包纹理。
pub(super) fn import_texture(
    device: &wgpu::Device,
    frame: &GpuPresentFrame,
    usage: wgpu::TextureUsages,
) -> Result<wgpu::Texture, String> {
    let info = frame.info();
    let Some(luid) = frame.adapter_luid() else {
        return Err("解码器未提供适配器 LUID，无法确认与 wgpu 同卡".to_owned());
    };
    let resource = {
        let mut guard = consumer();
        let Some(consumer) = guard.as_mut() else {
            return Err("D3D12 消费端尚未安装".to_owned());
        };
        if consumer.luid != luid {
            return Err(format!(
                "适配器 LUID 不匹配：解码器 {luid:#x} ≠ wgpu 上屏 {:#x}（无法跨卡打开共享纹理）",
                consumer.luid
            ));
        }
        let resource = consumer.open_texture(frame.decoder(), info.texture_handle, usage)?;
        consumer.wait_produce(&info)?;
        resource
    };
    let size = wgpu::Extent3d {
        width: info.width,
        height: info.height,
        depth_or_array_layers: 1,
    };
    let desc = wgpu::TextureDescriptor {
        label: Some("zero_copy_bgra"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage,
        view_formats: &[],
    };
    // SAFETY: `resource` 是在**本设备**（同一适配器、同 LUID）上打开的 `ID3D12Resource`，
    // 格式 `B8G8R8A8_UNORM` 与 `Bgra8Unorm` 对应、尺寸/mip/采样数与 `desc` 一致；
    // 调用前已在同一条 raw 队列上排了 `Wait(produce_fence, produce_value)`。
    let hal_texture = unsafe {
        wgpu::hal::dx12::Device::texture_from_raw(
            resource,
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureDimension::D2,
            size,
            1,
            1,
        )
    };
    // SAFETY: `hal_texture` 由本设备创建并符合 `desc`；所有权交给 wgpu 管理（drop 时释放 COM 引用）。
    let texture =
        unsafe { device.create_texture_from_hal::<wgpu::core::api::Dx12>(hal_texture, &desc) };
    Ok(texture)
}

/// 读取 wgpu 适配器（DX12 后端）的真实适配器 LUID；非 DX12 返回 `None`。
pub(super) fn adapter_luid(adapter: &wgpu::Adapter) -> Option<u64> {
    // SAFETY: `as_hal` 只在调用期间借出 HAL 适配器引用；这里只查询 `GetDesc1`。
    unsafe {
        adapter.as_hal::<wgpu::core::api::Dx12, _, _>(|hal| {
            let hal = hal?;
            let raw = hal.raw_adapter();
            let desc = raw.GetDesc1().ok()?;
            Some(luid_to_u64(desc.AdapterLuid))
        })
    }
}
