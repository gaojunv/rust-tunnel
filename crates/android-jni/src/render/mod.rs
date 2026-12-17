//! 渲染线程：EGL/GLES 上屏，帧/补丁队列**绝不阻塞**引擎。
//!
//! 分工：
//! - `FrameSink::on_frame` / `FrameSink::on_patch`（引擎运行时线程）只把消息推进
//!   **单一有界 FIFO**（[`crate::queue::BoundedQueue`]），整帧满则丢最旧、补丁满则丢最旧并
//!   记 warning，绝不阻塞；
//! - `nativeSetSurface`（JNI 线程）只推一条 [`RenderMsg::SetSurface`]，
//!   **不在 JNI 线程上碰任何 EGL 调用**（EGL 句柄与 GL 上下文都是线程绑定状态）；
//! - 本模块的专用线程独占 `EGLDisplay`/`EGLContext`/`EGLSurface`/`glow::Context`，并负责
//!   创建/消费**解码输出** `SurfaceTexture`（与显示 Surface 解耦：旋转/退后台不重建解码器）。
//!
//! 队列里只有整帧与补丁受容量约束；surface 设置/清除与关闭消息**永不丢弃**（丢帧只影响
//! 画面新旧，丢 surface 消息会让渲染目标错乱）。
//!
//! # 三条渲染路径
//!
//! - **Surface 整帧**（H.264/H.265 硬解默认）：解码帧直接排进 `SurfaceTexture`，渲染线程
//!   `updateTexImage()` 后 OES 直贴上屏（零额外 GPU pass）；收到脏矩形补丁时先把 OES 整张
//!   快照进持久 `GL_RGBA8` **合成纹理**，之后补丁由 CPU 转 RGBA 后 `glTexSubImage2D` 覆写。
//!   整帧消息只携带几何与代数（`gen`），没有像素；
//! - **NV12 整帧**（H.264/H.265 硬解 ByteBuffer 回退）：整帧替换持久合成缓冲（Y `GL_R8` +
//!   UV `GL_RG8`），补丁用 `glTexSubImage2D` 只覆写矩形区域，随后按 BT.709 limited 上屏；
//! - **RGBA 整帧**（VP9 软解）：上传一张 `GL_RGBA8` 纹理，原样贴屏。
//!
//! 补丁**严格应用在上一次整帧之上**：引擎保证 `on_frame`/`on_patch` 同序，队列也保持 FIFO；
//! Surface 管线用帧代数（`gen`）校验基底（[`RenderHandle::push_frame`] 取号、
//! [`RenderHandle::push_patch`] 记下 `base_gen`），过期补丁静默丢、无基底的补丁告警丢；
//! CPU 管线沿用「没有基底帧或尺寸不符时丢弃并记 warning」。

mod egl;
mod gl;
pub(crate) mod surface_tex;

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use ndk::native_window::NativeWindow;
use rust_tunnel_android_video::DecoderSurface;
use rust_tunnel_controller_core::DecodedPatch;
use rust_tunnel_remote::DecodedFrame;

use crate::bridge::JniBridge;
use crate::geometry::contain_rect;
use crate::queue::{BoundedQueue, MsgKind, PushOutcome, QueuedMsg};
use surface_tex::JniSurfaceTexture;

/// 最近一帧「解码完成（投递给 sink）→ `eglSwapBuffers` 返回」的耗时（微秒；0 = 尚无样本）。
///
/// 现有 `e2e_ms` 只到「解码完成」；从解码完成到真正上屏还有 updateTexImage + 绘制 + swap
/// （60 Hz 下可能再跨 1–2 个 vsync = 17–33 ms）。这个读数由渲染线程在 swap 后写入，经
/// 状态 JSON 的 `present_ms` 暴露，用来确认剩余延迟到底在显示管线还是链路。
static LAST_PRESENT_US: AtomicU32 = AtomicU32::new(0);

/// 最近一次上屏耗时（微秒；见 [`LAST_PRESENT_US`]）。
pub(crate) fn last_present_us() -> u32 {
    LAST_PRESENT_US.load(Ordering::Relaxed)
}

/// 新会话开始时清掉上一场的上屏读数（避免未出帧前显示旧值）。
pub(crate) fn reset_present() {
    LAST_PRESENT_US.store(0, Ordering::Relaxed);
}

/// 记录一帧/一批补丁「投递给 sink → `eglSwapBuffers` 返回」的耗时。
fn record_present(decode_done_us: u64) {
    let present_us = rust_tunnel_remote::clock::now_us().saturating_sub(decode_done_us);
    LAST_PRESENT_US.store(
        u32::try_from(present_us).unwrap_or(u32::MAX),
        Ordering::Relaxed,
    );
}

/// 整帧队列上限（契约 §6）。
///
/// 16 帧在 60 fps 下约 270 ms：渲染线程偶尔被驱动/合成器卡住时仍能平滑追上，又不会让
/// 内存无限增长（4K NV12 一帧约 12.4 MB，16 帧即约 200 MB 上限）。Surface 路径下帧消息
/// 只是占位（无像素），且信用初值 1 保证在途帧至多一条（D7：上限保持不变）。
const MAX_QUEUED_FRAMES: usize = 16;

/// 补丁队列上限。
///
/// 补丁要比整帧少受淘汰（它们必须叠进持久帧缓冲），但渲染线程停摆时也不能无限堆积：
/// 触到上限丢最旧并记 warning（画面会短暂缺块，下一个整帧自愈）。
const MAX_QUEUED_PATCHES: usize = 32;

