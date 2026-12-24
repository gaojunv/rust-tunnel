//! WGC（`Windows.Graphics.Capture`）采集后端。
//!
//! 用 `IGraphicsCaptureItemInterop::CreateForMonitor` 直接按显示器创建捕获项，
//! 不弹系统选择器。帧池用 `CreateFreeThreaded`：`capture()` 由调用方在任意线程
//! 同步调用，等待下一帧时以 `FrameArrived` 事件驱动（注册失败时回退 1 ms 睡眠
//! 轮询），而不是靠固定节拍的忙轮询。
//!
//! # 前置条件
//!
//! - 进程必须已初始化 WinRT（`RoInitialize(RO_INIT_MULTITHREADED)`）。本模块在
//!   `open` 时初始化；若当前线程已经是别的套间模式（`RPC_E_CHANGED_MODE`），
//!   只记日志、继续尝试——`CreateFreeThreaded` 不要求调用线程是 MTA。
//! - 显示器捕获在 Windows 10 1903+ 可用；`GraphicsCaptureSession::IsSupported()`
//!   为 false 时直接返回错误，让 [`super::open_best`] 回退 DXGI。
//!
//! # 排空到最新帧
//!
//! 帧池只有 2 张缓冲（见 `open` 里的 `CreateFreeThreaded(..., 2, ...)`）。合成器
//! 按显示器刷新率产帧，而采集按引擎节拍来取（20/30 fps），所以两拍之间帧池里往往
//! 已经排了不止一帧。`TryGetNextFrame` 返回的是**队首那张最旧的帧**——只取一张就
//! 走，等于把队列里更新的帧留到下一拍，每多排一帧就多一个合成器周期的**纯排队
//! 延迟**（60 Hz 下约 16.7 ms），对画质没有任何贡献。
//!
//! 因此每次采集调用都先把帧池**排空**：反复 `TryGetNextFrame`，只保留最新的一帧
//! 去 `Surface()`/`CopyResource`，前面更旧的帧立即 `Close` 归还缓冲（缓冲早归还，
//! 合成器才不用为等槽位而丢帧）。排空是**有界**的（最多 `MAX_DRAIN_FRAMES` 张，
//! 正常最多 2 张），循环里不睡眠、不延长首帧/新帧的等待上限，所以「没有新帧」
//! 的语义与轮询节奏完全不变。
//!
//! 同步轮询没有更省事的「取最新」原语：帧池按产帧顺序交付，**排到空为止**取到的
//! 那张就是最新的一帧，无需逐帧比较时间戳。

use super::{
    create_device_for, texture_dimensions, BgraReader, CaptureBackend, CaptureCounters,
    CaptureSource, CapturedFrame, CapturedTexture, ChangeReport, DirtyGrid, MonitorInfo,
    SourceFormats, TexturePool, FIRST_FRAME_TIMEOUT, NEXT_FRAME_POLL_TIMEOUT, POLL_INTERVAL,
};
use crate::d3d11;
use crate::WinVideoError;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{IInspectable, Interface as _};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, RPC_E_CHANGED_MODE, WAIT_EVENT, WAIT_FAILED,
};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent, WaitForSingleObject};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

/// 一次采集调用里最多从帧池排空的帧数。
///
/// 帧池只有 2 张缓冲（`CreateFreeThreaded(..., 2, ...)`），正常情况排 2 张就取空了。
/// 8 是留给异常状态（帧池内部补发、调用方长时间没采集）的余量，同时保证排空循环
/// **绝不会**在帧池持续产帧时变成不设上限的忙循环。
const MAX_DRAIN_FRAMES: usize = 8;

/// 连续多久拿不到新帧就判定显示链路中断（[`WinVideoError::DisplayStalled`]）。
///
/// WGC 在**静止桌面**上也按合成器刷新率持续产帧（实测 30 fps 轮询下 120 次采集
/// 119 次能拿到新帧），所以「连续一秒多没有新帧」不是画面静止，而是帧池已经不再
/// 供帧：显示器电源键关屏、显示器热插拔断开、DWM 拓扑变化、驱动重置等。此时若继续
/// 复用上一帧，控制器会永远停在最后一帧——即使显示器随后重新打开，旧的捕获项也
/// 已经死了，不会自行恢复。报错让上层丢掉这个采集源并重建是唯一的恢复路径。
///
/// 1.5 秒留足了高负载/偶发卡顿的余量（正常刷新率 30–360 Hz，远小于这个阈值）。
const STALE_FRAME_TIMEOUT: Duration = Duration::from_millis(1500);

/// 距离最近一次真实新帧的时间是否已超过停滞阈值（纯函数，供单测）。
fn is_stalled(since_last_new_frame: Duration) -> bool {
    since_last_new_frame >= STALE_FRAME_TIMEOUT
}

/// 等待 `FrameArrived` 事件时的单次超时上限。
///
/// 与 [`NEXT_FRAME_POLL_TIMEOUT`] 相同（4 ms）：事件等待只用来兜住「恰好在拍点前
/// 几毫秒到达」的新帧，绝不能把采集周期拖长；短上限同时保证 deadline 判定与取消
/// 语义及时生效。真正到达的新帧由 `FrameArrived` 立即唤醒，不依赖这个超时。
const FRAME_EVENT_WAIT_CAP: Duration = NEXT_FRAME_POLL_TIMEOUT;

