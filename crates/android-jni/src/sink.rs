//! 帧回调适配：`FrameSink` 实现 + 远端画面尺寸跟踪。
//!
//! [`FrameSink`] 的方法都在**引擎的运行时线程**上被调用，且会话的吞吐直接取决于它的返回速度：
//! - 整帧与补丁都只做「推入同一条有界 FIFO（整帧容量 16 / 补丁容量 32，满则丢最旧）」，
//!   绝不阻塞；
//! - 尺寸变化才回调 `onFrameInfo`（Kotlin 用它把触摸坐标映射成远端像素）；
//! - 显示器列表/剪贴板/光标/关闭都转成 JSON 或整数回调，调用频率都很低。
//!
//! 整帧（CPU NV12/RGBA 整帧，或硬解 Surface 输出的**占位帧**——像素已在 OES 纹理里，只带
//! 几何与帧代数）与补丁（协议 v6 `RegionUpdate`）走**同一条 FIFO**，严格保持引擎交付顺序：
//! 渲染线程据此把补丁叠在它依赖的那一帧之上（Surface 路径用帧代数校验基底），不需要在这里
//! 再做同步，也不因切换 Surface 输出而关闭补丁（`supports_patches()` 始终为 `true`）。

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rust_tunnel_controller_core::{
    CursorShape, DecodedFrame, DecodedPatch, DisplayInfo, FrameSink,
};

use crate::bridge::JniBridge;
use crate::render::RenderHandle;
use crate::state_json::{displays_json, FrameGeometry};

/// 最近一帧远端画面的几何（`FrameSink::on_frame` 写，状态 JSON 读）。
pub(crate) struct FrameInfo {
    /// `(宽, 高, 显示器, 是否已有过帧)`。
    geometry: Mutex<(u32, u32, u32, bool)>,
}

impl FrameInfo {
    /// 新建（尚未见过任何帧）。
    pub(crate) fn new() -> Self {
        Self {
            geometry: Mutex::new((0, 0, 0, false)),
        }
    }

    /// 加锁（中毒时取回内层数据：一帧回调 panic 不应让状态读取永久失败）。
    fn lock(&self) -> MutexGuard<'_, (u32, u32, u32, bool)> {
        self.geometry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 记录一帧的几何；尺寸或显示器变化时回调 `onFrameInfo(width, height, display)`。
    pub(crate) fn note(&self, bridge: &JniBridge, width: u32, height: u32, display: u32) {
        {
            let mut guard = self.lock();
            if guard.3 && guard.0 == width && guard.1 == height && guard.2 == display {
                return;
            }
            *guard = (width, height, display, true);
        }
        // 回调放在锁外：Kotlin 端可能立刻回问 nativeSnapshot。
        bridge.frame_info(
            i32::try_from(width).unwrap_or(i32::MAX),
            i32::try_from(height).unwrap_or(i32::MAX),
            i32::try_from(display).unwrap_or(0),
        );
    }

    /// 复位几何（会话切换/结束时调用）：新会话首帧即使分辨率与上一场相同，
    /// 也会重新回调一次 `onFrameInfo`，不会因「尺寸未变」被去重吞掉。
    pub(crate) fn reset(&self) {
        *self.lock() = (0, 0, 0, false);
    }

    /// 当前几何（还没出过帧时宽高为 0）。
    pub(crate) fn geometry(&self) -> FrameGeometry {
        let guard = self.lock();
        FrameGeometry {
            width: guard.0,
            height: guard.1,
            display: guard.2,
        }
    }
}

/// 多开时「当前渲染焦点会话 ID」的跨会话共享状态。
///
/// 渲染管线只有一条（单 Surface / 单 EGL 线程），而多开后每个会话各有一个
/// [`AndroidFrameSink`]，都会在引擎线程上收到本会话的帧回调。只有 `session_id` 等于当前
/// 焦点的会话才能上屏 / 回调 bridge；其余会话只走 `push_frame_stale` 消费解码缓冲。
///
/// 焦点切换与帧回调**共用同一把锁**：镜像任务改焦点时在同一把锁里复位几何并作废渲染队列，
/// 保证「切焦点前已判定为焦点、还没入队的旧会话帧」要么在 reset 前入队被丢弃，要么在锁内
/// 看到新焦点后被降级为 stale——切换瞬间不会把旧会话画面再贴上屏。
pub(crate) struct RenderFocus {
    /// 当前焦点会话 ID（空串 = 无焦点会话，所有帧一律不上屏）。
    current: Mutex<String>,
}

impl RenderFocus {
    /// 新建（初始无焦点）。
    pub(crate) fn new() -> Self {
        Self {
            current: Mutex::new(String::new()),
        }
    }