/// 发给渲染线程的一条消息。
pub(crate) enum RenderMsg {
    /// 设置/清除渲染目标（`None` = `nativeSetSurface(null)` 或窗口销毁）。
    SetSurface(Option<NativeWindow>),
    /// 会话切换/结束：作废旧画面状态、冲掉解码输出残留并把窗口清黑。
    ResetSession,
    /// 一帧 Surface 整帧（硬解帧已在 OES 纹理里，这里只带几何与代数）。
    SurfaceFrame {
        /// 编码宽度（像素）。
        width: u32,
        /// 编码高度（像素）。
        height: u32,
        /// 帧代数：`push_frame` 取号时分配的单调递增整数（从 1 开始）。
        gen: u64,
        /// 是否呈现：`false` = 迟到帧，只 `updateTexImage` + 归还渲染信用，不 draw/swap。
        fresh: bool,
        /// 引擎投递该帧的时刻（本进程单调时钟微秒）：swap 后据此算上屏耗时 `present_us`。
        decode_done_us: u64,
    },
    /// 一帧已解码的 RGBA 整帧（VP9）。
    FullRgba {
        /// 解码结果。
        frame: Box<DecodedFrame>,
        /// 引擎投递给 sink 的时刻（微秒）；上屏耗时 `present_us` 的起点。
        decode_done_us: u64,
    },
    /// 一帧已解码的 NV12 整帧（H.264/H.265 回退通路）。
    FullNv12 {
        /// 解码结果。
        frame: Box<DecodedFrame>,
        /// 引擎投递给 sink 的时刻（微秒）。
        decode_done_us: u64,
    },
    /// 一批脏矩形补丁（协议 v6 `RegionUpdate`，已解压为 NV12）。
    Patch {
        /// 该批补丁所依赖的整帧代数（`push_patch` 时 `frame_gen` 的当前值）。
        base_gen: u64,
        /// 补丁本体。
        patch: Box<DecodedPatch>,
        /// 引擎投递给 sink 的时刻（微秒）。
        decode_done_us: u64,
    },
    /// 退出渲染线程并释放全部 EGL/GL 资源。
    Shutdown,
}

impl QueuedMsg for RenderMsg {
    fn kind(&self) -> MsgKind {
        match self {
            Self::SetSurface(_) | Self::ResetSession | Self::Shutdown => MsgKind::Control,
            Self::SurfaceFrame { .. } | Self::FullRgba { .. } | Self::FullNv12 { .. } => {
                MsgKind::Frame
            }
            Self::Patch { .. } => MsgKind::Patch,
        }
    }
}

/// 队列 + 条件变量。
struct RenderQueue {
    /// 共享队列（容量/淘汰策略在 [`BoundedQueue`] 里，主机可单测）。
    state: Mutex<BoundedQueue<RenderMsg>>,
    /// 有新消息或已关闭时唤醒渲染线程。
    ready: Condvar,
}

impl RenderQueue {
    /// 新建空队列。
    fn new() -> Self {
        Self {
            state: Mutex::new(BoundedQueue::new(MAX_QUEUED_FRAMES, MAX_QUEUED_PATCHES)),
            ready: Condvar::new(),
        }
    }

    /// 加锁（中毒时取回内层数据：渲染线程的 panic 不应让引擎侧的投递失败）。
    fn lock(&self) -> MutexGuard<'_, BoundedQueue<RenderMsg>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 投递一条消息并记录被淘汰的旧消息（本调用不阻塞）。
    fn push(&self, msg: RenderMsg) {
        let PushOutcome { accepted, evicted } = self.lock().push(msg);
        for dropped in &evicted {
            log_evicted(dropped);
        }
        if !accepted {
            tracing::trace!("渲染队列已关闭，丢弃消息");
            return;
        }
        self.ready.notify_one();
    }