/// 把「距离 deadline 的剩余时间」换算成 `WaitForSingleObject` 的毫秒超时。
///
/// 结果被 `cap` 截断（单次最多等 `cap`），并按整毫秒向下取整。剩余预算不足 1 ms
/// 时返回 `None`：**绝不**用 `0` 调 `WaitForSingleObject`（0 表示立即返回，会变成
/// 忙等），调用方应直接结束等待。抽成纯函数便于单测钉住边界。
fn event_wait_millis(remaining: Duration, cap: Duration) -> Option<u32> {
    let millis = u32::try_from(remaining.min(cap).as_millis()).unwrap_or(u32::MAX);
    (millis > 0).then_some(millis)
}

// 编译期断言：排空上限必须覆盖帧池的 2 张缓冲，否则一次「池被填满」的采集仍会
// 留下旧帧，排空就失去了意义。
const _: () = assert!(MAX_DRAIN_FRAMES >= 2);

/// WGC `FrameArrived` 事件句柄（匿名、自动复位）。
///
/// 句柄以 `isize` 保存（`HANDLE` 是 `*mut c_void`，本身不满足 `Send`/`Sync`；按仓库
/// 既有做法 `zero_copy_dx12.rs` 存成整数），因此 `FrameEventHandle` 天然 `Send + Sync`，
/// 可以放进 `Arc` 同时被采集线程与 WinRT 线程池上的回调使用。
///
/// 生命周期由 `Arc` 引用计数兜底：回调闭包持有一份 `Arc`，只要还有回调在执行，
/// 句柄就不会被 `CloseHandle`（见 [`WgcSource`] 的 `Drop`）。
struct FrameEventHandle {
    /// `CreateEventW` 返回的句柄原始值；仅在 `Self` 存活期间有效。
    raw: isize,
}

impl FrameEventHandle {
    /// 创建匿名自动复位事件（初始未触发）。
    fn create() -> Result<Arc<Self>, windows::core::Error> {
        // SAFETY: 匿名事件、无安全属性、自动复位、初始未触发；`CreateEventW` 已校验
        // 无效句柄（失败会返回 Err）。
        let handle = unsafe { CreateEventW(None, false, false, windows::core::PCWSTR::null()) }?;
        Ok(Arc::new(Self {
            raw: handle.0 as isize,
        }))
    }

    /// 还原 Win32 句柄；只在 `Self` 存活期间调用，此时句柄必然有效。
    fn handle(&self) -> HANDLE {
        HANDLE(self.raw as *mut std::ffi::c_void)
    }

    /// 回调里调用：置位事件，唤醒正在 `WaitForSingleObject` 的采集线程。
    ///
    /// 这条路径**绝不能 panic**（在 `extern "system"` 回调里展开会直接终止进程），
    /// 因此只调用 Win32 API 并忽略失败——失败只意味着唤醒丢失，由等待超时兜底。
    fn signal(&self) {
        let _ = unsafe { SetEvent(self.handle()) };
    }

    /// 清除事件残留信号（自动复位事件在等待返回时也会自动清除，这里显式清理）。
    fn reset(&self) {
        // SAFETY: 句柄在 `self` 存活期间有效。
        if let Err(err) = unsafe { ResetEvent(self.handle()) } {
            tracing::debug!(error = %err, "WGC FrameArrived 事件复位失败");
        }
    }

    /// 最多等待 `wait_ms` 毫秒，返回 `WAIT_OBJECT_0` / `WAIT_TIMEOUT` / `WAIT_FAILED`。
    ///
    /// `wait_ms` 由调用方保证非 0（见 [`event_wait_millis`]），避免立即返回的忙等。
    fn wait(&self, wait_ms: u32) -> WAIT_EVENT {
        // SAFETY: 句柄在 `self` 存活期间有效；`wait_ms` 非 0。
        unsafe { WaitForSingleObject(self.handle(), wait_ms) }
    }
}

impl Drop for FrameEventHandle {
    fn drop(&mut self) {
        // SAFETY: 句柄由 `CreateEventW` 创建；`Arc` 归零说明采集源与回调闭包都已
        // 释放（回调不存在正在执行的可能），这里只关闭一次。
        if let Err(err) = unsafe { CloseHandle(self.handle()) } {
            tracing::debug!(error = %err, "WGC FrameArrived 事件句柄关闭失败");
        }
    }
}

/// 已注册的 `FrameArrived` 事件。
///
/// `WgcSource` 持有它；`Drop` 时先用 `token` 注销回调（`RemoveFrameArrived`），
/// 再释放事件引用。
struct FrameArrivedRegistration {
    /// 帧池返回的注册令牌，用于 [`Direct3D11CaptureFramePool::RemoveFrameArrived`]。
    token: i64,
    /// 事件句柄（回调闭包也持有一份 `Arc` 克隆，保证回调执行期间句柄有效）。
    event: Arc<FrameEventHandle>,
}

/// WGC 采集源。
struct WgcSource {
    /// 捕获项；捕获会话/帧池内部也会持有引用，这里保留一份便于排障与生命周期
    /// 明确化。
    _item: GraphicsCaptureItem,
    /// 捕获会话（`StartCapture` 之后持续生效）。
    session: GraphicsCaptureSession,
    /// 自由线程帧池。
    pool: Direct3D11CaptureFramePool,
    /// `FrameArrived` 事件注册；`None` 表示事件创建/注册失败，等待逻辑回退 1 ms 轮询。
    frame_arrived: Option<FrameArrivedRegistration>,
    /// D3D11 设备（帧纹理由它创建，读回/GPU 拷贝也要用它）。
    d3d: Arc<d3d11::D3d11>,
    /// BGRA 读回器（staging 纹理缓存）。
    reader: BgraReader,
    /// 最近一次成功采集的帧，用于桌面静止时复用。
    last: Option<CapturedFrame>,
    /// 持久 BGRA 纹理池（GPU 路径）；尺寸/格式变化时重建。
    textures: Option<TexturePool>,
    /// 像素级变化检测（GPU 路径）；WGC 在静止桌面仍按合成器节奏出帧，只能靠它判断
    /// 「内容确实没变」。
    change: super::change::TextureChangeTracker,
    /// 最近一次 GPU 采集结果（无新帧时返回它的克隆）。
    last_texture: Option<CapturedTexture>,
    /// 「超时 / 无新帧 / 复用上一帧」的累计次数（[`CaptureCounters::no_new_frame`]）。
    no_new_frame: u64,
    /// 最近一次真实拿到新帧（或采集源刚打开）的时刻，用于识别显示链路中断。
    last_new_frame_at: Instant,
}

