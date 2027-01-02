//! 屏幕采集（xcap 回退）、锁屏，以及「帧 → UI 通道」：画面共享槽 [`FrameState`] 与 egui
//! 侧帧接收器 [`GuiFrameSink`]。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

// 补丁相关类型未在 crate 根 re-export（`screen` 是公开模块），直接按模块路径引入。
use rust_tunnel_remote::screen::{CursorShape, DecodedPatch};
use rust_tunnel_remote::{DecodedFrame, DisplayInfo, FrameSink, RemoteError, RemoteResult};
// 只有非 macOS 的 `XcapScreen` 用到这些类型（macOS 走 `mac_capture`）。
#[cfg(not(target_os = "macos"))]
use rust_tunnel_remote::screen::CaptureInfo;
#[cfg(not(target_os = "macos"))]
use rust_tunnel_remote::RawFrame;
#[cfg(not(target_os = "macos"))]
use rust_tunnel_remote::ScreenSource;

use super::nv12_renderer::CompositeFrame;
use super::present_stats;
use super::zero_copy::{self, GpuPresentFrame};

// ── 屏幕采集（xcap，三平台通用）─────────────────────────────────────

/// 基于 `xcap` 的屏幕采集源。
///
/// 只在非 macOS 平台编译：macOS 用 ScreenCaptureKit（`mac_capture`），Windows 用户会话
/// 用 WGC/DXGI（`win_video` 内部把本类型当作 CPU 回退）。
#[cfg(not(target_os = "macos"))]
pub struct XcapScreen;

/// 把 xcap 显示器转成引擎的 [`DisplayInfo`]（字段读取失败时给保守回退值）。
#[cfg(not(target_os = "macos"))]
fn monitor_info(monitor: &xcap::Monitor, fallback_id: u32) -> DisplayInfo {
    DisplayInfo {
        id: monitor.id().unwrap_or(fallback_id),
        width: monitor.width().unwrap_or(0),
        height: monitor.height().unwrap_or(0),
        name: monitor
            .name()
            .unwrap_or_else(|_| format!("显示器 {fallback_id}")),
        primary: monitor.is_primary().unwrap_or(false),
    }
}

#[cfg(not(target_os = "macos"))]
impl ScreenSource for XcapScreen {
    /// 统计角标里的采集方式：xcap（CPU 截屏，非 macOS 平台通用）。
    ///
    /// 其余字段保持默认——xcap 没有 GPU 零拷贝、没有可枚举的适配器，也没有源内计数器；
    /// Windows 用户会话的硬件采集走 `win_video::WinVideoScreen`，那份 `capture_info` 会填全。
    fn capture_info(&self) -> CaptureInfo {
        CaptureInfo {
            backend: "xcap".to_owned(),
            ..CaptureInfo::default()
        }
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        xcap::Monitor::all().map_or_else(
            |_| Vec::new(),
            |monitors| {
                monitors
                    .iter()
                    .enumerate()
                    .map(|(idx, monitor)| monitor_info(monitor, u32::try_from(idx).unwrap_or(0)))
                    .collect()
            },
        )
    }

    fn capture(&self, display: u32) -> RemoteResult<RawFrame> {
        let monitors = xcap::Monitor::all()
            .map_err(|e| RemoteError::Platform(format!("枚举显示器失败: {e}")))?;
        let monitor = monitors
            .iter()
            .find(|m| m.id().ok() == Some(display))
            .or_else(|| monitors.first())
            .ok_or_else(|| RemoteError::Platform("无可用显示器".to_owned()))?;
        let image = monitor
            .capture_image()
            .map_err(|e| RemoteError::Platform(format!("截屏失败: {e}")))?;
        Ok(RawFrame {
            display,
            width: image.width(),
            height: image.height(),
            rgba: image.into_raw(),
            gpu: None,
            changed: true,
            // CPU 截屏没有像素级变化信号，面积按满帧处理（不压制码率）。
            changed_permille: 1000,
        })
    }
}