    /// 加锁（中毒时取回内层数据：一次回调 panic 不应让渲染路由永久失效）。
    fn lock(&self) -> MutexGuard<'_, String> {
        self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 在焦点锁内执行 `f`，参数表示 `session_id` 当前是否为焦点。
    ///
    /// 判定与随后的渲染投递在同一临界区里完成，避免检查后焦点切换、旧帧仍被投递上屏。
    pub(crate) fn with_focus<R>(&self, session_id: &str, f: impl FnOnce(bool) -> R) -> R {
        let guard = self.lock();
        f(guard.as_str() == session_id)
    }

    /// 切换焦点：焦点确实变化时在同一把锁内执行 `on_switch`（复位几何、清渲染队列）；
    /// 焦点未变则空操作。
    pub(crate) fn switch(&self, session_id: &str, on_switch: impl FnOnce()) {
        let mut guard = self.lock();
        if guard.as_str() == session_id {
            return;
        }
        guard.clear();
        guard.push_str(session_id);
        on_switch();
    }
}

/// Android 宿主的 [`FrameSink`] 实现（每个控制器会话各一份，共享渲染管线与焦点状态）。
pub(crate) struct AndroidFrameSink {
    /// 回调桥。
    bridge: Arc<JniBridge>,
    /// 渲染线程投递句柄。
    render: RenderHandle,
    /// 画面几何共享状态。
    frame_info: Arc<FrameInfo>,
    /// 渲染焦点共享状态（多开：只有焦点会话的帧/回调生效）。
    focus: Arc<RenderFocus>,
    /// 本 sink 绑定的会话 ID。
    session_id: String,
}

impl AndroidFrameSink {
    /// 装配 sink。
    pub(crate) fn new(
        bridge: Arc<JniBridge>,
        render: RenderHandle,
        frame_info: Arc<FrameInfo>,
        focus: Arc<RenderFocus>,
        session_id: String,
    ) -> Self {
        Self {
            bridge,
            render,
            frame_info,
            focus,
            session_id,
        }
    }
}

impl FrameSink for AndroidFrameSink {
    fn on_displays(&self, displays: Vec<DisplayInfo>) {
        // 非焦点会话的显示器列表不属于当前画面，丢弃避免覆盖焦点会话的输入坐标系。
        self.focus.with_focus(&self.session_id, |focused| {
            if focused {
                self.bridge.displays(&displays_json(&displays));
            }
        });
    }

    /// 整帧（CPU NV12/RGBA 或 Surface 占位帧）：焦点会话记几何并投递；非焦点会话只
    /// 消费解码缓冲 / 归还硬解信用但不上屏（`push_frame_stale` 的既有语义）。
    fn on_frame(&self, frame: DecodedFrame) {
        self.focus.with_focus(&self.session_id, |focused| {
            if focused {
                self.frame_info
                    .note(&self.bridge, frame.width, frame.height, frame.display);
                // 投递不阻塞：队列满时丢最旧帧。
                self.render.push_frame(frame);
            } else {
                self.render.push_frame_stale(frame);
            }
        });
    }

    /// 迟到的整帧（已被更新载荷取代）：只让渲染线程消费解码缓冲/归还渲染信用，不上屏。
    /// 跳过呈现后画面直接跳到下一张最新帧，避免积压旧帧被按显示节拍逐张慢放。
    /// 焦点/非焦点都安全：迟到的帧本来就不呈现。
    fn on_frame_stale(&self, frame: DecodedFrame) {
        self.render.push_frame_stale(frame);
    }

    /// 补丁：与整帧同一条 FIFO，渲染线程会在上一次整帧之上按序合成。非焦点会话的补丁
    /// 会污染当前焦点画面，直接丢弃（焦点切换时渲染队列会整体作废）。
    fn on_patch(&self, patch: DecodedPatch) {
        self.focus.with_focus(&self.session_id, |focused| {
            if focused {
                self.render.push_patch(patch);
            }
        });
    }

    fn on_clipboard(&self, text: String) {
        // 非焦点会话的剪贴板内容不属于当前会话，丢弃避免写错本机剪贴板。
        self.focus.with_focus(&self.session_id, |focused| {
            if focused {
                self.bridge.clipboard(&text);
            }
        });
    }

    fn on_cursor(&self, shape: CursorShape) {
        // 判别式顺序即线上契约（0 = Arrow … 15 = Hidden）。非焦点会话的光标形状丢弃。
        self.focus.with_focus(&self.session_id, |focused| {
            if focused {
                self.bridge.cursor(shape as i32);
            }
        });
    }

    fn on_closed(&self, reason: String) {
        // 焦点会话结束才清场并通知 Kotlin（避免把仍在后台运行的会话结束误当成当前画面结束）；
        // 非焦点会话只记日志。清场要丢队列里上一场残留的帧/补丁并清黑，避免切到下一台
        // 电脑时先闪一下上一场的最后一帧。
        self.focus.with_focus(&self.session_id, |focused| {
            if focused {
                self.render.reset_session();
                self.frame_info.reset();
                crate::render::reset_present();
                self.bridge.session_ended(&reason);
            } else {
                tracing::info!(
                    "非焦点会话已结束（session_id={}）：{reason}",
                    self.session_id
                );
            }
        });
    }
}