impl CaptureSource for WgcSource {
    fn backend(&self) -> CaptureBackend {
        CaptureBackend::Wgc
    }

    fn capture(&mut self) -> Result<CapturedFrame, WinVideoError> {
        let deadline = Instant::now() + self.capture_timeout();
        // 排空到最新帧：帧池里排着的更旧帧已经过时，读回它们只会把
        // 端到端延迟拖后 1–2 个合成器周期（模块文档「排空到最新帧」）。
        // 没有就绪帧时由 `wait_next_frame` 等 `FrameArrived` 事件（或回退轮询）。
        if let Some(frame) = self.wait_next_frame(deadline)? {
            let captured = self.read_frame(&frame)?;
            self.last_new_frame_at = Instant::now();
            self.last = Some(captured.clone());
            return Ok(captured);
        }
        match &self.last {
            Some(frame) => {
                // 超时内没有新帧：先确认不是显示链路中断，再复用上一帧。
                self.check_not_stalled()?;
                // 记一次「无新帧」（桌面短暂静止的正常表现）。
                self.no_new_frame = self.no_new_frame.saturating_add(1);
                Ok(frame.clone())
            }
            // 首帧超时与「运行中停滞」同源：显示器关屏/断开时捕获项同样产不出帧。
            // 报可恢复的 `DisplayStalled`，让上层按显示链路中断退避重建。
            None => Err(WinVideoError::DisplayStalled(format!(
                "WGC: {:?} 内没有收到首帧（显示器关闭/断开或捕获会话不可用）",
                self.capture_timeout()
            ))),
        }
    }

    fn capture_texture(&mut self) -> Result<CapturedTexture, WinVideoError> {
        self.capture_texture_with_dirty()
            .map(|(texture, _, _)| texture)
    }

    fn capture_texture_with_change(
        &mut self,
    ) -> Result<(CapturedTexture, ChangeReport), WinVideoError> {
        self.capture_texture_inner(false)
            .map(|(texture, report, _)| (texture, report))
    }

    fn capture_texture_with_dirty(
        &mut self,
    ) -> Result<(CapturedTexture, ChangeReport, Option<DirtyGrid>), WinVideoError> {
        self.capture_texture_inner(true)
    }

    fn device(&self) -> Option<Arc<d3d11::D3d11>> {
        Some(self.d3d.clone())
    }

    fn stats(&self) -> CaptureCounters {
        CaptureCounters {
            no_new_frame: self.no_new_frame,
            // WGC 的帧池由 DWM 按 `B8G8R8A8_UNORM` 输出，不存在 HDR 转换。
            hdr_frames: 0,
        }
    }
}

impl Drop for WgcSource {
    fn drop(&mut self) {
        // 先注销 `FrameArrived` 回调，再释放本结构持有的事件引用（字段随后按声明
        // 顺序释放）：回调闭包自己持有 `Arc<FrameEventHandle>` 克隆，即使注销时
        // 恰好有一次回调在 WinRT 线程池上执行，句柄也会等这次回调返回、闭包销毁后
        // 才 `CloseHandle`，不存在「句柄已关闭仍在 SetEvent」的 use-after-close。
        if let Some(reg) = self.frame_arrived.take() {
            if let Err(err) = self.pool.RemoveFrameArrived(reg.token) {
                tracing::debug!(error = %err, "WGC 注销 FrameArrived 回调失败（帧池释放时会一并回收）");
            }
        }
        // 显式关闭捕获会话停止向帧池投帧：`Drop` 只释放 COM 引用，不会调用
        // `IClosable::Close`（与上面的帧对象同理）。不显式关闭的话，桌面合成器仍会持续
        // 捕获/投递帧，直到 COM 引用恰好全部释放——会话结束后的后台 GPU/CPU 开销由此而来。
        if let Err(err) = self.session.Close() {
            tracing::debug!(error = %err, "WGC 关闭捕获会话失败");
        }
    }
}