// ── 锁屏（三平台，与 enigo 无关）────────────────────────────────────

/// 锁定本机屏幕（被控端 [`rust_tunnel_remote::InputSink::lock_screen`] 的平台实现）。
///
/// **不依赖 `enigo`**：锁屏与输入注入无关，macOS 上即便没授予「辅助功能」权限、注入器
/// 初始化失败，锁屏仍应可用。
pub(crate) fn lock_platform_screen() -> RemoteResult<()> {
    #[cfg(target_os = "windows")]
    {
        // SAFETY: `LockWorkStation` 无参数、不读写调用方的内存；失败信息经 `GetLastError`
        // 反映，这里用 `last_os_error` 取回。它作用于**进程所在的交互式会话**，不要求
        // 调用方切换/挂载桌面（实例模式在 SYSTEM 下同样可用）。
        if unsafe { windows_sys::Win32::System::Shutdown::LockWorkStation() } == 0 {
            return Err(RemoteError::Platform(format!(
                "调用 LockWorkStation 失败: {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        // 优先用系统自带的 `CGSession -suspend`（同步、无额外依赖）；失败时如实报错让 UI
        // 显示，不做静默降级。
        let status = std::process::Command::new(
            "/System/Library/CoreServices/Menu Extras/User.menu/Contents/Resources/CGSession",
        )
        .arg("-suspend")
        .status()
        .map_err(|err| RemoteError::Platform(format!("执行 CGSession 失败: {err}")))?;
        if !status.success() {
            return Err(RemoteError::Platform(format!(
                "CGSession -suspend 退出码非零: {status}"
            )));
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        // 依次尝试 systemd（loginctl）与 X11 时代的 xdg-screensaver；成功即返回。
        let mut last_error =
            String::from("没有可用的锁屏命令（已尝试 loginctl 与 xdg-screensaver）");
        for (program, args) in [
            ("loginctl", &["lock-session"][..]),
            ("xdg-screensaver", &["lock"][..]),
        ] {
            match std::process::Command::new(program).args(args).status() {
                Ok(status) if status.success() => return Ok(()),
                Ok(status) => last_error = format!("{program} 退出码非零: {status}"),
                Err(err) => last_error = format!("执行 {program} 失败: {err}"),
            }
        }
        Err(RemoteError::Platform(format!("锁定屏幕失败：{last_error}")))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Err(RemoteError::Platform("本平台不支持锁定屏幕".to_owned()))
    }
}

/// 查询所有显示器在虚拟桌面中的原点。
pub(super) fn query_origins() -> Vec<(u32, i32, i32)> {
    xcap::Monitor::all().map_or_else(
        |_| Vec::new(),
        |monitors| {
            monitors
                .iter()
                .filter_map(|m| Some((m.id().ok()?, m.x().ok()?, m.y().ok()?)))
                .collect()
        },
    )
}

// ── 帧 → UI 通道 ────────────────────────────────────────────────────

/// 引擎侧 [`FrameSink`] 与 UI 共享的画面槽。
#[derive(Default)]
pub struct FrameState {
    /// 最新一帧 **RGBA** 画面（VP9 数据面）。NV12 帧不在这里——它们整块移进 [`Self::composite`]，
    /// UI 侧经共享 `Arc` 直接交给渲染线程，不再「`composite` 一份 + `latest` 一份」。
    pub latest: Option<DecodedFrame>,
    /// 与渲染线程共享的持久 NV12 合成帧（编码尺寸）。
    ///
    /// 全帧到达时**换一个新实例**（帧数据 move 进去，不 clone）；补丁到达时在同一块缓冲上原地
    /// 覆写并累积脏矩形。渲染线程经 [`CompositeFrame::take_upload`] 取走脏矩形、只上传这些区域，
    /// 因此补丁路径既没有整帧 clone、也没有整帧上传。VP9/RGBA 帧到达时清空（补丁模式是
    /// H.264-only）。
    pub(super) composite: Option<Arc<CompositeFrame>>,
    /// 最新一帧**零拷贝 GPU 共享帧**（H.264/H.265 `GpuShared` 解码 → `ZeroCopyCallback` 上屏）。
    ///
    /// 与 `composite` / `latest` 三者互斥：任一到达都会清掉另外两者。`upload()` 把它取走包成
    /// `FramePaint::Gpu`；被新帧替换 / 会话复位时由 sink 或 `upload()` 补发 release 信号。
    pub(super) gpu: Option<Arc<GpuPresentFrame>>,
    /// 显示器列表（会话建立时下发一次）。
    pub displays: Vec<DisplayInfo>,
    /// 会话关闭原因（UI 取走即清）。
    pub closed: Option<String>,
    /// 最近收到的对端剪贴板文本（UI 取走即清）。
    pub clipboard_in: Option<String>,
    /// 累计到达的画面帧数。UI 侧按秒差分算出帧率。
    ///
    /// 放在这里而不是引擎另开计数：帧到达本就要进这把锁，顺手自增是零成本；另开结构反而要再
    /// 同步一次。计数器会回绕（`u32`），UI 用 `wrapping_sub` 取差。
    pub frame_count: u32,
    /// 最近一次画面**到达**（[`GuiFrameSink::on_frame`] / [`GuiFrameSink::on_patch`] 写入共享槽）
    /// 的时刻。
    ///
    /// 诊断用：`upload()` 在下一帧重绘时用它算「到达 → 上屏」的调度延迟（见
    /// [`rust_tunnel_remote::latency`] 的 `Stage::Present`）。`None` = 本次会话还没有画面。
    pub arrived_at: Option<std::time::Instant>,
    /// 本会话累计**上屏**的补丁批数（与 `frame_count` 同款：UI 按秒差分即得到补丁速率）。
    ///
    /// 只有成功应用到合成帧的批次才计数；因无基底/尺寸不符/矩形非法被整批丢弃的不算。
    pub patch_count: u32,
    /// 最近一次**成功上屏**的画面（全帧或补丁）的**被控端采集时刻**（µs，被控端单调时钟）。
    ///
    /// UI 用它配合 [`RemoteUiState::clock_offset_us`] 与 `clock::now_us()` 算「采集 → 上屏」的
    /// 端到端延迟（协议 v8）。`None` = 还没有画面，或对端没带时间戳（旧协议/降级路径）。
    pub last_capture_ts_us: Option<u64>,
    /// 远端当前的光标形状（协议 v9；`None` = 还没收到 / 对端平台不支持）。
    ///
    /// 只有**完全控制**模式会把它映射成 egui 光标图标（见 [`crate::remote::RemoteView::capture_input`]）；
    /// [`CursorShape::Hidden`] 与 [`CursorShape::Unknown`] 都显示默认箭头。
    pub cursor_shape: Option<CursorShape>,
}

/// 把线上的采集时刻转成「可信时间戳」：`0` 是对端未填的哨兵，按未知处理。
pub(super) fn capture_timestamp(capture_ts_us: u64) -> Option<u64> {
    (capture_ts_us > 0).then_some(capture_ts_us)
}

/// [`FrameSink`] 的 egui 实现：把帧塞进共享槽并唤醒 UI 重绘。
///
/// **在引擎的运行时线程被调用**，故只做加锁写入 + `request_repaint`，不做任何解码/缩放。
///
/// **重绘必须指定 viewport**：远程会话窗口是 **deferred viewport**，与根窗口分别调度；从后台
/// 线程调 `Context::request_repaint()` 时 viewport 栈是空的，会落到 `ViewportId::ROOT`，只重绘
/// 根窗口——这正是「收到的帧率正常、画面却只有个位数帧」的原因。因此帧通道必须
/// `request_repaint_of(会话 viewport)`；`embed_viewports()`（后端不能开原生多窗口）时内容其实
/// 嵌在根窗口里，才退回 `ViewportId::ROOT`。不要改回 `request_repaint()`。
pub struct GuiFrameSink {
    /// 与 [`crate::remote::RemoteView`] 共享的画面槽。
    pub(super) shared: Arc<Mutex<FrameState>>,
    /// egui 上下文（唤醒重绘）。
    pub(super) ctx: egui::Context,
    /// 帧到达要唤醒的 viewport（见上面所有 `request_repaint_of` 的说明）。
    pub(super) viewport: egui::ViewportId,
    /// 「会话窗口当前打开」的唤醒闸门，与 [`crate::remote::RemoteView::window_open`] 同源（无锁，供引擎线程读）。
    ///
    /// 关窗后父窗口不再注册该 viewport，egui 会把它从 `viewports` 里删掉；此时再调
    /// `request_repaint_of(已删除的 viewport)` 会让 egui 每帧 `viewports.entry(id).or_default()`
    /// 重建一个僵尸 `ViewportState`、拿全局 Context 写锁并回调 eframe 唤醒事件循环（映射到已
    /// 销毁的窗口，白忙一场），还会和 UI 线程争锁。故窗口关闭期间帧通道不再唤醒会话视口。
    pub(super) wakeup: Arc<AtomicBool>,
}

impl GuiFrameSink {
    /// 唤醒会话视口重绘；窗口已关闭时跳过（见 [`Self::wakeup`]）。
    fn wake(&self) {
        if self.wakeup.load(Ordering::Relaxed) {
            self.ctx.request_repaint_of(self.viewport);
        }
    }

    /// 零拷贝占位帧到达：从收件箱取出对应 GPU 帧放进共享槽并唤醒重绘。
    ///
    /// - 收件箱为空（会话复位后的残留占位帧 / 解码器没走 `GpuShared`）→ 丢弃并保留上一帧；
    /// - 零拷贝上屏已失败锁存 → 立刻补发 release（不呈现），解码器下一帧退回紧包 NV12；
    /// - 共享槽里原有的待呈现 GPU 帧（`upload()` 还没取走、也没画过）被替换时立刻补发 release。
    fn on_surface_frame(&self, capture_ts: Option<u64>, decoder: u64) {
        // 多会话并流：只认领**本会话解码器**产出的那一帧（全局 FIFO 会取到别的会话的画面）。
        let Some(entry) = zero_copy::pop_for_decoder(decoder) else {
            tracing::debug!(
                decoder,
                "收到零拷贝占位帧但收件箱里没有本解码器的帧（会话已复位或未启用），保留上一帧"
            );
            return;
        };
        let present = Arc::new(GpuPresentFrame::new(entry));
        if !zero_copy::present_enabled() {
            zero_copy::release_present(&present);
            return;
        }
        let mut replaced: Option<Arc<GpuPresentFrame>> = None;
        let accepted = if let Ok(mut guard) = self.shared.lock() {
            replaced = guard.gpu.replace(Arc::clone(&present));
            guard.composite = None;
            guard.latest = None;
            guard.last_capture_ts_us = capture_ts;
            guard.frame_count = guard.frame_count.wrapping_add(1);
            guard.arrived_at = Some(std::time::Instant::now());
            true
        } else {
            false
        };
        if !accepted {
            // 共享槽锁中毒：本帧不呈现，仍要交还 release（不能卡住解码器 slot 环）。
            zero_copy::release_present(&present);
            return;
        }
        if let Some(old) = replaced {
            zero_copy::release_present(&old);
        }
        // 埋点：与 NV12 路径同一口径（`ZeroCopyCallback::paint` 采样时按到达时刻算 present_ms）。
        present_stats::note_arrival();
        self.wake();
    }
}

impl FrameSink for GuiFrameSink {
    fn on_displays(&self, displays: Vec<DisplayInfo>) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.displays = displays;
        }
        self.wake();
    }

    fn on_frame(&self, mut frame: DecodedFrame) {
        // 窗口隐藏/关闭（唤醒闸门关闭）期间：整帧直接丢弃，不组装合成缓冲、不写共享槽。
        // 零拷贝占位帧例外——必须把收件箱里对应的 GPU 帧取出并立刻归还渲染信用（同
        // `on_frame_stale`），否则解码器 slot 环复用时的等待会卡死。
        if !self.wakeup.load(Ordering::Relaxed) {
            if frame.is_surface_frame() {
                if let Some(entry) = zero_copy::pop_for_decoder(frame.surface_id) {
                    zero_copy::release_gpu(&entry.gpu);
                }
            }
            return;
        }
        // 采集时刻与被控端时钟（协议 v8）；`on_frame` 之后 `frame` 的其余字段会 move 进合成缓冲，
        // 故先取出。`0` 表示对端未填，按未知处理。
        let capture_ts = capture_timestamp(frame.capture_ts_us);
        // ① 零拷贝占位帧（`is_surface_frame`：`rgba` 空、`nv12` 为 `None`）：像素在解码器的 GPU
        // 共享纹理里，收件箱里有对应帧。取出来交给渲染回调零拷贝上屏；被替换的旧待呈现帧立刻释放。
        if frame.is_surface_frame() {
            self.on_surface_frame(capture_ts, frame.surface_id);
            return;
        }
        // 把 NV12 **移出**帧（不 clone），整块交给共享合成缓冲。
        let nv12 = frame.nv12.take();
        let mut nv12_arrived = false;
        let mut replaced_gpu = None;
        if let Ok(mut guard) = self.shared.lock() {
            // 画面类型切换（GPU 帧 → NV12/RGBA）：待呈现的 GPU 帧没被 `upload()` 取走、也没画过，
            // 立刻补发 release（锁外释放，避免持锁调用 D3D12）。
            replaced_gpu = guard.gpu.take();
            if let Some(nv12) = nv12 {
                // 持久合成帧随全帧**换新实例**（数据 move 进去，零拷贝）。VP9/RGBA 帧
                // （`nv12 == None`）清空它——补丁模式是 H.264-only，RGBA 帧没有 NV12 基底。
                if let Some(composite) = CompositeFrame::new(frame.width, frame.height, nv12) {
                    guard.composite = Some(Arc::new(composite));
                    guard.latest = None;
                    guard.last_capture_ts_us = capture_ts;
                    nv12_arrived = true;
                } else {
                    tracing::warn!(
                        width = frame.width,
                        height = frame.height,
                        "NV12 帧尺寸/平面长度不自洽，丢弃整帧"
                    );
                }
            } else {
                guard.composite = None;
                guard.latest = Some(frame);
                guard.last_capture_ts_us = capture_ts;
            }
            guard.frame_count = guard.frame_count.wrapping_add(1);
            guard.arrived_at = Some(std::time::Instant::now());
        }
        if let Some(old) = replaced_gpu {
            zero_copy::release_present(&old);
        }
        // 埋点：只记 NV12 合成路径（`Nv12Callback::paint` 采样时按同一序号去重；RGBA/VP9 帧
        // 走 egui 纹理通道，不在 GPU 回调里上屏）。
        if nv12_arrived {
            present_stats::note_arrival();
        }
        self.wake();
    }

    /// 一帧已解码但已被更新载荷取代的迟到帧：**不上屏**。
    ///
    /// 现行引擎已改为每解出一帧都走 [`Self::on_frame`]（按积压隐藏会整段冻结屏幕，见
    /// `crates/remote/src/controller.rs` 的 `DECODE_QUEUE` 说明）；渲染侧按自身节拍取最新帧
    /// 自然合并过期帧。保留此覆写以防未来/其他调用方仍按「迟到」标注——那时直接丢弃即可：
    /// 不更新 `arrived_at` / `frame_count`，不唤醒重绘。
    ///
    /// **零拷贝占位帧例外**：控制器因呈现节流跳过它时会走这里（`is_surface_frame` 的约定语义是
    /// 「解码输出要交还渲染侧消费并归还信用」）。必须把收件箱里对应的 GPU 帧取出来并**立即补发
    /// release 信号**——否则解码器 3 个 slot 环复用时的 GPU 侧 `Wait` 会卡死。
    fn on_frame_stale(&self, frame: DecodedFrame) {
        if frame.is_surface_frame() {
            if let Some(entry) = zero_copy::pop_for_decoder(frame.surface_id) {
                zero_copy::release_gpu(&entry.gpu);
            }
        }
    }

    /// 一批脏矩形补丁：**原地**拼进共享合成帧，并登记脏区供渲染侧增量上传。
    ///
    /// 没有基底（还没收到全帧）、尺寸与基底不符、或任一矩形非法时整批丢弃：缓冲一个字节都不改
    /// （批次层先逐块校验、全部合法才写，不需要克隆整帧做回滚副本），保持上一次完整画面，等引擎
    /// 请求回来的全帧（解码任务在丢弃补丁前已经请求关键帧）。
    fn on_patch(&self, patch: DecodedPatch) {
        // 窗口隐藏/关闭期间不再把补丁 memcpy 进合成帧（窗口重开时控制器会请求关键帧整帧重建）。
        if !self.wakeup.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut guard) = self.shared.lock() else {
            return;
        };
        // 克隆 `Arc`（指针级）后立刻放掉 FrameState 的锁：补丁应用只需合成帧自己的锁。
        let Some(composite) = guard.composite.clone() else {
            tracing::debug!(
                display = patch.display,
                width = patch.width,
                height = patch.height,
                rects = patch.rects.len(),
                "补丁没有可用基底，整批丢弃"
            );
            return;
        };
        if composite.dims() != (patch.width, patch.height) {
            tracing::debug!(
                display = patch.display,
                width = patch.width,
                height = patch.height,
                frame = ?composite.dims(),
                rects = patch.rects.len(),
                "补丁尺寸与合成帧不符，整批丢弃"
            );
            return;
        }
        if !composite.apply_patches(&patch.rects) {
            tracing::debug!(
                display = patch.display,
                width = patch.width,
                height = patch.height,
                rects = patch.rects.len(),
                "补丁矩形非法，整批丢弃"
            );
            return;
        }
        guard.patch_count = guard.patch_count.wrapping_add(1);
        guard.arrived_at = Some(std::time::Instant::now());
        guard.last_capture_ts_us = capture_timestamp(patch.capture_ts_us);
        drop(guard);
        // 埋点：补丁批已原子拼进合成帧，按「一次新画面到达」计入帧节奏统计（见
        // `present_stats`：两次 GPU `paint` 之间的多批补丁会被合并成一次上屏采样）。
        present_stats::note_arrival();
        self.wake();
    }

    fn on_clipboard(&self, text: String) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.clipboard_in = Some(text);
        }
        self.wake();
    }

    /// 远端光标形状变化。
    ///
    /// 与画面帧同一个共享槽 + 同一个 viewport 唤醒（**必须** `request_repaint_of`，理由同
    /// [`Self::on_frame`]）：鼠标不动、只有远端光标形状变化时，UI 也要重绘才能立刻换图标。
    fn on_cursor(&self, shape: CursorShape) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.cursor_shape = Some(shape);
        }
        self.wake();
    }

    fn on_closed(&self, reason: String) {
        let mut old_gpu = None;
        if let Ok(mut guard) = self.shared.lock() {
            guard.closed = Some(reason);
            // 画面状态全部作废：重连/新会话必须从新到帧重新开始，不能残留旧帧。
            guard.composite = None;
            guard.latest = None;
            // 待呈现的零拷贝 GPU 帧同样作废（锁外补发 release）。
            old_gpu = guard.gpu.take();
        }
        if let Some(old) = old_gpu {
            zero_copy::release_present(&old);
        }
        // 会话窗口要显示「已结束」，根窗口也要更新会话状态（否则它只在 300/600 ms 的定时里刷）。
        self.wake();
        self.ctx.request_repaint_of(egui::ViewportId::ROOT);
    }
}