    /// 取一条消息；队列空且未关闭时阻塞等待。返回 `None` 表示队列已关闭且耗尽。
    fn pop(&self) -> Option<RenderMsg> {
        let mut guard = self.lock();
        loop {
            if let Some(msg) = guard.pop_front() {
                return Some(msg);
            }
            if guard.is_closed() {
                return None;
            }
            guard = self
                .ready
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// 会话切换：丢弃所有未处理的画帧/补丁，再排队一条 `ResetSession`。
    fn reset_session(&self) {
        let mut guard = self.lock();
        guard.discard_media();
        let PushOutcome { accepted, .. } = guard.push(RenderMsg::ResetSession);
        drop(guard);
        if accepted {
            self.ready.notify_one();
        }
    }

    /// 关闭队列并唤醒渲染线程。
    fn close(&self) {
        self.lock().close();
        self.ready.notify_all();
    }
}

/// 记录一条被队列淘汰的消息。
///
/// 补丁丢失会让画面短暂缺块（下一个整帧自愈），所以要能看见；整帧只有新旧之别，降为 trace。
fn log_evicted(msg: &RenderMsg) {
    match msg {
        RenderMsg::FullRgba { frame, .. } | RenderMsg::FullNv12 { frame, .. } => {
            tracing::trace!(
                "渲染队列已满，丢弃旧整帧 seq={}（{}x{}）",
                frame.seq,
                frame.width,
                frame.height
            );
        }
        RenderMsg::SurfaceFrame {
            width, height, gen, ..
        } => {
            tracing::trace!("渲染队列已满，丢弃旧 Surface 整帧 gen={gen}（{width}x{height}）");
        }
        RenderMsg::Patch { patch, .. } => {
            tracing::warn!(
                "渲染队列补丁积压，丢弃最旧补丁（{} 个矩形，目标 {}x{}）",
                patch.rects.len(),
                patch.width,
                patch.height
            );
        }
        RenderMsg::SetSurface(_) | RenderMsg::ResetSession | RenderMsg::Shutdown => {
            tracing::warn!("渲染队列丢了控制消息（不应发生：控制消息不参与容量限制）");
        }
    }
}

/// 渲染线程的投递句柄（廉价克隆，可跨线程）。
#[derive(Clone)]
pub(crate) struct RenderHandle {
    /// 共享队列。
    queue: Arc<RenderQueue>,
    /// Surface 帧代数：`push_frame` 取号（`fetch_add(1) + 1`），`push_patch` 读取基底代数。
    ///
    /// `push_frame`/`push_patch` 由引擎 `decode_loop` 同一线程串行调用，故 `base_gen` 精确
    /// 等于「紧邻其前交付的整帧」的代数（D4）；用 `Arc<AtomicU64>` 以便句柄克隆共享。
    frame_gen: Arc<AtomicU64>,
}

impl RenderHandle {
    /// 设置渲染目标；`None` 表示清除（Surface 被销毁/退后台）。
    pub(crate) fn set_surface(&self, window: Option<NativeWindow>) {
        self.queue.push(RenderMsg::SetSurface(window));
    }

    /// 会话切换/结束：清掉上一场残留的队列帧与渲染状态，并把画面清黑。
    pub(crate) fn reset_session(&self) {
        self.frame_gen.store(0, Ordering::Release);
        self.queue.reset_session();
    }

    /// 投递一帧整帧（队列满时丢最旧帧，不阻塞）。
    ///
    /// 零拷贝占位帧（[`DecodedFrame::is_surface_frame`]）分配一个新的帧代数，转成不带像素的
    /// [`RenderMsg::SurfaceFrame`]；否则按 `nv12` 字段选择 NV12 / RGBA 回退路径。
    pub(crate) fn push_frame(&self, frame: DecodedFrame) {
        let decode_done_us = rust_tunnel_remote::clock::now_us();
        let msg = if frame.is_surface_frame() {
            let gen = self.frame_gen.fetch_add(1, Ordering::AcqRel) + 1;
            RenderMsg::SurfaceFrame {
                width: frame.width,
                height: frame.height,
                gen,
                fresh: true,
                decode_done_us,
            }
        } else if frame.nv12.is_some() {
            RenderMsg::FullNv12 {
                frame: Box::new(frame),
                decode_done_us,
            }
        } else {
            RenderMsg::FullRgba {
                frame: Box::new(frame),
                decode_done_us,
            }
        };
        self.queue.push(msg);
    }

    /// 投递一帧**迟到**整帧（已被更新载荷取代；见 `FrameSink::on_frame_stale`）。
    ///
    /// - Surface 占位帧：入队一条 `fresh: false` 的 [`RenderMsg::SurfaceFrame`]，渲染线程只
    ///   `updateTexImage` 取走解码输出并归还渲染信用，不 draw/swap（不推进 `current_gen`，
    ///   后续补丁的基底校验自然失配丢弃，不会把旧补丁盖到新画面上）；
    /// - CPU 整帧（NV12/RGBA 回退）：解码结果只存在这一帧消息里，不呈现即直接丢弃，
    ///   省掉上传/合成。
    pub(crate) fn push_frame_stale(&self, frame: DecodedFrame) {
        if frame.is_surface_frame() {
            let gen = self.frame_gen.fetch_add(1, Ordering::AcqRel) + 1;
            self.queue.push(RenderMsg::SurfaceFrame {
                width: frame.width,
                height: frame.height,
                gen,
                fresh: false,
                decode_done_us: rust_tunnel_remote::clock::now_us(),
            });
        }
    }

    /// 投递一批补丁（与整帧同一条 FIFO，保持引擎侧的顺序；不阻塞）。
    ///
    /// 记下发送时刻的帧代数作为 `base_gen`：渲染线程只在 `base_gen == current_gen` 时应用。
    pub(crate) fn push_patch(&self, patch: DecodedPatch) {
        let base_gen = self.frame_gen.load(Ordering::Acquire);
        self.queue.push(RenderMsg::Patch {
            base_gen,
            patch: Box::new(patch),
            decode_done_us: rust_tunnel_remote::clock::now_us(),
        });
    }

    /// 请求渲染线程退出并释放 EGL/GL 资源。
    pub(crate) fn shutdown(&self) {
        self.queue.push(RenderMsg::Shutdown);
    }

    /// 关闭队列（投递端随后一律被丢弃）。
    pub(crate) fn close(&self) {
        self.queue.close();
    }
}

/// 启动渲染线程。
///
/// `slot` 是解码输出 Surface 槽位（渲染线程装入 `SurfaceTexture` 的窗口并管理渲染信用）；
/// `bridge` 提供 `JavaVM`（创建/消费/释放 `SurfaceTexture` 需要 JNI）。
///
/// # Errors
///
/// 线程创建失败（资源不足）时返回 `std::io::Error`。
pub(crate) fn spawn(
    slot: Arc<DecoderSurface>,
    bridge: Arc<JniBridge>,
) -> std::io::Result<(RenderHandle, JoinHandle<()>)> {
    let queue = Arc::new(RenderQueue::new());
    let thread_queue = Arc::clone(&queue);
    let join = std::thread::Builder::new()
        .name("rt-render".to_owned())
        .spawn(move || run(&thread_queue, slot, bridge))?;
    Ok((
        RenderHandle {
            queue,
            frame_gen: Arc::new(AtomicU64::new(0)),
        },
        join,
    ))
}

/// 渲染线程主循环：取消息 → 处理，直到 `Shutdown` 或队列关闭。
fn run(queue: &RenderQueue, slot: Arc<DecoderSurface>, bridge: Arc<JniBridge>) {
    // 本线程要经 JNI 调 SurfaceTexture（updateTexImage/getTransformMatrix/release/setDefaultBufferSize），
    // 启动时一次性永久 attach（之后 `JavaVM::get_env` 即可拿到当前线程的 JNIEnv）。
    if let Err(err) = bridge.vm().attach_current_thread_permanently() {
        tracing::warn!(
            "渲染线程附加到 JVM 失败（Surface 硬解输出不可用，将回退 ByteBuffer）：{err}"
        );
    }
    let mut renderer = Renderer::new(slot, bridge);
    tracing::info!("渲染线程已启动");
    while let Some(msg) = queue.pop() {
        // 每轮消息前处理解码输出杂务：应用待生效的默认缓冲尺寸、回收已无租约的旧 SurfaceTexture。
        renderer.poll_decoder_housekeeping();
        match msg {
            RenderMsg::SetSurface(window) => renderer.set_surface(window),
            RenderMsg::ResetSession => renderer.reset_session(),
            RenderMsg::SurfaceFrame {
                width,
                height,
                gen,
                fresh,
                decode_done_us,
            } => {
                renderer.draw_surface_frame(width, height, gen, fresh, decode_done_us);
            }
            RenderMsg::FullRgba {
                frame,
                decode_done_us,
            }
            | RenderMsg::FullNv12 {
                frame,
                decode_done_us,
            } => {
                renderer.draw_frame(&frame, decode_done_us);
            }
            RenderMsg::Patch {
                base_gen,
                patch,
                decode_done_us,
            } => renderer.draw_patch(base_gen, &patch, decode_done_us),
            RenderMsg::Shutdown => break,
        }
    }
    renderer.teardown();
    tracing::info!("渲染线程已退出");
}

/// 一份解码输出 Surface：`SurfaceTexture` 的 JNI 封装 + 它的 `ANativeWindow`（保活用）。
struct LiveSurface {
    /// `android.graphics.SurfaceTexture` + `android.view.Surface` 的全局引用。
    st: JniSurfaceTexture,
    /// 从 `Surface` 取出的窗口（`slot.install` 会再 acquire 一份；这里保留自己的引用直到
    /// 回收，`Drop` 时由 `NativeWindow` 调 `ANativeWindow_release` 归还）。
    _window: NativeWindow,
}

/// 渲染线程与解码任务之间的解码输出槽位 + 待回收的旧 Surface。
struct DecoderOutput {
    /// 解码输出槽位（窗口、代次、默认尺寸、租约计数、渲染信用）。
    slot: Arc<DecoderSurface>,
    /// 回调桥（取 `JavaVM` 以获取渲染线程的 `JNIEnv`）。
    bridge: Arc<JniBridge>,
    /// 当前已装入槽位的解码输出 Surface。
    live: Option<LiveSurface>,
    /// 已从槽位卸下、等待解码器归还全部租约后才能释放的旧 Surface。
    retired: Vec<LiveSurface>,
}

/// 渲染线程私有的 EGL/GL 状态。
struct Renderer {
    /// EGL 会话（首次拿到 surface 时创建；靠 `Option` 表达「尚未就绪」）。
    egl: Option<egl::Egl>,
    /// GLES 管线（RGBA + NV12 + OES；context current 之后才能创建）。
    gl: Option<gl::Gl>,
    /// 当前窗口（持有 `ANativeWindow` 的引用，丢弃即释放）。
    window: Option<NativeWindow>,
    /// 解码输出槽位、回调桥与 Surface 生命周期。
    decoder: DecoderOutput,
    /// 最近处理的 Surface 整帧代数（0 = 尚未处理过 Surface 整帧）。
    current_gen: u64,
    /// 合成纹理当前对应的帧代数（`Some(current_gen)` 表示可继续叠补丁）。
    composite_gen: Option<u64>,
    /// 最近一次 OES 源尺寸（= 编码尺寸）；用于恢复渲染目标时重绘。
    oes_dims: Option<(u32, u32)>,
    /// 最近整帧是否来自 Surface 管线（决定补丁走合成纹理还是 NV12 持久缓冲）。
    surface_pipeline: bool,
    /// 上一次补丁被丢弃的原因（补丁以 30 fps 到来，同一原因只记一次日志，避免刷屏）。
    last_patch_drop: Option<&'static str>,
}

impl Renderer {
    /// 空渲染器（所有资源延迟到第一次 surface 到来时创建）。
    fn new(slot: Arc<DecoderSurface>, bridge: Arc<JniBridge>) -> Self {
        Self {
            egl: None,
            gl: None,
            window: None,
            decoder: DecoderOutput {
                slot,
                bridge,
                live: None,
                retired: Vec::new(),
            },
            current_gen: 0,
            composite_gen: None,
            oes_dims: None,
            surface_pipeline: false,
            last_patch_drop: None,
        }
    }

    /// 会话切换/结束：作废上一场画面状态、冲掉解码输出残留、把当前窗口清黑。
    ///
    /// 不清的话，新会话的 surface 绑定时 `set_surface` 会把 OES 里上一场的最后一帧
    /// 当「恢复重绘」再贴一遍，直到新会话首帧到达才被覆盖。
    fn reset_session(&mut self) {
        self.current_gen = 0;
        self.composite_gen = None;
        self.oes_dims = None;
        self.surface_pipeline = false;
        self.last_patch_drop = None;
        if let Some(gl) = self.gl.as_mut() {
            gl.invalidate_nv12();
        }
        // 被丢弃的旧 SurfaceFrame 没归还渲染信用：有显示目标时复位它，否则新会话首帧会一直
        // 等不到信用；没有显示目标时保持撤销状态（由下次 set_surface 恢复）。
        if self.egl.as_ref().and_then(egl::Egl::surface_size).is_some() {
            self.decoder.slot.reset_credit();
        }
        // 旧 SurfaceFrame 丢弃前解码器可能已把帧排进 SurfaceTexture 的缓冲队列：
        // 主动 updateTexImage 一次把它冲掉（只更新纹理，不上屏），避免新会话首帧取到旧缓冲。
        if self.decoder.live.is_some() {
            match self.decoder.bridge.vm().get_env() {
                Ok(mut env) => {
                    if let Some(live) = self.decoder.live.as_ref() {
                        let _ = live.st.update_tex_image(&mut env);
                    }
                }
                Err(err) => tracing::warn!("渲染线程获取 JNIEnv 失败：{err}"),
            }
        }
        self.paint_black();
    }

    /// 把当前窗口清成整屏黑色并交换缓冲（没有渲染目标时为空操作）。
    fn paint_black(&mut self) {
        let Some((surface_width, surface_height)) =
            self.egl.as_ref().and_then(egl::Egl::surface_size)
        else {
            return;
        };
        let Some(gl) = self.gl.as_ref() else {
            return;
        };
        gl.clear_black((surface_width, surface_height));
        if let Some(egl) = self.egl.as_ref() {
            if let Err(err) = egl.swap_buffers() {
                tracing::debug!("清屏交换缓冲失败：{err}");
            }
        }
    }

    /// 换 surface：先解绑/销毁旧 EGLSurface，再为新窗口建一条。
    ///
    /// 解码输出 Surface 与解码器**不**随显示 surface 重建（D5）：只有首次需要时创建；
    /// 清除显示目标时只撤销渲染信用（I3），不 `uninstall`。
    fn set_surface(&mut self, window: Option<NativeWindow>) {
        // 1. 无条件释放旧显示 surface（`eglMakeCurrent(EGL_NO_SURFACE)` → destroy）。
        self.release_surface();

        let Some(window) = window else {
            // 没有显示目标：撤销渲染信用，解码端拿不到信用就不会把输出排进 SurfaceTexture。
            self.decoder.slot.revoke_credit();
            tracing::info!("渲染目标已清除");
            return;
        };

        // 2. 确保 EGL 就绪。
        if self.egl.is_none() {
            match egl::Egl::new() {
                Ok(state) => self.egl = Some(state),
                Err(err) => {
                    tracing::error!("EGL 初始化失败：{err}");
                    return;
                }
            }
        }

        // 3. 建窗口 surface 并设为当前。
        let created = match self.egl.as_mut() {
            Some(state) => state.create_window_surface(&window),
            None => return,
        };
        if let Err(err) = created {
            tracing::error!("创建 EGLSurface 失败：{err}");
            return;
        }
        self.window = Some(window);

        // 4. 确保 GL 管线就绪（必须在上下文 current 之后）。
        if self.gl.is_none() {
            if let Some(state) = self.egl.as_ref() {
                let gles3 = state.is_gles3();
                match gl::Gl::new(|name| state.proc_address(name), gles3) {
                    Ok(pipeline) => self.gl = Some(pipeline),
                    Err(err) => tracing::error!("GLES 管线初始化失败：{err}"),
                }
            }
        }

        // 5. 确保解码输出 Surface 就绪（已就绪则复用，旋转/退后台不重建），并复位渲染信用（I3）。
        let has_decoder_surface = self.ensure_decoder_surface();
        self.decoder.slot.reset_credit();

        let Some((surface_width, surface_height)) =
            self.egl.as_ref().and_then(egl::Egl::surface_size)
        else {
            tracing::warn!("渲染目标已创建但尺寸不可用");
            return;
        };
        tracing::info!("渲染目标已就绪：{surface_width}x{surface_height}");

        // 6. OES 已有内容（旋转/退后台恢复）：立即重绘一次，不等下一帧。
        if !has_decoder_surface {
            return;
        }
        let Some((width, height)) = self.oes_dims else {
            return;
        };
        let Some(rect) = contain_rect(width, height, surface_width, surface_height) else {
            return;
        };
        let (Some(egl), Some(gl)) = (self.egl.as_ref(), self.gl.as_ref()) else {
            return;
        };
        if let Err(err) = gl.present_oes((surface_width, surface_height), rect) {
            tracing::debug!("恢复渲染目标时重绘 OES 失败：{err}");
            return;
        }
        if let Err(err) = egl.swap_buffers() {
            tracing::debug!("交换缓冲失败：{err}");
        }
    }

    /// 确保解码输出 Surface 已就绪：OES 纹理 → `SurfaceTexture` → `slot.install(window)`。
    ///
    /// 返回 `true` 表示 `live` 就绪（已存在或刚创建）；失败只 `warn!` 并返回 `false`，槽位
    /// 保持为空，解码器自然落回 ByteBuffer（I6）。
    fn ensure_decoder_surface(&mut self) -> bool {
        if self.decoder.live.is_some() {
            return true;
        }
        let Some(gl) = self.gl.as_mut() else {
            return false;
        };
        let tex_id = match gl.create_external_texture() {
            Ok(tex_id) => tex_id,
            Err(err) => {
                tracing::warn!("创建 OES 纹理失败（解码器将回退 ByteBuffer）：{err}");
                return false;
            }
        };
        let (st, window) = match JniSurfaceTexture::create(self.decoder.bridge.vm(), tex_id) {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!(
                    "创建解码输出 SurfaceTexture 失败（解码器将回退 ByteBuffer）：{err}"
                );
                gl.delete_external_texture();
                return false;
            }
        };
        // SAFETY: `window` 是刚创建的 SurfaceTexture 的 `ANativeWindow`（由 `SurfaceTexture` /
        // 本线程的 `NativeWindow` 保活）；`install` 内部会再 `ANativeWindow_acquire` 一份引用。
        let installed = unsafe {
            self.decoder
                .slot
                .install(window.ptr().as_ptr().cast::<c_void>())
        };
        if let Some(generation) = installed {
            self.decoder.live = Some(LiveSurface {
                st,
                _window: window,
            });
            tracing::info!(
                "解码输出 SurfaceTexture 已就绪（tex_id={tex_id}, generation={generation}）"
            );
            true
        } else {
            tracing::warn!("解码输出 Surface 安装失败（解码器将回退 ByteBuffer）");
            gl.delete_external_texture();
            // 半成品不泄漏：留到下一轮杂务用 JNIEnv 调 `release()`。
            self.decoder.retired.push(LiveSurface {
                st,
                _window: window,
            });
            false
        }
    }

    /// 每轮消息处理前的解码输出杂务。
    ///
    /// - 解码任务 `configure` 声明的默认缓冲尺寸尚未应用到 `SurfaceTexture`：应用并确认；
    /// - 解码器已归还全部窗口租约（`!has_leases()`）时回收 `retired` 里的旧 SurfaceTexture。
    fn poll_decoder_housekeeping(&mut self) {
        if let Some((width, height)) = self.decoder.slot.pending_default_size() {
            if let Some(live) = self.decoder.live.as_ref() {
                if let (Ok(w), Ok(h)) = (i32::try_from(width), i32::try_from(height)) {
                    match self.decoder.bridge.vm().get_env() {
                        Ok(mut env) => {
                            live.st.set_default_buffer_size(&mut env, w, h);
                            self.decoder.slot.confirm_default_size(width, height);
                        }
                        Err(err) => tracing::warn!("渲染线程获取 JNIEnv 失败：{err}"),
                    }
                } else {
                    tracing::warn!("SurfaceTexture 默认缓冲尺寸超出 i32：{width}x{height}");
                    self.decoder.slot.confirm_default_size(width, height);
                }
            }
        }

        if self.decoder.retired.is_empty() || self.decoder.slot.has_leases() {
            return;
        }
        // 解码器已归还全部窗口租约：此时释放旧 SurfaceTexture，codec 不会再写进已释放的缓冲队列。
        let Ok(mut env) = self.decoder.bridge.vm().get_env() else {
            return;
        };
        let retired = std::mem::take(&mut self.decoder.retired);
        let count = retired.len();
        for old in retired {
            old.st.release(&mut env);
        }
        tracing::debug!("已回收 {count} 个旧解码 SurfaceTexture");
    }

    /// 处理一帧 Surface 整帧（像素已在 OES 纹理里，消息只带几何与代数）。
    fn draw_surface_frame(
        &mut self,
        width: u32,
        height: u32,
        gen: u64,
        fresh: bool,
        decode_done_us: u64,
    ) {
        self.surface_pipeline = true;
        // 1) 先 updateTexImage 取帧，再**立刻**归还渲染信用（I3：不等 draw/swap；
        //    即使 update 失败也归还，否则解码端的信用永久卡在 0）。
        let Some(live) = self.decoder.live.as_ref() else {
            tracing::debug!("收到 SurfaceFrame 但解码输出 Surface 未就绪，忽略（gen={gen}）");
            return;
        };
        let (updated, matrix) = match self.decoder.bridge.vm().get_env() {
            Ok(mut env) => {
                let updated = live.st.update_tex_image(&mut env);
                let matrix = if updated {
                    live.st.transform_matrix(&mut env)
                } else {
                    None
                };
                (updated, matrix)
            }
            Err(err) => {
                tracing::warn!("渲染线程获取 JNIEnv 失败：{err}");
                (false, None)
            }
        };
        self.decoder.slot.release_credit();
        if !updated {
            tracing::warn!("SurfaceTexture.updateTexImage 失败，跳过本帧（gen={gen}）");
            return;
        }
        if !fresh {
            return;
        }

        // 2) 记录变换矩阵与 OES 源尺寸（= 编码尺寸；尺寸变化会销毁旧合成纹理）。
        let dims_set = self.gl.as_mut().is_some_and(|gl| {
            if !gl.has_external_texture() {
                return false;
            }
            if let Some(matrix) = matrix {
                gl.set_oes_matrix(&matrix);
            }
            gl.set_oes_dims(width, height)
        });
        if !dims_set {
            tracing::warn!("OES 管线不可用或尺寸非法（{width}x{height}），跳过 Surface 帧");
            return;
        }
        // 3) 新整帧 = 新基底：推进当前代数并把合成纹理标为作废（不立即清，下一批补丁整张重快照）。
        self.oes_dims = Some((width, height));
        self.current_gen = gen;
        self.composite_gen = None;
        self.last_patch_drop = None;

        // 4) OES 直贴上屏（零额外 GPU pass）。
        let Some((surface_width, surface_height)) =
            self.egl.as_ref().and_then(egl::Egl::surface_size)
        else {
            return;
        };
        let Some(rect) = contain_rect(width, height, surface_width, surface_height) else {
            return;
        };
        let (Some(egl), Some(gl)) = (self.egl.as_ref(), self.gl.as_ref()) else {
            return;
        };
        if let Err(err) = gl.present_oes((surface_width, surface_height), rect) {
            tracing::debug!("OES 上屏失败：{err}");
            return;
        }
        if let Err(err) = egl.swap_buffers() {
            // 退后台/切 Surface 时 swap 失败是正常的，降级为 debug。
            tracing::debug!("交换缓冲失败：{err}");
        } else {
            // 上屏耗时：投递 → swap 返回（含 updateTexImage、绘制与等待 vsync）。
            record_present(decode_done_us);
        }
    }

    /// 绘制一帧 CPU 整帧（VP9 RGBA 或硬解 ByteBuffer 回退的 NV12；没有 surface / 管线未就绪 /
    /// 帧不可用时静默跳过）。
    fn draw_frame(&mut self, frame: &DecodedFrame, decode_done_us: u64) {
        // CPU 整帧意味着最近整帧不在 OES 纹理里：补丁改走 NV12 持久缓冲（回退路径等价）。
        self.surface_pipeline = false;
        let (Some(egl), Some(gl)) = (self.egl.as_ref(), self.gl.as_mut()) else {
            return;
        };
        let Some((surface_width, surface_height)) = egl.surface_size() else {
            return;
        };
        let is_nv12 = frame.nv12.is_some();
        if is_nv12 {
            if !gl.upload_nv12(frame) {
                return;
            }
            // 新的整帧 = 新基底：补丁的「无基底」告警重新武装。
            self.last_patch_drop = None;
        } else {
            if !gl.upload(frame) {
                return;
            }
            // RGBA 整帧意味着会话换了 codec：旧的 NV12 基底不再可信。
            gl.invalidate_nv12();
        }
        let Some(rect) = contain_rect(frame.width, frame.height, surface_width, surface_height)
        else {
            return;
        };
        let drawn = if is_nv12 {
            gl.draw_nv12((surface_width, surface_height), rect)
        } else {
            gl.draw((surface_width, surface_height), rect)
        };
        if let Err(err) = drawn {
            tracing::debug!("绘制失败：{err}");
            return;
        }
        if let Err(err) = egl.swap_buffers() {
            // 退后台/切 Surface 时 swap 失败是正常的，降级为 debug。
            tracing::debug!("交换缓冲失败：{err}");
        } else {
            record_present(decode_done_us);
        }
    }

    /// 处理一批脏矩形补丁。
    ///
    /// - Surface 管线（最近整帧来自 `SurfaceFrame`）：先校验 `base_gen == current_gen`，再
    ///   惰性把 OES 快照进合成纹理、写入矩形并上屏；
    /// - CPU 管线（VP9 / ByteBuffer 回退）：沿用 NV12 持久缓冲（I6 回退等价）。
    fn draw_patch(&mut self, base_gen: u64, patch: &DecodedPatch, decode_done_us: u64) {
        if !self.surface_pipeline {
            self.draw_nv12_patch(patch, decode_done_us);
            return;
        }
        // I2：代数匹配才应用。`base_gen == 0` 表示从未有过 Surface 整帧（无基底）；
        // `base_gen > current_gen` 表示它依赖的整帧被淘汰或尚未处理：告警丢弃，等下一个整帧。
        if base_gen == 0 || base_gen > self.current_gen {
            tracing::warn!(
                "补丁无基底（base_gen={base_gen}, current_gen={}）：目标 {}x{}，{} 个矩形；等下一个整帧恢复",
                self.current_gen,
                patch.width,
                patch.height,
                patch.rects.len()
            );
            return;
        }
        if base_gen < self.current_gen {
            tracing::trace!(
                "丢弃过期补丁（base_gen={base_gen}, current_gen={}）",
                self.current_gen
            );
            return;
        }
        let Some((surface_width, surface_height)) =
            self.egl.as_ref().and_then(egl::Egl::surface_size)
        else {
            return;
        };
        if self.decoder.live.is_none() {
            return;
        }
        // 首次补丁（或新整帧后的第一批）：把当前 OES 整张快照进合成纹理，使其成为可写基底。
        if self.composite_gen != Some(self.current_gen) {
            let matrix = match self.decoder.bridge.vm().get_env() {
                Ok(mut env) => self
                    .decoder
                    .live
                    .as_ref()
                    .and_then(|live| live.st.transform_matrix(&mut env)),
                Err(err) => {
                    tracing::warn!("渲染线程获取 JNIEnv 失败：{err}");
                    None
                }
            };
            let Some(matrix) = matrix else {
                self.warn_patch_drop("取 SurfaceTexture 变换矩阵失败", patch);
                return;
            };
            let snapshot_ok = self.gl.as_mut().is_some_and(|gl| gl.snapshot_oes(&matrix));
            if !snapshot_ok {
                self.warn_patch_drop("OES 快照失败", patch);
                return;
            }
            self.composite_gen = Some(self.current_gen);
        }
        let Some(outcome) = self
            .gl
            .as_mut()
            .map(|gl| gl.apply_patch_to_composite(patch))
        else {
            return;
        };
        match outcome {
            gl::PatchOutcome::Applied => self.last_patch_drop = None,
            // 空矩形 = 保活：合成纹理未变，不需要重绘。
            gl::PatchOutcome::KeepAlive => {
                self.last_patch_drop = None;
                return;
            }
            gl::PatchOutcome::Dropped(reason) => {
                self.warn_patch_drop(reason, patch);
                return;
            }
        }
        let Some(gl) = self.gl.as_ref() else {
            return;
        };
        let Some((width, height)) = gl.composite_dimensions() else {
            return;
        };
        let Some(rect) = contain_rect(width, height, surface_width, surface_height) else {
            return;
        };
        if let Err(err) = gl.present_composite((surface_width, surface_height), rect) {
            tracing::debug!("Surface 补丁上屏失败：{err}");
            return;
        }
        if let Some(egl) = self.egl.as_ref() {
            if let Err(err) = egl.swap_buffers() {
                tracing::debug!("交换缓冲失败：{err}");
            } else {
                record_present(decode_done_us);
            }
        }
    }

    /// 把一批补丁叠进持久 NV12 缓冲并重绘（CPU 整帧管线：回退路径与 VP9）。
    fn draw_nv12_patch(&mut self, patch: &DecodedPatch, decode_done_us: u64) {
        let Some(outcome) = self.gl.as_mut().map(|gl| gl.apply_nv12_patches(patch)) else {
            return;
        };
        match outcome {
            gl::PatchOutcome::Applied => self.last_patch_drop = None,
            // 空矩形 = 保活：缓冲未变，不需要重绘。
            gl::PatchOutcome::KeepAlive => {
                self.last_patch_drop = None;
                return;
            }
            gl::PatchOutcome::Dropped(reason) => {
                self.warn_patch_drop(reason, patch);
                return;
            }
        }
        let Some((surface_width, surface_height)) =
            self.egl.as_ref().and_then(egl::Egl::surface_size)
        else {
            return;
        };
        let Some((width, height)) = self.gl.as_ref().and_then(gl::Gl::nv12_dimensions) else {
            return;
        };
        let Some(rect) = contain_rect(width, height, surface_width, surface_height) else {
            return;
        };
        let drawn = match self.gl.as_ref() {
            Some(gl) => gl.draw_nv12((surface_width, surface_height), rect),
            None => return,
        };
        if let Err(err) = drawn {
            tracing::debug!("补丁重绘失败：{err}");
            return;
        }
        if let Some(egl) = self.egl.as_ref() {
            if let Err(err) = egl.swap_buffers() {
                tracing::debug!("交换缓冲失败：{err}");
            } else {
                record_present(decode_done_us);
            }
        }
    }

    /// 丢弃一批补丁并按原因节流告警（同一原因只记一次，避免「没有基底」刷屏 30 行/秒）。
    fn warn_patch_drop(&mut self, reason: &'static str, patch: &DecodedPatch) {
        if self.last_patch_drop != Some(reason) {
            tracing::warn!(
                "丢弃补丁（{reason}）：目标 {}x{}，{} 个矩形；等下一个整帧恢复",
                patch.width,
                patch.height,
                patch.rects.len()
            );
            self.last_patch_drop = Some(reason);
        }
    }

    /// 解绑并销毁当前 surface，保留 EGL/GL（旋转后新 surface 到来可快速恢复）。
    fn release_surface(&mut self) {
        if let Some(state) = self.egl.as_mut() {
            state.drop_surface();
        }
        // 丢弃窗口引用：`ANativeWindow_release`。
        self.window = None;
    }

    /// 线程退出：卸下解码输出槽位 → 释放 SurfaceTexture → 删除 GL 对象 → 销毁 EGL。
    ///
    /// 顺序很重要：必须先 `uninstall` 并等 codec 归还租约（由宿主先 `host.stop()` 保证），
    /// 再 `SurfaceTexture.release()`，最后才删 OES 纹理/合成纹理（GL 对象需要 current 上下文）。
    fn teardown(&mut self) {
        self.decoder.slot.uninstall();
        self.release_decoder_surfaces();
        self.destroy_gl();
    }

    /// 释放解码输出的 `SurfaceTexture`（live + 尚未回收的 retired）。
    fn release_decoder_surfaces(&mut self) {
        let Ok(mut env) = self.decoder.bridge.vm().get_env() else {
            tracing::warn!("渲染线程无法获取 JNIEnv，跳过 SurfaceTexture.release");
            self.decoder.live = None;
            self.decoder.retired.clear();
            return;
        };
        if let Some(live) = self.decoder.live.take() {
            live.st.release(&mut env);
        }
        for old in self.decoder.retired.drain(..) {
            old.st.release(&mut env);
        }
    }

    /// 删除 GL 对象并销毁 EGL 会话（需要 current 上下文）。
    fn destroy_gl(&mut self) {
        if let (Some(egl), Some(mut pipeline)) = (self.egl.as_ref(), self.gl.take()) {
            // GL 对象删除需要一个 current 的上下文（不需要 drawable）。
            if let Err(err) = egl.make_context_only() {
                tracing::warn!("退出前解绑 surface 失败：{err}");
            }
            pipeline.destroy();
        }
        self.release_surface();
        self.egl = None;
        self.surface_pipeline = false;
        self.current_gen = 0;
        self.composite_gen = None;
        self.oes_dims = None;
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.teardown();
    }
}