impl WgcSource {
    /// 采集一帧纹理并做像素级变化检测；`need_grid` 为 `false`（视频模式）时跳过脏格点
    /// 网格的填充与 57.6 KB `cells` 克隆，只算「变没变 + 变化面积」。
    fn capture_texture_inner(
        &mut self,
        need_grid: bool,
    ) -> Result<(CapturedTexture, ChangeReport, Option<DirtyGrid>), WinVideoError> {
        let timeout = self.capture_timeout();
        let deadline = Instant::now() + timeout;
        // 与 CPU 路径同一策略：先排空，只拷最新一帧（更旧的帧已在
        // `drain_latest_frame` 里 Close 归还缓冲）；没有就绪帧时等事件。
        if let Some(frame) = self.wait_next_frame(deadline)? {
            let result = self.copy_surface(&frame);
            // 最新帧处理完也要归还缓冲（失败只影响归还时机，不影响已拷贝数据）。
            close_frame(&frame);
            let captured = result?;
            self.last_new_frame_at = Instant::now();
            // **像素级**变化检测：WGC 在基本静止的桌面上仍按合成器节奏产新帧
            // （实测 120 次采集 119 次有新帧），所以「有新帧」不等于「有变化」。
            // 视频模式只要报告（不建网格），补丁模式才要脏格点网格。
            let (report, grid) = if need_grid {
                self.change.changed_with_grid(&self.d3d, &captured)
            } else {
                (self.change.changed(&self.d3d, &captured), None)
            };
            self.last_texture = Some(captured.clone());
            return Ok((captured, report, grid));
        }
        // 超时：直接复用上一张纹理，**不做 CopyResource**（画面没变，拷贝纯属浪费）。
        // 返回「无变化」让上层跳过编码/发送；旧语义（恒为「有变化」）由默认实现保留。
        match &self.last_texture {
            // 复用上一帧时**不能**给网格：它是上一拍的内容，补丁模式拿它去覆盖控制器
            // 画面会让两侧错位。返回 `None` 让上层走全帧。
            Some(texture) => {
                self.check_not_stalled()?;
                self.no_new_frame = self.no_new_frame.saturating_add(1);
                Ok((texture.clone(), ChangeReport::unchanged(), None))
            }
            None => Err(WinVideoError::DisplayStalled(format!(
                "WGC: {timeout:?} 内没有收到首帧（GPU 纹理；显示器关闭/断开或捕获会话不可用）"
            ))),
        }
    }

    /// 连续 [`STALE_FRAME_TIMEOUT`] 没有新帧则报 [`WinVideoError::DisplayStalled`]。
    ///
    /// 报错后调用方会丢弃本采集源并重新 `open_best`；显示器恢复后新会话即可重新产帧。
    fn check_not_stalled(&self) -> Result<(), WinVideoError> {
        let idle = self.last_new_frame_at.elapsed();
        if is_stalled(idle) {
            return Err(WinVideoError::DisplayStalled(format!(
                "WGC 已连续 {} ms 未收到新帧（显示器关闭/断开或捕获会话失效）",
                idle.as_millis()
            )));
        }
        Ok(())
    }

    /// 首帧等 2 秒，之后每次最多等 [`NEXT_FRAME_POLL_TIMEOUT`]（两种路径共用同一策略）。
    fn capture_timeout(&self) -> std::time::Duration {
        if self.last.is_some() || self.last_texture.is_some() {
            NEXT_FRAME_POLL_TIMEOUT
        } else {
            FIRST_FRAME_TIMEOUT
        }
    }

    /// 等到一帧「可用」的新帧或 deadline 到期；返回 `Ok(None)` 表示超时内没有新帧。
    ///
    /// 每轮先 [`Self::drain_latest_frame`]（排空到最新帧）。没有就绪帧时：
    ///
    /// - 已注册 `FrameArrived` 事件：`ResetEvent` → **再次**排空 → `WaitForSingleObject`
    ///   等事件。复位后必须复查：在排空与复位之间到达的新帧，其 `SetEvent` 信号会被
    ///   `ResetEvent` 清掉，只有再排空一次才不会丢唤醒。等待时长取
    ///   `min(剩余时间, FRAME_EVENT_WAIT_CAP)`（≤4 ms），新帧到达时立即唤醒，超时
    ///   则回到循环顶部重新排空；
    /// - 事件未注册（创建/注册失败）：保持原来的 `1 ms` 睡眠轮询。
    ///
    /// deadline 判定与原轮询循环一致：先排空再判超时，所以恰好在超时点已就绪的帧
    /// 仍会被取走；剩余预算不足 1 ms 时直接结束等待（不会用 0 调
    /// `WaitForSingleObject` 空转）。真正的 HRESULT 失败仍向上报。
    fn wait_next_frame(
        &self,
        deadline: Instant,
    ) -> Result<Option<Direct3D11CaptureFrame>, WinVideoError> {
        loop {
            if let Some(frame) = self.drain_latest_frame()? {
                return Ok(Some(frame));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            let Some(reg) = self.frame_arrived.as_ref() else {
                std::thread::sleep(POLL_INTERVAL);
                continue;
            };
            reg.event.reset();
            if let Some(frame) = self.drain_latest_frame()? {
                return Ok(Some(frame));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let Some(wait_ms) = event_wait_millis(
                deadline.saturating_duration_since(now),
                FRAME_EVENT_WAIT_CAP,
            ) else {
                return Ok(None);
            };
            let waited = reg.event.wait(wait_ms);
            if waited == WAIT_FAILED {
                // 事件异常（理论上只在句柄失效时出现）：退回短睡眠避免空转。
                tracing::debug!("WGC FrameArrived 事件等待失败，回退 1 ms 睡眠");
                std::thread::sleep(POLL_INTERVAL);
            }
        }
    }

    /// 把帧池里**已就绪**的帧全部取走，只返回最新的一帧（没有就绪帧时返回 `None`）。
    ///
    /// 为什么要排空：`TryGetNextFrame` 交付的是队首（最旧）那张帧。合成器产帧快于
    /// 采集节拍时，池里常排着 1–2 张更新的帧，只取一张就处理等于主动多背 1–2 个
    /// 合成器周期的排队延迟（60 Hz 下 ~16.7 ms/帧），而这段延迟对画面质量毫无贡献。
    ///
    /// 排空过程中更旧的帧**立即 `Close`**：`Direct3D11CaptureFrame` 的 `Drop` 只释放
    /// COM 引用、不会调用 `IClosable::Close`，不显式关闭的话缓冲要等垃圾回收才归还，
    /// 帧池可用的槽位会被无谓占用。保留最新帧期间关闭前面的帧是安全的——每张帧对象
    /// 各自持有自己的缓冲。
    ///
    /// 循环有界（`MAX_DRAIN_FRAMES`），不睡眠、不推进 deadline；真正的 HRESULT 失败
    /// 向上报（并顺手关闭已收集的帧），与原先「第一次失败即报错」的语义一致。
    fn drain_latest_frame(&self) -> Result<Option<Direct3D11CaptureFrame>, WinVideoError> {
        drain_newest(
            || match self.pool.TryGetNextFrame() {
                Ok(frame) => Ok(Some(frame)),
                // 帧池没有新帧时 `from_abi` 把空指针折成 `Error::empty()`，
                // 其 HRESULT 为 0（成功码）。真正的 HRESULT 失败才向上报。
                Err(err) if err.code().is_ok() => Ok(None),
                Err(err) => Err(WinVideoError::Capture(format!(
                    "WGC TryGetNextFrame 失败: {err}"
                ))),
            },
            |frame| close_frame(&frame),
        )
    }

    /// 把帧表面拷贝到池纹理（GPU 到 GPU，不落 CPU）。
    fn copy_surface(
        &mut self,
        frame: &Direct3D11CaptureFrame,
    ) -> Result<CapturedTexture, WinVideoError> {
        let surface = frame
            .Surface()
            .map_err(|err| WinVideoError::Capture(format!("WGC Surface() 失败: {err}")))?;
        let access: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .map_err(|err| WinVideoError::Capture(format!("表面转 DXGI 接口失败: {err}")))?;
        // SAFETY: `access` 是帧表面的 DXGI 访问接口；请求的是 D3D11 纹理。
        let source: ID3D11Texture2D = unsafe { access.GetInterface() }
            .map_err(|err| WinVideoError::Capture(format!("帧表面不是 D3D11 纹理: {err}")))?;
        let ((width, height), format) = texture_dimensions(&source, SourceFormats::BgraOnly)?;

        if self
            .textures
            .as_ref()
            .is_none_or(|pool| !pool.matches(width, height, format))
        {
            self.textures = Some(TexturePool::new(&self.d3d.device, width, height, format)?);
        }
        let pool = self
            .textures
            .as_ref()
            .ok_or_else(|| WinVideoError::Config("WGC 纹理池缺失".to_owned()))?;
        let (lease, target) = pool.acquire(&self.d3d.device)?;

        // SAFETY: 两张纹理在同一设备上、尺寸与格式一致（池按源纹理描述创建）；
        // 拷贝在立即上下文上同步完成。
        unsafe { self.d3d.context.CopyResource(&target, &source) };

        Ok(CapturedTexture {
            device: self.d3d.clone(),
            texture: target,
            subresource: 0,
            width,
            height,
            lease,
        })
    }

    /// 把一帧 WGC 画面读成紧凑 BGRA，并关闭帧对象归还缓冲。
    fn read_frame(
        &mut self,
        frame: &Direct3D11CaptureFrame,
    ) -> Result<CapturedFrame, WinVideoError> {
        let result = self.read_surface(frame);
        close_frame(frame);
        result
    }

    fn read_surface(
        &mut self,
        frame: &Direct3D11CaptureFrame,
    ) -> Result<CapturedFrame, WinVideoError> {
        let surface = frame
            .Surface()
            .map_err(|err| WinVideoError::Capture(format!("WGC Surface() 失败: {err}")))?;
        let access: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .map_err(|err| WinVideoError::Capture(format!("表面转 DXGI 接口失败: {err}")))?;
        // SAFETY: `access` 是帧表面的 DXGI 访问接口；请求的是 D3D11 纹理。
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }
            .map_err(|err| WinVideoError::Capture(format!("帧表面不是 D3D11 纹理: {err}")))?;
        let (width, height, bgra) =
            self.reader
                .read(&self.d3d.device, &self.d3d.context, &texture)?;
        Ok(CapturedFrame {
            width,
            height,
            bgra,
            backend: CaptureBackend::Wgc,
        })
    }
}

// 编译期断言：`WgcSource` 必须保持 `Send`（`CaptureSource: Send` 契约，采集源会被
// 移进 `spawn_blocking`）；新增的事件注册字段也必须线程安全。
const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<WgcSource>();
};

/// 关闭 WGC 帧对象、把缓冲立即还给帧池。
///
/// 帧对象的 `Drop` 只释放 COM 引用，**不会**调用 `IClosable::Close`；不显式关闭的话
/// 缓冲要等引用计数归零后由池内部回收，期间新帧可能因没有空槽而被丢弃。失败只记
/// debug——它只影响归还时机，不影响任何已经拷贝出来的数据。
fn close_frame(frame: &Direct3D11CaptureFrame) {
    if let Err(err) = frame.Close() {
        tracing::debug!(error = %err, "WGC 帧对象 Close 失败");
    }
}

/// 「排空到最新」的通用循环：反复调用 `next` 直到取空或出错，只返回**最新**一项；
/// 被替换掉的旧项立即交给 `recycle`。
///
/// 抽成泛型是为了让四条不变量（保留最新、回收旧项、循环有界、出错时也回收）能被
/// 不依赖 Windows 的单测钉住——真实的 `Direct3D11CaptureFrame` 无法在单测里构造。
fn drain_newest<T, E>(
    mut next: impl FnMut() -> Result<Option<T>, E>,
    mut recycle: impl FnMut(T),
) -> Result<Option<T>, E> {
    let mut latest: Option<T> = None;
    for _ in 0..MAX_DRAIN_FRAMES {
        match next() {
            Ok(Some(item)) => {
                if let Some(previous) = latest.replace(item) {
                    recycle(previous);
                }
            }
            Ok(None) => break,
            Err(err) => {
                // 已经收集到的帧也要归还，否则帧池会把槽位算作仍被占用。
                if let Some(previous) = latest.take() {
                    recycle(previous);
                }
                return Err(err);
            }
        }
    }
    Ok(latest)
}

/// 创建自动复位事件并向帧池注册 `FrameArrived`。
///
/// 回调由 WinRT 线程池线程调用，只做 [`FrameEventHandle::signal`]（`SetEvent`：
/// 不分配、不记日志、不会 panic），把「有新帧」变成对 `WaitForSingleObject` 的
/// 立即唤醒，空闲时不再有 1 ms 一次的无效唤醒。
///
/// 事件创建或注册失败都返回 `None`：等待逻辑回退到原来的 1 ms 睡眠轮询，
/// 保证老系统/受限环境仍能采集。
fn register_frame_arrived(pool: &Direct3D11CaptureFramePool) -> Option<FrameArrivedRegistration> {
    let event = match FrameEventHandle::create() {
        Ok(event) => event,
        Err(err) => {
            tracing::debug!(error = %err, "WGC 创建 FrameArrived 事件失败，回退 1 ms 轮询");
            return None;
        }
    };
    // 回调闭包持有 `Arc<FrameEventHandle>` 克隆：回调在执行期间句柄一定存活，
    // 采集源销毁与回调并发时也不会 use-after-close（见 `WgcSource::drop`）。
    let callback_event = Arc::clone(&event);
    let handler = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
        move |_sender, _args| {
            callback_event.signal();
            Ok(())
        },
    );
    match pool.FrameArrived(&handler) {
        Ok(token) => {
            tracing::info!("WGC 已启用 FrameArrived 事件等待（替代 1 ms 轮询）");
            Some(FrameArrivedRegistration { token, event })
        }
        Err(err) => {
            tracing::debug!(error = %err, "WGC 注册 FrameArrived 失败，回退 1 ms 轮询");
            None
        }
    }
}

/// 打开指定显示器的 WGC 采集源。
pub(super) fn open(monitor: &MonitorInfo) -> Result<Box<dyn CaptureSource>, WinVideoError> {
    initialize_winrt()?;

    match GraphicsCaptureSession::IsSupported() {
        Ok(true) => {}
        Ok(false) => {
            return Err(WinVideoError::Capture(
                "GraphicsCaptureSession::IsSupported() 返回 false".to_owned(),
            ))
        }
        Err(err) => return Err(WinVideoError::Capture(format!("WGC 支持性查询失败: {err}"))),
    }

    let interop: IGraphicsCaptureItemInterop =
        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(
            |err| WinVideoError::Capture(format!("获取 IGraphicsCaptureItemInterop 失败: {err}")),
        )?;
    // SAFETY: `interop` 有效；`hmonitor` 来自 `EnumDisplayMonitors`，在显示器
    // 存活期间有效。
    let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(monitor.hmonitor) }
        .map_err(|err| WinVideoError::Capture(format!("CreateForMonitor 失败: {err}")))?;

    let d3d = Arc::new(create_device_for(monitor.hmonitor)?);
    let device = winrt_device(&d3d.device)?;

    let size = item
        .Size()
        .map_err(|err| WinVideoError::Capture(format!("GraphicsCaptureItem::Size 失败: {err}")))?;
    if size.Width <= 0 || size.Height <= 0 {
        return Err(WinVideoError::Capture(format!(
            "WGC 捕获项尺寸非法: {}x{}",
            size.Width, size.Height
        )));
    }

    // 2 张缓冲：采集端每拍都会排空到最新帧（见 `drain_latest_frame`），缓冲越少，
    // 池里能累积的排队帧就越少；再多给缓冲只是把延迟换成「不会丢帧」，不划算。
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        size,
    )
    .map_err(|err| WinVideoError::Capture(format!("CreateFreeThreaded 失败: {err}")))?;
    let session = pool
        .CreateCaptureSession(&item)
        .map_err(|err| WinVideoError::Capture(format!("CreateCaptureSession 失败: {err}")))?;

    // 显式关闭帧内光标：控制端窗口只显示本机系统光标，帧内再画一个远端光标就会
    // 出现两个指针（且远端光标还会因采集与网络延迟拖尾）。本模块没有光标形状
    // 通道，把光标留在帧内除了「可见」没有任何好处，故不捕获。
    // 该接口在老系统上可能不可用；失败时维持 WGC 默认的「不捕获」，与目标一致，
    // 因此只记 debug。
    if let Err(err) = session.SetIsCursorCaptureEnabled(false) {
        tracing::debug!(error = %err, "WGC 无法显式关闭光标捕获（维持默认不捕获）");
    }
    // 边框同属可选能力：老系统上接口不可用时失败不影响采集。
    if let Err(err) = session.SetIsBorderRequired(false) {
        tracing::debug!(error = %err, "WGC 无法禁用捕获边框（继续）");
    }
    // **必须显式把最小更新间隔设为 0**：Windows 默认值是 16 ms（`MinUpdateInterval`
    // 返回 160000 个 100 ns 单位），WGC 因此最多每 16 ms 交付一帧。4K120 实测（160 Hz
    // 显示器）：默认值下采集只有 ~53 个新帧/秒、编码被硬压在 53 fps；设为 0 后同一
    // WebGL 120 Hz 源编码 117–118 fps、e2e p50 16 ms / p95 19–20 ms。该限制与帧池大小
    // 无关（4 帧池同样只有 53 fps），只由这个会话属性卡住。
    if let Err(err) = session.SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: 0 }) {
        tracing::debug!(error = %err, "WGC 设置 MinUpdateInterval=0 失败（老系统可能不支持）");
    }
    // 在 StartCapture 之前注册 `FrameArrived`：注册失败只降级为 1 ms 轮询，
    // 不影响采集本身（见 `register_frame_arrived`）。
    let frame_arrived = register_frame_arrived(&pool);
    session
        .StartCapture()
        .map_err(|err| WinVideoError::Capture(format!("StartCapture 失败: {err}")))?;

    tracing::info!(
        monitor = %monitor.device_name,
        width = size.Width,
        height = size.Height,
        "WGC 采集源已打开"
    );
    Ok(Box::new(WgcSource {
        _item: item,
        session,
        pool,
        frame_arrived,
        d3d,
        reader: BgraReader::default(),
        last: None,
        textures: None,
        change: super::change::TextureChangeTracker::new(),
        last_texture: None,
        no_new_frame: 0,
        last_new_frame_at: Instant::now(),
    }))
}

/// 初始化 WinRT。容忍「当前线程已处于其它套间模式」。
fn initialize_winrt() -> Result<(), WinVideoError> {
    // SAFETY: 无参数初始化调用；重复调用是标准 WinRT 用法。
    match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
        Ok(()) => Ok(()),
        Err(err) if err.code() == RPC_E_CHANGED_MODE => {
            tracing::warn!(
                error = %err,
                "当前线程已处于非 MTA 套间，WGC 仍按自由线程帧池继续"
            );
            Ok(())
        }
        Err(err) => Err(WinVideoError::Capture(format!("RoInitialize 失败: {err}"))),
    }
}

/// 把 DXGI 设备包成 WinRT 的 `IDirect3DDevice`。
fn winrt_device(device: &ID3D11Device) -> Result<IDirect3DDevice, WinVideoError> {
    let dxgi_device: IDXGIDevice = device
        .cast()
        .map_err(|err| WinVideoError::Capture(format!("D3D11 设备转 IDXGIDevice 失败: {err}")))?;
    // SAFETY: `dxgi_device` 是本进程刚创建的有效设备。
    let inspectable =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }.map_err(|err| {
            WinVideoError::Capture(format!("CreateDirect3D11DeviceFromDXGIDevice 失败: {err}"))
        })?;
    inspectable
        .cast()
        .map_err(|err| WinVideoError::Capture(format!("转 IDirect3DDevice 失败: {err}")))
}

#[cfg(test)]
mod tests {
    use super::{
        drain_newest, event_wait_millis, is_stalled, FrameEventHandle, FRAME_EVENT_WAIT_CAP,
        MAX_DRAIN_FRAMES, STALE_FRAME_TIMEOUT,
    };
    use std::collections::VecDeque;
    use std::time::Duration;
    use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};

    /// 廉价几何校验 [`crate::capture::monitor_rect`] 与完整枚举结果一致；无效句柄返回 `None`。
    #[test]
    fn monitor_rect_agrees_with_full_enumeration() {
        let Ok(monitors) = crate::capture::enumerate_monitors() else {
            eprintln!("跳过：当前会话枚举不到显示器");
            return;
        };
        for monitor in &monitors {
            let rect = crate::capture::monitor_rect(monitor.hmonitor.0 as isize);
            assert_eq!(
                rect,
                Some((monitor.left, monitor.top, monitor.width, monitor.height)),
                "monitor_rect 必须与 MonitorInfo 几何一致"
            );
        }
        assert!(
            crate::capture::monitor_rect(0).is_none(),
            "空句柄应返回 None"
        );
        let invalid = isize::try_from(0x7000_0000_usize).unwrap_or(isize::MAX);
        assert!(
            crate::capture::monitor_rect(invalid).is_none(),
            "无效句柄应返回 None 而不是 panic"
        );
    }

    /// 停滞阈值边界：阈值之前照常复用上一帧，达到阈值即判停滞。
    #[test]
    fn stall_threshold_boundary() {
        assert!(!is_stalled(Duration::from_millis(0)));
        assert!(!is_stalled(
            STALE_FRAME_TIMEOUT.saturating_sub(Duration::from_millis(1))
        ));
        assert!(is_stalled(STALE_FRAME_TIMEOUT));
        assert!(is_stalled(STALE_FRAME_TIMEOUT + Duration::from_secs(5)));
    }

    /// 池里有 3 张就绪帧：只保留最新那张，前两张按取出的顺序立即回收。
    #[test]
    fn drain_keeps_newest_and_recycles_older_items() {
        let mut ready = VecDeque::from([1_u32, 2, 3]);
        let mut recycled = Vec::new();
        let result = drain_newest(
            || Ok::<_, ()>(ready.pop_front()),
            |item| recycled.push(item),
        );
        assert!(result.is_ok(), "测试闭包不会返回错误");
        assert_eq!(result.ok().flatten(), Some(3));
        assert_eq!(recycled, vec![1, 2]);
    }

    /// 帧池一直有帧时也不能无限排空：循环必须停在 `MAX_DRAIN_FRAMES`。
    #[test]
    fn drain_is_bounded_when_frames_never_stop() {
        let mut produced = 0_usize;
        let mut recycled = Vec::new();
        let result = drain_newest(
            || {
                produced += 1;
                Ok::<_, ()>(Some(produced))
            },
            |item| recycled.push(item),
        );
        assert!(result.is_ok(), "测试闭包不会返回错误");
        assert_eq!(result.ok().flatten(), Some(MAX_DRAIN_FRAMES));
        assert_eq!(produced, MAX_DRAIN_FRAMES);
        assert_eq!(recycled.len(), MAX_DRAIN_FRAMES - 1);
    }

    /// 帧池取空时返回 `None`，且不回收任何东西。
    #[test]
    fn drain_returns_none_when_pool_is_empty() {
        let mut recycled = Vec::new();
        let result = drain_newest(|| Ok::<_, ()>(None::<u32>), |item| recycled.push(item));
        assert!(result.is_ok(), "测试闭包不会返回错误");
        assert!(result.ok().flatten().is_none());
        assert!(recycled.is_empty());
    }

    /// 真正出错时既要向上报错，也要把已经收集到的帧回收掉（否则缓冲永远不归还）。
    #[test]
    fn drain_error_recycles_collected_items_and_propagates() {
        let mut calls = 0_u32;
        let mut recycled = Vec::new();
        let result = drain_newest(
            || {
                calls += 1;
                match calls {
                    1 => Ok::<Option<u32>, &'static str>(Some(7)),
                    _ => Err("boom"),
                }
            },
            |item| recycled.push(item),
        );
        assert_eq!(result, Err("boom"));
        assert_eq!(recycled, vec![7]);
    }

    /// 事件等待时长：受上限截断、按整毫秒向下取整，剩余预算不足 1 ms 返回 `None`
    /// （绝不用 0 调 `WaitForSingleObject`，否则会变成立即返回的忙等）。
    #[test]
    fn event_wait_millis_clamps_and_avoids_zero() {
        assert_eq!(FRAME_EVENT_WAIT_CAP, Duration::from_millis(4));
        // 超过上限：截到上限，不能拖长采集周期。
        assert_eq!(
            event_wait_millis(Duration::from_millis(100), FRAME_EVENT_WAIT_CAP),
            Some(4)
        );
        assert_eq!(
            event_wait_millis(Duration::from_secs(2), FRAME_EVENT_WAIT_CAP),
            Some(4)
        );
        // 恰好等于上限 / 小于上限：按剩余时间等。
        assert_eq!(
            event_wait_millis(Duration::from_millis(4), FRAME_EVENT_WAIT_CAP),
            Some(4)
        );
        assert_eq!(
            event_wait_millis(Duration::from_millis(3), FRAME_EVENT_WAIT_CAP),
            Some(3)
        );
        assert_eq!(
            event_wait_millis(Duration::from_millis(1), FRAME_EVENT_WAIT_CAP),
            Some(1)
        );
        // 亚毫秒向下取整（2.5 ms → 2 ms），不足 1 ms 一律返回 None。
        assert_eq!(
            event_wait_millis(Duration::from_micros(2_500), FRAME_EVENT_WAIT_CAP),
            Some(2)
        );
        assert_eq!(
            event_wait_millis(Duration::from_micros(999), FRAME_EVENT_WAIT_CAP),
            None
        );
        assert_eq!(
            event_wait_millis(Duration::ZERO, FRAME_EVENT_WAIT_CAP),
            None
        );
        // 上限为 0 同样不能退化成忙等。
        assert_eq!(
            event_wait_millis(Duration::from_millis(3), Duration::ZERO),
            None
        );
    }

    /// 真实 Win32 自动复位事件：未置位时等待超时；`SetEvent` 后立刻唤醒；
    /// `ResetEvent` 能清掉尚未被等待消耗的信号。
    #[test]
    fn frame_event_wait_wakes_on_signal_and_resets() {
        let event = FrameEventHandle::create().expect("创建匿名自动复位事件应成功");
        assert_eq!(event.wait(1), WAIT_TIMEOUT, "初始未置位应超时");
        event.signal();
        assert_eq!(event.wait(0), WAIT_OBJECT_0, "置位后应立即返回");
        // 自动复位：上一次等待已消费信号，再次等待应超时。
        assert_eq!(event.wait(1), WAIT_TIMEOUT, "信号被消费后应超时");
        // 显式复位：置位后立刻复位，等待不应被唤醒（避免陈旧信号造成无效唤醒）。
        event.signal();
        event.reset();
        assert_eq!(event.wait(1), WAIT_TIMEOUT, "复位后应超时");
    }

    /// 真机验证：打开 WGC 采集源并采到一帧（走事件等待 + Drop 注销路径）。
    ///
    /// 需要真实显示器与 DWM，默认不跑；真机上用
    /// `cargo test -p rust-tunnel-win-video --lib wgc_capture_produces_frame -- --ignored` 手动运行。
    #[test]
    #[ignore = "真机 WGC 采集测试：需要真实显示器与 DWM，手动 --ignored 运行"]
    fn wgc_capture_produces_frame() {
        use super::super::{enumerate_monitors, open_wgc};
        let monitors = enumerate_monitors().expect("应能枚举到显示器");
        let monitor = monitors.first().expect("至少应有一块显示器");
        let mut source = open_wgc(monitor).expect("WGC 采集源应能打开");
        let frame = source.capture().expect("应能采到一帧");
        assert!(frame.width > 0 && frame.height > 0);
        let expected = usize::try_from(frame.width).expect("宽度应能放进 usize")
            * usize::try_from(frame.height).expect("高度应能放进 usize")
            * 4;
        assert_eq!(frame.bgra.len(), expected);
        // 再采一帧走已注册事件等待路径（首帧之后 timeout 变成 4 ms）。
        let second = source.capture().expect("应能采到第二帧");
        assert_eq!(second.bgra.len(), expected);
    }
}
