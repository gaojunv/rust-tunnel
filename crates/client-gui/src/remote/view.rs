//! 会话视图状态：egui 侧 [`RemoteView`]、本机输入态 [`SessionInputs`]、画面表述 [`FramePaint`]
//! 与坐标/光标换算。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rust_tunnel_common::protocol::RemoteMode;
// `Clipboard::get` 供后台线程读取本机剪贴板（见 `RemoteView::request_local_clipboard`）。
use rust_tunnel_remote::screen::CursorShape;
use rust_tunnel_remote::Clipboard as _;
use rust_tunnel_remote::{
    DisplayInfo, InputEvent, MouseButton, QualityPreset, RemoteUiState, SessionHandle, SessionRole,
    DEFAULT_FRAME_RATE,
};

// 剪贴板序列号门控只在 Windows 的轮询路径使用（其它平台没有廉价的序列号探测）。
#[cfg(target_os = "windows")]
use super::clipboard_sync::ClipboardSequenceGate;
use super::files::TRANSFER_SAMPLE_INTERVAL;
use super::input::{mouse_button_of, WheelAccumulator, PAN_CLICK_SLOP};
use super::nv12_renderer::{self, CompositeFrame};
use super::present_stats;
use super::view_ops::{
    cursor_icon, exit_combo_pressed, frame_to_image, nv12_to_color_image, scale_axis,
    valid_frame_dims,
};
use super::zero_copy::{self, GpuPresentFrame};
use super::{
    egui_key_to_code, egui_modifiers, initial_window_size, list_local_entries, ClipboardAction,
    ClipboardSync, FrameState, InputGate, LocalEntry, ReconnectState, ReconnectStep,
    SystemClipboard, TransferSample, ViewScale, WindowSize, MIN_INNER,
};
use super::{keycode, modifier};

/// 控制中心的下拉面板种类（`RemoteView::panel` 的值，`Copy` 枚举、不落盘）。
///
/// v2 收口为六个栏目（02 §4.3）：**不做「更多」面板**、不做第三/第四档——窄窗口只把栏目
/// 文字去掉（`ToolbarTier::IconsOnly`），6 个栏目全在。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlPanelKind {
    /// 显示屏。
    Display,
    /// 画质（预设 2×2 + 帧率 + 编码偏好）。
    Quality,
    /// 窗口（尺寸 / 缩放 / 放大增强 / 全屏 / 收起 / 自动隐藏 / 隐藏窗口）。
    Window,
    /// 声音（转发开关 + 播放音量）。
    Sound,
    /// 交互（剪贴板 / 独占键盘 / 锁屏 / 请求控制）。
    Interact,
    /// 工具（侧栏 / 统计角标 / 测延迟 / 重试 P2P）。
    Tools,
}

impl ControlPanelKind {
    /// 全部六个栏目（**顺序即胶囊里的栏目顺序**，02 §4.3）。
    pub const ALL: [Self; 6] = [
        Self::Display,
        Self::Quality,
        Self::Window,
        Self::Sound,
        Self::Interact,
        Self::Tools,
    ];
}

/// 控制中心胶囊的两个宽度档（02 §4.3）。
///
/// **按窗口逻辑宽判定、渲染前定档**：egui 的 `Area` 按内容自适应宽度、不会换行，事后看有
/// 没有溢出再补救是来不及的（整条会被 `constrain` 推到屏幕外）。
/// 720（甚至最小 640）宽下纯图标档约 420 宽都有富余，所以没有第三/第四档。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolbarTier {
    /// ≥ 900：6 栏带文字（图标 18 + 文字 13）。
    Full,
    /// < 900：6 栏 32×32 纯图标，tooltip 带当前值摘要。
    IconsOnly,
}

impl ToolbarTier {
    /// 按窗口逻辑宽判定档位（02 §4.3：≥ 900 Full / < 900 IconsOnly）。
    #[must_use]
    pub fn of(width: f32) -> Self {
        if width >= 900.0 {
            Self::Full
        } else {
            Self::IconsOnly
        }
    }

    /// 栏目按钮是否带文字（仅 Full）。
    #[must_use]
    pub fn shows_category_text(self) -> bool {
        matches!(self, Self::Full)
    }
}

/// 会话窗口内需要跨帧留存的**本地输入态**（纯 UI 用，引擎不读取）。
///
/// egui 是即时模式：文本框内容必须自己存着，否则每帧都会被清空。放在这里而不是 egui
/// 的临时存储里，是为了随 [`RemoteView`] 一起显式管理。
#[derive(Debug, Default)]
pub struct SessionInputs {
    /// 待发送给被控端的剪贴板文本（可在文本框编辑；「读取本机」会填入）。
    pub clipboard_out: String,
    /// 最近收到的对端剪贴板文本（供展示与「复制到本机」）。
    pub clipboard_in: Option<String>,
    /// 待上传文件的**本机绝对路径**（手填回退；文件浏览器选中后也会填入这里）。
    pub upload_local: String,
    /// 上传到被控端的目标文件名（相对当前虚拟目录）。
    pub upload_name: String,
    /// 轻量本机文件浏览器是否展开。
    pub local_picker_open: bool,
    /// 本机文件浏览器当前目录（`None` = 尚未初始化，首次展开时落到用户主目录）。
    pub local_dir: Option<PathBuf>,
    /// 本机文件浏览器当前目录的条目（已按 [`crate::remote::sort_local_entries`] 排好）。
    pub local_entries: Vec<LocalEntry>,
    /// 本机文件浏览器的提示 / 错误（读取目录失败、打开文件夹失败等）。
    pub local_note: Option<String>,
    /// 各在途传输的速度估算采样（完成后清理）。
    pub transfer_samples: Vec<TransferSample>,
}

impl SessionInputs {
    /// 把本机文件浏览器切到 `dir` 并刷新条目；读取失败时清空列表并把原因写入 `local_note`。
    pub fn browse_local_dir(&mut self, dir: PathBuf) {
        match list_local_entries(&dir) {
            Ok(entries) => {
                self.local_entries = entries;
                self.local_note = None;
                self.local_dir = Some(dir);
            }
            Err(err) => {
                self.local_entries.clear();
                self.local_note = Some(format!("读取目录失败：{err}"));
                self.local_dir = Some(dir);
            }
        }
    }

    /// 更新并返回某个传输的估算速度（字节/秒）。
    ///
    /// 首次见到该传输只登记基线（返回 `None`）；距上次采样满 [`TRANSFER_SAMPLE_INTERVAL`]
    /// 才重算速率，否则沿用上次结果。这样进度条每帧刷新也不会让速度数字来回跳。
    #[expect(
        clippy::cast_precision_loss,
        reason = "字节数与耗时只用于展示速度，f64 精度足够"
    )]
    pub fn update_transfer_rate(&mut self, id: u64, done: u64, now: Instant) -> Option<f64> {
        if let Some(sample) = self.transfer_samples.iter_mut().find(|s| s.id == id) {
            let elapsed = now.saturating_duration_since(sample.at);
            if elapsed >= TRANSFER_SAMPLE_INTERVAL {
                let secs = elapsed.as_secs_f64();
                let delta = done.saturating_sub(sample.done);
                if secs > 0.0 {
                    sample.rate_bps = Some(delta as f64 / secs);
                }
                sample.done = done;
                sample.at = now;
            }
            sample.rate_bps
        } else {
            self.transfer_samples.push(TransferSample {
                id,
                done,
                at: now,
                rate_bps: None,
            });
            None
        }
    }

    /// 清理已不在途传输列表里的速率采样（完成 / 失败 / 取消后由 UI 调用）。
    pub fn retain_transfer_samples(&mut self, active_ids: &[u64]) {
        self.transfer_samples
            .retain(|sample| active_ids.contains(&sample.id));
    }

    /// 复位本机文件浏览器与传输采样（换会话时调用；手填的上传路径保留作回退）。
    fn reset_picker(&mut self) {
        self.local_picker_open = false;
        self.local_dir = None;
        self.local_entries.clear();
        self.local_note = None;
        self.transfer_samples.clear();
    }
}

/// 本机剪贴板异步读取的结果槽：`(请求代, 结果)`。`Arc<Mutex<..>>` 供短命后台线程写入、
/// UI 线程读取（非阻塞）；「代」用于丢弃跨会话 / 被后续请求取代的陈旧结果。
type ClipboardReadSlot = Arc<Mutex<Option<(u64, Result<String, String>)>>>;

/// 本帧要画的画面：egui 纹理（CPU 路径）或 NV12 的 wgpu 回调（GPU 路径）。
///
/// `Clone` 是刻意的：没有新帧时 [`RemoteView::upload`] 直接复用上一帧的表述（`Arc` 共享
/// NV12 数据，不复制像素），画面得以在静止时继续显示。
#[derive(Clone)]
pub enum FramePaint {
    /// 已经上传好的 RGBA 纹理（VP9 路径或 NV12 的 CPU 回退），并带上远端像素尺寸。
    Texture {
        /// egui 纹理句柄。
        id: egui::TextureId,
        /// 远端画面宽度（像素）。
        width: u32,
        /// 远端画面高度（像素）。
        height: u32,
    },
    /// 紧包 NV12：交给 wgpu 着色器直接采样上屏（Windows H.264 硬件路径）。
    Nv12 {
        /// 与解码线程共享的持久合成帧（全帧 + 已应用的补丁；渲染侧按脏矩形增量上传）。
        frame: Arc<CompositeFrame>,
        /// 可见画面宽度（像素）。
        width: u32,
        /// 可见画面高度（像素）。
        height: u32,
        /// egui 渲染目标格式（决定 shader 的片元入口）。
        target_format: egui_wgpu::wgpu::TextureFormat,
    },
    /// 零拷贝 GPU 共享帧：解码器把 BGRA 纹理留在 GPU 上，渲染回调经 DX12 导入后直接采样上屏。
    Gpu {
        /// 解码器 GPU 共享纹理的描述与生命周期（`Arc` 与渲染回调共享；释放权只取一次）。
        frame: Arc<GpuPresentFrame>,
        /// 可见画面宽度（像素）。
        width: u32,
        /// 可见画面高度（像素）。
        height: u32,
        /// egui 渲染目标格式（决定 shader 的片元入口）。
        target_format: egui_wgpu::wgpu::TextureFormat,
    },
}

impl FramePaint {
    /// 远端画面的像素尺寸。
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        match self {
            Self::Texture { width, height, .. }
            | Self::Nv12 { width, height, .. }
            | Self::Gpu { width, height, .. } => (*width, *height),
        }
    }
}

/// 画面源被替换前，把 `paint` 里仍在呈现的零拷贝 GPU 帧补发 release（每帧只生效一次）。
///
/// 调用时机必须在旧帧最后一次绘制**已提交**之后（`upload()` 在下一个 egui 帧的 UI 阶段调用，
/// 此时上一帧的 wgpu `submit` 已完成），这样 raw 队列上的「状态回退屏障 + release 信号」排在
/// 旧帧的采样命令之后。
fn release_gpu_paint(paint: Option<&FramePaint>) {
    if let Some(FramePaint::Gpu { frame, .. }) = paint {
        zero_copy::release_present(frame);
    }
}

/// [`RemoteView`] 上那组「持久化展示档位」镜像的纯数据快照（见 [`RemoteView::view_prefs`]）。
///
/// 多开后每场会话窗口各持一份镜像；`GuiApp::sync_display_prefs` 用 `PartialEq` 找出被用户
/// 改过的那个视图，把它收编进 `GuiPrefs` 后再广播给其余视图，避免各窗口看到不同的档位。
#[derive(Debug, Clone, Copy, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "展示档位镜像是一组互不相关的用户开关（与本结构不是状态机同理）"
)]
pub struct ViewPrefs {
    /// 画面缩放档位。
    pub scale: ViewScale,
    /// 窗口尺寸档位。
    pub window_size: WindowSize,
    /// 统计角标是否常显。
    pub stats_overlay: bool,
    /// 统计角标是否显示详细指标。
    pub stats_detail: bool,
    /// 剪贴板自动同步开关。
    pub clipboard_sync_enabled: bool,
    /// 工具条是否自动隐藏。
    pub toolbar_autohide: bool,
    /// 工具条是否手动收起。
    pub toolbar_collapsed: bool,
    /// 帧率上限。
    pub frame_rate: u8,
    /// 画质档位。
    pub quality: QualityPreset,
    /// 放大增强开关。
    pub sharpen: bool,
    /// 放大锐化强度（0–100）。
    pub sharpen_strength: u8,
    /// 放大增强算法。
    pub upscale_mode: crate::prefs::UpscaleMode,
    /// 是否请求转发声音。
    pub audio_enabled: bool,
    /// 本机播放音量（0–100）。
    pub audio_volume: u8,
    /// 首次会话操作提示是否已关闭。
    pub session_hint_dismissed: bool,
    /// 控制端：是否优先请求 H.265/HEVC（会话开始时读取）。
    pub prefer_h265: bool,
    /// 控制端：是否优先请求 4:4:4（文字优先；会话开始时读取）。
    pub prefer_444: bool,
}

impl ViewPrefs {
    /// 从持久化偏好取出同一组字段（新建视图与广播比较共用这一处映射）。
    #[must_use]
    pub fn from_prefs(prefs: &crate::prefs::GuiPrefs) -> Self {
        Self {
            scale: prefs.remote_view_scale,
            window_size: prefs.remote_window_size,
            stats_overlay: prefs.remote_stats_overlay,
            stats_detail: prefs.remote_stats_detail,
            clipboard_sync_enabled: prefs.remote_clipboard_sync,
            toolbar_autohide: prefs.remote_toolbar_autohide,
            toolbar_collapsed: prefs.remote_toolbar_collapsed,
            frame_rate: prefs.remote_frame_rate,
            quality: prefs.remote_quality,
            sharpen: prefs.remote_sharpen,
            sharpen_strength: prefs.remote_sharpen_strength.min(100),
            upscale_mode: prefs.remote_upscale_mode,
            audio_enabled: prefs.remote_audio_enabled,
            audio_volume: prefs.remote_audio_volume.min(100),
            session_hint_dismissed: prefs.remote_session_hint_dismissed,
            prefer_h265: prefs.remote_prefer_h265,
            prefer_444: prefs.remote_prefer_444,
        }
    }

    /// 把镜像字段写回持久化偏好（`GuiApp::sync_display_prefs` 收编视图改动时调用）。
    pub fn write_to_prefs(&self, prefs: &mut crate::prefs::GuiPrefs) {
        prefs.remote_view_scale = self.scale;
        prefs.remote_window_size = self.window_size;
        prefs.remote_stats_overlay = self.stats_overlay;
        prefs.remote_stats_detail = self.stats_detail;
        prefs.remote_clipboard_sync = self.clipboard_sync_enabled;
        prefs.remote_toolbar_autohide = self.toolbar_autohide;
        prefs.remote_toolbar_collapsed = self.toolbar_collapsed;
        prefs.remote_frame_rate = self.frame_rate;
        prefs.remote_quality = self.quality;
        prefs.remote_sharpen = self.sharpen;
        prefs.remote_sharpen_strength = self.sharpen_strength;
        prefs.remote_upscale_mode = self.upscale_mode;
        prefs.remote_audio_enabled = self.audio_enabled;
        prefs.remote_audio_volume = self.audio_volume;
        prefs.remote_session_hint_dismissed = self.session_hint_dismissed;
        prefs.remote_prefer_h265 = self.prefer_h265;
        prefs.remote_prefer_444 = self.prefer_444;
    }
}

/// 远程会话窗口的 GUI 侧状态（纹理、输入边沿状态、独立窗口的展示态）。
///
/// 会被 [`Arc<Mutex<RemoteView>>`] 共享给 deferred viewport 的回调（它可能在别的线程、也可能在
/// 父窗口休眠时执行），故**所有**字段都要能跨线程访问，且临界区要短——尤其绝不在持锁时再调
/// `show_viewport_deferred`（`embed_viewports()` 为真时那个回调会当场同步执行 → 自死锁）。
#[expect(
    clippy::struct_excessive_bools,
    reason = "会话窗口的展示态是若干互不相关的独立开关，本结构不是状态机"
)]
pub struct RemoteView {
    /// 与 [`GuiFrameSink`] 共享的画面槽。
    pub(super) shared: Arc<Mutex<FrameState>>,
    /// 复用的纹理句柄（尺寸变化才重建）。
    texture: Option<egui::TextureHandle>,
    /// 当前纹理尺寸 `(宽, 高)`。
    tex_size: (u32, u32),
    /// egui 渲染目标格式；仅当运行在 wgpu 上时 `Some`（Glow 下恒 `None`，走 CPU 回退）。
    wgpu_target_format: Option<egui_wgpu::wgpu::TextureFormat>,
    /// 上一帧画出来的画面；没有新帧时复用它（避免画面在静止时消失）。
    last_paint: Option<FramePaint>,
    /// 画面**实际绘制比例**（千分比：1000 = 1 远端像素对 1 物理像素；0 = 还没有画面）。
    ///
    /// 只用于统计角标：这是判断「字糊是编码问题还是显示缩放问题」的关键读数——
    /// 明显偏离 1000 就说明正在双线性放大/缩小（见 `view_scale` 的模块文档）。
    pub view_scale_permille: u32,
    /// 诊断：上一次 `upload()` 时已经描过的 `FrameState::frame_count`（判断有没有新画面）。
    ///
    /// 与 `frame_count` 同为 `u32` 回绕语义；[`Self::reset_session`] 清零。
    last_presented_frames: u32,
    /// 诊断：「到达 → 上屏」窗口（每秒汇总一次，见 [`rust_tunnel_remote::latency`]）。
    present_window: rust_tunnel_remote::latency::LatencyWindow,
    /// 诊断：上一次输出上屏汇总的时刻。
    present_window_at: Instant,
    /// CPU 回退路径（Glow）上一次转换的 NV12 内容标识 `(generation, version)`。
    ///
    /// GPU 路径用不上（上传去重由 [`CompositeFrame`] 的脏区状态负责）；CPU 回退每次都要整帧
    /// NV12→RGBA，故只在内容真的变化时重转。`generation` 是缓冲实例编号（跨会话不复用），
    /// 防止新会话的首帧因版本号相同被跳过。
    nv12_key: Option<(u64, u64)>,
    /// 当前观看的显示器编号。
    selected_display: Option<u32>,
    /// 会话窗口内的本地输入态（剪贴板文本、上传路径等）。
    inputs: SessionInputs,
    /// 上一次发出的鼠标位置（去重）。
    last_mouse: Option<(i32, i32)>,
    /// 中键拖拽平移的锚点：中键按下时指针在画面内的位置（只有画面溢出视口时才登记）。
    ///
    /// 画面在固定比例档溢出滚动区时，中键拖拽是**本地平移手势**：按下不转达远端（[`Self::capture_input`]
    /// 拦截），由 UI 侧 `pan_with_middle` 把指针位移换算成滚动偏移；抬起时若位移不超过
    /// [`PAN_CLICK_SLOP`] 才补发一次中键点按，否则只结束平移。`None` = 当前没有平移中的中键。
    pub(crate) pan_anchor: Option<egui::Pos2>,
    /// 输入门控状态机（按下需门控、抬起按「是否转达过」处理）。
    gate: InputGate,
    /// 滚轮余量累积器：egui 的点 → 注入端的行（齿），见 [`WheelAccumulator`]。
    wheel: WheelAccumulator,
    /// 后台读取本机剪贴板的结果槽（非阻塞）；携带发起请求时的「代」编号（见
    /// [`Self::request_local_clipboard`] 与 [`Self::take_clipboard_read`]）。
    pub(super) clipboard_read: ClipboardReadSlot,
    /// 剪贴板读取的「代」：每次发起请求 +1；[`Self::reset_session`] 也 +1 以作废在途读取。
    /// 取回时只认当前代的结果，从而丢弃跨会话 / 被后续请求取代的陈旧结果。
    pub(super) clipboard_read_gen: u64,
    /// 本机剪贴板序列号门控（仅 Windows）：`GetClipboardSequenceNumber()` 返回值与上次
    /// 放行读取时一致就直接跳过读取——不起线程、不新建 `arboard` 平台连接，也不推进
    /// 上面的「代」（不会作废在途结果）。
    #[cfg(target_os = "windows")]
    pub(super) clipboard_seq_gate: ClipboardSequenceGate,
    /// 子窗口是否应存在。回调收到关闭请求、或用户点「最小化窗口」时置 false；新会话开始时置 true，
    /// 「远程」Tab 的「显示窗口」也可拉回。
    ///
    /// **只经 [`Self::set_window_open`] 改写**——它同时更新 `window_visible` 唤醒闸门
    /// （[`GuiFrameSink`] 在引擎线程无锁读）。
    pub window_open: bool,
    /// [`Self::window_open`] 的镜像，交给 [`GuiFrameSink`] 作为唤醒闸门。
    ///
    /// 关窗后会话仍在引擎里跑（画面照常解码进共享槽，供「显示窗口」立即恢复），但帧通道
    /// **不能再对已销毁的 viewport 调 `request_repaint_of`**（见 [`GuiFrameSink::wakeup`]）。
    window_visible: Arc<AtomicBool>,
    /// 本帧 [`Self::capture_input`] 是否真的运行过。回调开头清零、捕获时置 true，回调结尾据它决定
    /// 是否补发输入抬起（取代过去靠 egui 输入时间戳戳记的做法——独立窗口后不再有「每帧唯一入口」）。
    pub capture_this_frame: bool,
    /// 画面缩放档位（持久化镜像，见 `GuiPrefs::remote_view_scale`）。
    pub scale: ViewScale,
    /// 帧率**上限**（持久化镜像，见 `GuiPrefs::remote_frame_rate`）。
    ///
    /// 会话开始时自动下发一次（见 [`Self::reconcile`] 的 `frame_rate_sent`）。
    pub frame_rate: u8,
    /// 本会话是否已把帧率下发给被控端；会话结束时复位，下一场重新下发。
    frame_rate_sent: bool,
    /// 控制中心当前展开的下拉面板（不落盘，会话结束时关闭）。
    ///
    /// 面板是浮在画面之上的浮层：展开期间 [`Self::capture_input`] 直接返回、工具条也不自动隐藏
    /// （同锁屏确认的门控），否则点面板控件的点击/按键会被同时注入远端。
    pub panel: Option<ControlPanelKind>,
    /// 会话顶部条上一帧的实测矩形（多会话时是标签条；单会话时是 40px 标题条；点面板外
    /// 关闭的判据之一）。
    ///
    /// 瞬态：每帧渲染时覆盖；会话切换（[`Self::reset_session`]）清空。
    pub tab_strip_rect: Option<egui::Rect>,
    /// 控制中心胶囊上一帧的实测矩形（点面板外关闭的判据之一，与 [`Self::panel_rect`] 一起用）。
    ///
    /// 瞬态：每帧渲染时覆盖；会话切换清空。
    pub capsule_rect: Option<egui::Rect>,
    /// 当前打开的下拉面板上一帧的实测矩形（点面板外关闭的判据）。
    ///
    /// 瞬态：每帧渲染时覆盖（面板关闭时为 `None`）；会话切换清空。
    pub panel_rect: Option<egui::Rect>,
    /// 面板入场动画的起点（`(本帧面板种类, 开始时刻)`）：种类变化即重新从 -8px 滑入（160ms）。
    ///
    /// 瞬态：仅用于 v2 §4.4 的入场动效；品种切换（换栏直切）时重新计时。
    pub panel_anim: Option<(ControlPanelKind, Instant)>,
    /// 首次操作提示（`session_hint`）本次开始展示的时刻（6s 自动消失，不持久化）。
    ///
    /// 瞬态：`reset_session` 清空；用户点「知道了」后置 `session_hint_dismissed`（持久化）。
    pub hint_shown_at: Option<Instant>,
    /// 「测延迟」按钮最后一次点击的时刻（1.2s 内按钮文字显示「已发送」）。
    ///
    /// 瞬态：`reset_session` 清空，避免新会话沿用上一场的「已发送」。
    pub ping_sent_at: Option<Instant>,
    /// 锁屏二次确认弹层开关，不落盘（纯运行时状态：会话结束时关闭）。
    ///
    /// 工具条上的锁屏按钮只把它置 true，由 `session_window` 画确认弹层——弹层打开期间
    /// [`Self::capture_input`] 直接返回，Esc 也只关弹层、不退出全屏。
    pub confirm_lock: bool,
    /// 首次会话操作提示是否已关闭（**持久化镜像**，见 `GuiPrefs::remote_session_hint_dismissed`）。
    ///
    /// 跨会话保留：用户点过一次「知道了」之后不再显示；`GuiApp::sync_display_prefs` 回写 `gui.toml`。
    pub session_hint_dismissed: bool,
    /// 本场会话是否已因「仅文件传输」模式自动展开过侧栏（每场只自动展开一次）。
    pub file_transfer_side_opened: bool,
    /// 画质档位（持久化镜像，见 `GuiPrefs::remote_quality`）。
    ///
    /// 会话开始时自动下发一次（见 [`Self::reconcile`] 的 `quality_sent`）。
    pub quality: QualityPreset,
    /// 本会话是否已把画质下发给被控端；会话结束时复位，下一场重新下发。
    quality_sent: bool,
    /// 控制端：是否优先请求 H.265/HEVC（**持久化镜像**，见 `GuiPrefs::remote_prefer_h265`）。
    ///
    /// 由会话设置弹窗改它，`GuiApp::sync_display_prefs` 每帧比对后回写 `gui.toml` 并下发引擎
    /// （`set_controller_prefer_h265`）；引擎只在**会话开始时**读取该请求，故本场先用旧值、
    /// 下一次连接生效。
    pub prefer_h265: bool,
    /// 控制端：是否优先请求 4:4:4（**持久化镜像**，见 `GuiPrefs::remote_prefer_444`）。
    ///
    /// 与 [`Self::prefer_h265`] 同为会话开始时的请求偏好：回写路径同上，下次连接生效；
    /// 对端未允许 4:4:4 时由对端忽略并回退 H.265/H.264。
    pub prefer_444: bool,
    /// 控制端**放大锐化**开关（持久化镜像，见 `GuiPrefs::remote_sharpen`）。
    ///
    /// 只影响本机上屏的 GPU 着色器（CAS-Y），不上线；`GuiApp::sync_display_prefs` 回写 `gui.toml`。
    pub sharpen: bool,
    /// 放大锐化**强度**（百分比 0–100，持久化镜像，见 `GuiPrefs::remote_sharpen_strength`）。
    pub sharpen_strength: u8,
    /// 放大增强算法（持久化镜像，见 `GuiPrefs::remote_upscale_mode`）。
    pub upscale_mode: crate::prefs::UpscaleMode,
    /// 控制端是否请求转发声音（持久化镜像，见 `GuiPrefs::remote_audio_enabled`）。
    ///
    /// 工具条扬声器改它并调用 `RemoteManager::set_audio_enabled`（同时作用于当前会话与
    /// 下一次会话）；`GuiApp::sync_display_prefs` 回写 `gui.toml`。
    pub audio_enabled: bool,
    /// 本机播放音量（0–100，持久化镜像，见 `GuiPrefs::remote_audio_volume`）。
    pub audio_volume: u8,
    /// 窗口尺寸档位（持久化镜像）。
    pub window_size: WindowSize,
    /// 当前应下发给子窗口的内尺寸（builder 里带着它，变化时 `patch` 会自动发 `InnerSize`）。
    pub inner_size: egui::Vec2,
    /// 工具条当前是否可见（自动隐藏的运行时状态）。
    pub toolbar_visible: bool,
    /// 最近一次指针活动时刻（工具条自动隐藏计时）。
    pub last_pointer_move: Instant,
    /// 工具条是否自动隐藏（**持久化镜像**，见 `GuiPrefs::remote_toolbar_autohide`）。
    ///
    /// 工具条上的开关改它，`GuiApp::sync_display_prefs` 每帧比对后回写 `gui.toml`。
    pub toolbar_autohide: bool,
    /// 工具条是否**手动收起**（顶部只留一枚延迟胶囊；**持久化镜像**，见
    /// `GuiPrefs::remote_toolbar_collapsed`）。
    ///
    /// 与 [`Self::toolbar_visible`] 是两件事：后者是自动隐藏**算出来**的运行时结果，前者是用户的
    /// 显式选择。收起态根本不参与自动隐藏——胶囊已经小到不挡画面，再淡出反而让「只看延迟」落空。
    pub toolbar_collapsed: bool,
    /// 工具条浮层**上一帧**的实测矩形（热区判据：指针是否停在工具条上）。
    ///
    /// 工具条是浮在画面之上的 `egui::Area`，隐现不影响布局；但「指针是否停在按钮上」仍要用实测
    /// 矩形，而不是硬编码高度。展开时是贴顶面板，收起/隐藏时是那枚小胶囊。首帧尚未测得时为
    /// `None`（用兜底矩形）。
    pub toolbar_rect: Option<egui::Rect>,
    /// 统计角标是否常显（持久化镜像）。
    pub stats_overlay: bool,
    /// 统计角标是否显示**详细指标**（持久化镜像，见 `GuiPrefs::remote_stats_detail`）。
    ///
    /// 与 [`Self::stats_overlay`] 一样是跨会话保留的展示偏好：`reset_session` / `begin_session`
    /// **不得**清它（它不是本场会话的读数）。
    pub stats_detail: bool,
    /// 剪贴板自动同步开关（持久化镜像）。
    pub clipboard_sync_enabled: bool,
    /// 自动同步去重状态机；仅同步开启时存在（关闭 / 换会话时置 `None`，下次启用重建）。
    pub(crate) clipboard_sync: Option<ClipboardSync>,
    /// 独占键盘：键盘事件全部发给远端，忽略本端 Ctrl+C 之类（退出组合键 `Ctrl/Cmd+Alt+Shift+K`
    /// 除外，命中即关闭独占，见 [`Self::capture_input`]）。
    pub exclusive_keyboard: bool,
    /// 右侧（剪贴板 / 文件）面板是否展开。
    pub side_panel_open: bool,
    /// 当前是否全屏（由 viewport 信息同步，供 `Esc` 退出全屏的判定）。
    pub fullscreen: bool,
    /// 上一帧本会话窗口是否获得焦点（只用于识别「失焦 → 聚焦」跳变，见 `session_window`）。
    pub(crate) window_focused: bool,
    /// 是否已锁定初始窗口尺寸（远端首帧到达后置 true，之后不跟用户拖拽打架）。
    pub(crate) size_initialized: bool,
    /// 当前（控制器）会话 ID；用于识别新会话：开窗、复位、重开统计。
    pub(super) last_session_id: Option<String>,
    /// 断线自动重连状态机（用户在窗口里点「立即重试 / 停止」也直接改它）。
    pub reconnect: ReconnectState,
    /// 重连状态机本帧的展示文案（由 [`Self::reconcile`] 算好，UI 只读）。
    pub reconnect_note: Option<String>,
    /// 是否正在重连（展示用，含按钮的可用性）。
    pub reconnect_active: bool,
    /// 帧率（每秒结算一次）。
    pub fps: u32,
    /// 上一次结算帧率时的累计帧数基线。
    fps_base: u32,
    /// 上一次结算帧率的时刻（`None` = 尚未开始统计）。
    fps_since: Option<Instant>,
    /// 关键帧请求速率（每秒结算一次；累计值来自 [`RemoteUiState::keyframe_requests`]）。
    ///
    /// 与 [`Self::fps`] 同一套「累计值差分」手法：管理面只维护累计计数，UI 每秒求一次差。
    pub keyframe_rate: u32,
    /// 上一次结算关键帧请求速率时的累计值基线。
    keyframe_base: u32,
    /// 上一次结算关键帧请求速率的时刻（`None` = 尚未开始统计）。
    keyframe_since: Option<Instant>,
    /// 本次会话累计转达的输入事件数（[`Self::forward_input`] 自增，用于结算速率）。
    input_count: u32,
    /// 上一次结算输入速率时的累计事件数基线。
    input_base: u32,
    /// 输入事件速率（每秒结算一次）——展示在会话统计角标里，用来一眼分辨「UI 压根没产生事件」与
    /// 「事件已经注入、但远端没反应」。
    pub input_rate: u32,
    /// 上一次结算输入速率的时刻（`None` = 尚未开始统计）。
    input_since: Option<Instant>,
}

impl RemoteView {
    /// 构造空视图（展示偏好取各自默认值）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Mutex::new(FrameState::default())),
            texture: None,
            tex_size: (0, 0),
            wgpu_target_format: None,
            last_paint: None,
            view_scale_permille: 0,
            last_presented_frames: 0,
            present_window: rust_tunnel_remote::latency::LatencyWindow::new(),
            present_window_at: Instant::now(),
            nv12_key: None,
            selected_display: None,
            inputs: super::SessionInputs::default(),
            last_mouse: None,
            pan_anchor: None,
            gate: InputGate::default(),
            wheel: WheelAccumulator::default(),
            clipboard_read: Arc::new(Mutex::new(None)),
            clipboard_read_gen: 0,
            #[cfg(target_os = "windows")]
            clipboard_seq_gate: ClipboardSequenceGate::default(),
            window_open: false,
            window_visible: Arc::new(AtomicBool::new(false)),
            capture_this_frame: false,
            scale: ViewScale::default(),
            frame_rate: DEFAULT_FRAME_RATE,
            frame_rate_sent: false,
            panel: None,
            tab_strip_rect: None,
            capsule_rect: None,
            panel_rect: None,
            panel_anim: None,
            hint_shown_at: None,
            ping_sent_at: None,
            confirm_lock: false,
            session_hint_dismissed: false,
            file_transfer_side_opened: false,
            quality: QualityPreset::default(),
            quality_sent: false,
            // 与 `GuiPrefs` 的默认一致：优先 H.265 开、文字优先（4:4:4）关。
            prefer_h265: true,
            prefer_444: false,
            sharpen: true,
            sharpen_strength: nv12_renderer::CAS_SHARPEN_DEFAULT_PERCENT,
            upscale_mode: crate::prefs::UpscaleMode::default(),
            audio_enabled: true,
            audio_volume: 100,
            window_size: WindowSize::default(),
            inner_size: egui::vec2(960.0, 600.0),
            toolbar_visible: true,
            last_pointer_move: Instant::now(),
            toolbar_autohide: false,
            toolbar_collapsed: false,
            toolbar_rect: None,
            stats_overlay: false,
            stats_detail: false,
            clipboard_sync_enabled: false,
            clipboard_sync: None,
            exclusive_keyboard: false,
            side_panel_open: false,
            fullscreen: false,
            window_focused: false,
            size_initialized: false,
            last_session_id: None,
            reconnect: ReconnectState::default(),
            reconnect_note: None,
            reconnect_active: false,
            fps: 0,
            fps_base: 0,
            fps_since: None,
            keyframe_rate: 0,
            keyframe_base: 0,
            keyframe_since: None,
            input_count: 0,
            input_base: 0,
            input_rate: 0,
            input_since: None,
        }
    }

    /// 从持久化偏好构造，把展示档位（缩放 / 窗口尺寸 / 角标 / 剪贴板同步 / 工具条自动隐藏与
    /// 收起态）按上次的选择种下。
    ///
    /// 这些字段在 `RemoteView` 上是**运行时镜像**：工具条改它们，`GuiApp` 每帧比对后回写
    /// `gui.toml`（见其 `sync_display_prefs`）。之所以镜像而非直接读偏好，是因为改动发生在
    /// deferred viewport 的回调里——那个回调与 `GuiApp::update` 不在同一时刻执行，只能靠共享状态传回。
    ///
    /// `wgpu_target_format` 来自 `eframe::CreationContext::wgpu_render_state`：`Some` 表示本次
    /// 运行在 wgpu 上，NV12 帧可以走 GPU 着色器上屏；`None`（Glow）则沿用 CPU 回退。
    #[must_use]
    pub fn from_prefs(
        prefs: &crate::prefs::GuiPrefs,
        wgpu_target_format: Option<egui_wgpu::wgpu::TextureFormat>,
    ) -> Self {
        let mut view = Self::new();
        view.wgpu_target_format = wgpu_target_format;
        view.scale = prefs.remote_view_scale;
        view.window_size = prefs.remote_window_size;
        view.stats_overlay = prefs.remote_stats_overlay;
        view.stats_detail = prefs.remote_stats_detail;
        view.clipboard_sync_enabled = prefs.remote_clipboard_sync;
        view.toolbar_autohide = prefs.remote_toolbar_autohide;
        view.toolbar_collapsed = prefs.remote_toolbar_collapsed;
        view.frame_rate = prefs.remote_frame_rate;
        view.quality = prefs.remote_quality;
        view.sharpen = prefs.remote_sharpen;
        view.sharpen_strength = prefs.remote_sharpen_strength.min(100);
        view.upscale_mode = prefs.remote_upscale_mode;
        view.audio_enabled = prefs.remote_audio_enabled;
        view.audio_volume = prefs.remote_audio_volume.min(100);
        view.session_hint_dismissed = prefs.remote_session_hint_dismissed;
        view.prefer_h265 = prefs.remote_prefer_h265;
        view.prefer_444 = prefs.remote_prefer_444;
        view
    }

    /// 当前画面（纹理）的像素尺寸；尚未收到任何帧时为 `(0, 0)`。
    #[must_use]
    pub fn frame_dims(&self) -> (u32, u32) {
        self.tex_size
    }

    /// 最近一次成功上屏画面的**被控端采集时刻**（µs，被控端单调时钟）。
    ///
    /// 统计角标用它算「采集 → 上屏」端到端延迟（见 `ui::session_window::stats_overlay`）。
    /// `None` = 还没有画面，或对端未带时间戳。
    #[must_use]
    pub fn last_capture_ts_us(&self) -> Option<u64> {
        self.shared.lock().map_or_else(
            |e| e.into_inner().last_capture_ts_us,
            |guard| guard.last_capture_ts_us,
        )
    }

    /// 远端当前的光标形状（协议 v9；`None` = 还没收到 / 对端平台不支持）。
    ///
    /// 只在**完全控制**模式的 [`Self::capture_input`] 里用于设置 egui 光标图标；仅观看 /
    /// 仅文件传输不调用它，保持本机默认光标。
    pub(super) fn cursor_shape(&self) -> Option<CursorShape> {
        self.shared
            .lock()
            .map_or_else(|e| e.into_inner().cursor_shape, |guard| guard.cursor_shape)
    }

    /// 本端上屏渲染后端的中文标签（统计角标 A4）。
    ///
    /// `wgpu_target_format` 为 `Some` 表示 NV12 帧经 wgpu 着色器在 GPU 上完成 BT.709 转换与缩放；
    /// `None` 是 Glow 下的 CPU 回退（先转 RGBA 再上传纹理）。
    #[must_use]
    pub fn render_backend(&self) -> &'static str {
        if self.wgpu_target_format.is_some() {
            "wgpu（GPU）"
        } else {
            "glow（CPU）"
        }
    }

    /// 与帧通道共享的画面槽句柄（[`crate::remote::sessions`] 的帧工厂为新会话构造 [`GuiFrameSink`] 时克隆）。
    pub(crate) fn shared_frames(&self) -> Arc<Mutex<FrameState>> {
        Arc::clone(&self.shared)
    }

    /// 帧通道唤醒闸门句柄（与 [`Self::window_open`] 同源，见 [`GuiFrameSink::wakeup`]）。
    pub(crate) fn window_visible_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.window_visible)
    }

    /// 取本视图当前的「持久化展示档位」镜像（见 [`ViewPrefs`]）。
    ///
    /// 多开后每场会话的视图各持一份镜像，`GuiApp::sync_display_prefs` 靠它判断哪个视图被
    /// 用户刚改过、再把结果广播给其余视图。
    #[must_use]
    pub fn view_prefs(&self) -> ViewPrefs {
        ViewPrefs {
            scale: self.scale,
            window_size: self.window_size,
            stats_overlay: self.stats_overlay,
            stats_detail: self.stats_detail,
            clipboard_sync_enabled: self.clipboard_sync_enabled,
            toolbar_autohide: self.toolbar_autohide,
            toolbar_collapsed: self.toolbar_collapsed,
            frame_rate: self.frame_rate,
            quality: self.quality,
            sharpen: self.sharpen,
            sharpen_strength: self.sharpen_strength,
            upscale_mode: self.upscale_mode,
            audio_enabled: self.audio_enabled,
            audio_volume: self.audio_volume,
            session_hint_dismissed: self.session_hint_dismissed,
            prefer_h265: self.prefer_h265,
            prefer_444: self.prefer_444,
        }
    }

    /// 把另一份展示档位镜像写进本视图（`GuiApp::sync_display_prefs` 广播用）。
    ///
    /// 只改**本地镜像**，不向引擎下发：各会话已按自己开场时的值协商好了画质/帧率/声音；
    /// 用户在某场会话里改档由那一场自己的工具条/设置即时下发，这里仅让其它窗口的显示同步。
    /// 工具条收起/展开走 [`Self::collapse_toolbar`] / [`Self::expand_toolbar`]——直接改字段会让
    /// `toolbar_visible` 与 `toolbar_collapsed` 不同步。
    pub fn apply_view_prefs(&mut self, prefs: &ViewPrefs) {
        self.scale = prefs.scale;
        self.window_size = prefs.window_size;
        self.stats_overlay = prefs.stats_overlay;
        self.stats_detail = prefs.stats_detail;
        self.clipboard_sync_enabled = prefs.clipboard_sync_enabled;
        self.toolbar_autohide = prefs.toolbar_autohide;
        if prefs.toolbar_collapsed != self.toolbar_collapsed {
            if prefs.toolbar_collapsed {
                self.collapse_toolbar();
            } else {
                self.expand_toolbar();
            }
        }
        self.frame_rate = prefs.frame_rate;
        self.quality = prefs.quality;
        self.sharpen = prefs.sharpen;
        self.sharpen_strength = prefs.sharpen_strength.min(100);
        self.upscale_mode = prefs.upscale_mode;
        self.audio_enabled = prefs.audio_enabled;
        self.audio_volume = prefs.audio_volume.min(100);
        self.session_hint_dismissed = prefs.session_hint_dismissed;
        self.prefer_h265 = prefs.prefer_h265;
        self.prefer_444 = prefs.prefer_444;
    }

    /// 会话结束后清空纹理与输入门控状态。
    ///
    /// 这里**不**补发抬起：会话已经结束，引擎会丢弃输入事件。会话仍在、只是退出「完全控制」
    /// 捕获的场景由窗口回调结尾的收敛逻辑负责补发抬起。
    pub fn reset_session(&mut self) {
        // 上一场正在呈现的零拷贝 GPU 帧先补发 release（每帧只生效一次；没画过则只发信号）。
        release_gpu_paint(self.last_paint.as_ref());
        self.texture = None;
        self.tex_size = (0, 0);
        self.last_paint = None;
        self.view_scale_permille = 0;
        self.nv12_key = None;
        self.last_mouse = None;
        // 平移手势属于上一场会话：锚点留着的话，下一场第一次中键拖动会在没有任何按下时平移。
        self.pan_anchor = None;
        self.gate.reset();
        // 滚轮余量属于上一场会话（换算基准可能也不同），留着会让新会话首个滚轮多滚半格。
        self.wheel.reset();
        self.capture_this_frame = false;
        self.selected_display = None;
        // 新会话要重新下发一次帧率偏好（见 `reconcile` 的自动下发）。
        self.frame_rate_sent = false;
        // 画质同理；设置弹窗属于上一场的 UI 状态，不应带到下一场。
        self.quality_sent = false;
        // 控制中心面板、顶部条/胶囊/面板矩形与提示计时都属于上一场的 UI 状态：不带进下一场。
        self.panel = None;
        self.tab_strip_rect = None;
        self.capsule_rect = None;
        self.panel_rect = None;
        self.panel_anim = None;
        self.hint_shown_at = None;
        self.ping_sent_at = None;
        self.confirm_lock = false;
        self.file_transfer_side_opened = false;
        self.window_focused = false;
        // 本机文件浏览器的展开态与目录列表属于上一场会话的 UI 状态；传输采样也随会话作废。
        // （`session_hint_dismissed` 是跨会话的持久化镜像，**不在这里复位**。）
        self.inputs.reset_picker();
        // 采集时刻属于**上一场会话**：不清掉的话，新会话首帧到达前角标会用旧时间戳
        // 配新会话的时钟偏差，算出一个虚假的「采集→上屏」延迟。远端光标形状同理：
        // 新会话在收到第一条 `CursorShape` 之前必须是默认箭头，不能沿用上一场的形状。
        let mut stale_gpu = None;
        if let Ok(mut guard) = self.shared.lock() {
            // 跨会话残留的画面必须全部丢弃：旧 `latest`（RGBA/VP9）与旧 `composite`
            // （NV12/H.264）都会在 `upload()` 里被当成当前帧画出来。否则重连后新会话首帧
            // 到达前会直接显示上一场最后一帧；若新会话解码/关键帧链异常，旧画面就会一直
            // 冻在窗口里（鼠标输入仍走独立通道，看起来「能点但画面不动」）。
            guard.latest = None;
            guard.composite = None;
            // 待呈现的零拷贝 GPU 帧同样作废；锁外补发 release（解码器 slot 环不能被卡住）。
            stale_gpu = guard.gpu.take();
            guard.displays.clear();
            guard.closed = None;
            guard.clipboard_in = None;
            guard.last_capture_ts_us = None;
            guard.cursor_shape = None;
            guard.patch_count = 0;
            // 诊断：`frame_count` 跨会话累计，把上屏基线对齐到当前值，并清掉上一场的到达时刻——
            // 否则新会话首帧会用旧时刻算出一个虚假的「到达 → 上屏」。
            guard.arrived_at = None;
            self.last_presented_frames = guard.frame_count;
        }
        if let Some(old) = stale_gpu {
            zero_copy::release_present(&old);
        }
        // 收件箱里上一场遗留的 GPU 帧逐帧补发 release，并清掉消费端按句柄缓存的对象
        //（新会话的解码器会创建新的共享句柄，旧缓存不能复用）。
        zero_copy::reset_session();
        self.present_window.clear();
        self.present_window_at = Instant::now();
        // GPU 回调的上屏埋点同样按会话隔离：新会话的 present_ms 不能混入上一场的样本。
        present_stats::reset();
        // 输入计数一并归零（与 `fps` 同属「本会话」的读数，见 `begin_session` / `end_session`）。
        self.input_count = 0;
        self.input_base = 0;
        self.input_rate = 0;
        self.input_since = None;
        // 本机剪贴板读取结果属于上一会话：清空槽位，并推进「代」以作废在途读取——后台线程若在
        // 复位之后才写回旧结果，其代号与当前不符，会被 `take_clipboard_read` 丢弃，不会流入下一
        // 个会话的输入框。
        if let Ok(mut guard) = self.clipboard_read.lock() {
            *guard = None;
        }
        self.clipboard_read_gen = self.clipboard_read_gen.wrapping_add(1);
        // Windows 剪贴板序列号门控一并复位：新会话第一次轮询必须真正读一次本机剪贴板
        // （即使系统剪贴板内容与上一会话结束时相同）。
        #[cfg(target_os = "windows")]
        self.clipboard_seq_gate.reset();
    }

    /// 当前显示器列表（引擎下发）。
    #[must_use]
    pub fn displays(&self) -> Vec<DisplayInfo> {
        self.shared.lock().map_or_else(
            |e| e.into_inner().displays.clone(),
            |guard| guard.displays.clone(),
        )
    }

    /// 输入坐标应映射到的目标尺寸。
    ///
    /// **必须用所选显示器的尺寸（[`DisplayInfo`]），而不是纹理像素尺寸**：注入端（`enigo`）与
    /// 显示器原点查询（`xcap`）用的是同一套「全局显示坐标」，而纹理是**编码坐标系**下的尺寸——
    /// 「流畅」档缩放到一半（`scale = 0.5`），高 DPI 屏上还会与物理像素再差一个缩放因子。按纹理
    /// 像素算坐标会让注入坐标整体偏移（偏差与这些缩放因子同阶，鼠标落点明显不对）。
    /// 显示器尺寸未知（列表尚未到达、读取失败或为零）时退回纹理尺寸。
    fn input_target_size(&self, display: u32) -> (u32, u32) {
        self.displays()
            .into_iter()
            .find(|d| d.id == display)
            .map(|d| (d.width, d.height))
            .filter(|(w, h)| *w > 0 && *h > 0)
            .unwrap_or(self.tex_size)
    }

    /// 当前观看的显示器编号。
    #[must_use]
    pub fn selected_display(&self) -> Option<u32> {
        self.selected_display
    }

    /// 当前帧率上限（30 / 60）。
    #[must_use]
    pub fn frame_rate(&self) -> u8 {
        self.frame_rate
    }

    /// 切换帧率上限：更新本地镜像（由父窗口回写 `gui.toml`）并立刻下发给被控端。
    ///
    /// 会话建立时的自动下发走 [`Self::reconcile`]，与本方法共用同一个偏好值。
    pub fn set_frame_rate(&mut self, fps: u8, session: &SessionHandle) {
        self.frame_rate = fps;
        session.set_frame_rate(fps);
    }

    /// 切换画质档位：更新本地镜像（由父窗口回写 `gui.toml`）并立刻下发给被控端。
    ///
    /// 会话建立时的自动下发走 [`Self::reconcile`]，与本方法共用同一个偏好值。
    pub fn set_quality(&mut self, preset: QualityPreset, session: &SessionHandle) {
        self.quality = preset;
        session.set_quality(preset);
    }

    /// 收起顶部工具条：画面之上只留一枚延迟胶囊（见 `ui::session_window` 的 `collapsed_pill`）。
    ///
    /// 用户嫌工具条挡画面时用；收起是**显式选择**，跨会话保留（`GuiPrefs::remote_toolbar_collapsed`）。
    pub fn collapse_toolbar(&mut self) {
        self.toolbar_collapsed = true;
        // 收起态不画展开工具条，可见性同步归位；展开时由 [`Self::expand_toolbar`] 重新置 true。
        self.toolbar_visible = false;
        // 面板只能从顶栏的栏目按钮打开，而折叠态不画顶栏——不收起来的话面板会孤零零地悬在
        // 一枚胶囊下面（02 §6.5「折叠态 + 面板打开：不可能同时成立」）。
        self.panel = None;
    }

    /// 从收起态展开工具条，并把自动隐藏计时重置到现在——用户刚点过，就该完整停留一个窗口。
    pub fn expand_toolbar(&mut self) {
        self.toolbar_collapsed = false;
        self.toolbar_visible = true;
        self.last_pointer_move = Instant::now();
    }

    /// 会话窗口的本地输入态（可编辑）。
    pub fn inputs_mut(&mut self) -> &mut SessionInputs {
        &mut self.inputs
    }

    /// 取走最近收到的对端剪贴板文本（取走即清）。
    pub fn take_clipboard(&mut self) -> Option<String> {
        let mut guard = self.shared.lock().ok()?;
        guard.clipboard_in.take()
    }

    /// 切换观看的显示器：同步引擎，并作废本地纹理（新显示器尺寸不同，等下一个关键帧重建）。
    pub fn set_selected_display(&mut self, id: u32, session: &SessionHandle) {
        if self.selected_display != Some(id) {
            self.selected_display = Some(id);
            self.texture = None;
            self.tex_size = (0, 0);
            // 正在呈现的零拷贝 GPU 帧随切换作废：先补发 release 再清掉 last_paint。
            release_gpu_paint(self.last_paint.as_ref());
            self.last_paint = None;
            self.nv12_key = None;
            // 引擎会据此强制下一个关键帧（尺寸变了，差分基准失效）。
            session.select_display(id);
        }
    }

    /// 把最新画面落到纹理/GPU 回调，返回本帧要画的 [`FramePaint`]；无新画面时返回上一帧。
    ///
    /// VP9 给 RGBA 整帧；Windows H.264 硬件路径给**共享的** NV12 合成帧（[`CompositeFrame`]）
    /// 或零拷贝 GPU 共享帧（[`GpuPresentFrame`]）。NV12 在 wgpu 渲染器下直接交给着色器（Y/UV
    /// 两张纹理 + BT.709 转换，GPU 负责缩放）：这里只做一次指针级 `Arc` 克隆，**不复制像素**，
    /// 补丁的脏矩形由渲染线程 `prepare` 取走；GPU 共享帧同样只传 `Arc`，由 `ZeroCopyCallback`
    /// 经 DX12 导入采样。没有 wgpu（Glow / 无 render state）时保留 CPU 回退，整帧转成 RGBA——
    /// 只在内容变化时重转。
    pub fn upload(&mut self, ctx: &egui::Context) -> Option<FramePaint> {
        // 一次取锁拿齐本帧要用的东西（`latest` / `composite` / `gpu` / 诊断计数）——原来分两次
        // 加锁，两次之间到达的新帧会让两条路径看到不同代的内容。
        let (frame, composite, gpu, frame_count, arrived_at) = match self.shared.lock() {
            Ok(mut guard) => (
                guard.latest.take(),
                guard.composite.clone(),
                guard.gpu.take(),
                guard.frame_count,
                guard.arrived_at,
            ),
            Err(_) => (None, None, None, 0, None),
        };
        // 诊断：到达 → 本次重绘的上屏调度延迟（见 `rust_tunnel_remote::latency` 的
        // `Stage::Present`）。只在有新画面时采样；每秒一行汇总。
        if frame_count != self.last_presented_frames {
            self.last_presented_frames = frame_count;
            if let Some(arrived_at) = arrived_at {
                let present_us =
                    u64::try_from(arrived_at.elapsed().as_micros()).unwrap_or(u64::MAX);
                if rust_tunnel_remote::latency::enabled() {
                    self.present_window
                        .record(rust_tunnel_remote::latency::Stage::Present, present_us);
                    if rust_tunnel_remote::latency::frame_logs()
                        || present_us > rust_tunnel_remote::latency::slow_threshold_us()
                    {
                        tracing::info!(
                            target: "latency",
                            "present frames={} present_us={}",
                            frame_count,
                            present_us
                        );
                    }
                    if self.present_window_at.elapsed() >= Duration::from_secs(1) {
                        let summary = self.present_window.summary();
                        self.present_window.clear();
                        self.present_window_at = Instant::now();
                        if !summary.is_empty() {
                            tracing::info!(
                                target: "latency",
                                "present_summary {}",
                                summary
                            );
                        }
                    }
                }
            }
        }
        if let Some(frame) = frame {
            if let Some((pixel_w, pixel_h)) = valid_frame_dims(&frame) {
                if let Some(image) = frame_to_image(&frame, pixel_w, pixel_h) {
                    // 画面从 GPU 共享帧切成 RGBA 帧：旧 GPU 呈现帧不再重绘，先补发 release。
                    release_gpu_paint(self.last_paint.as_ref());
                    self.upload_texture(ctx, image, frame.width, frame.height);
                }
            }
        }

        // 1.5) 零拷贝 GPU 共享帧（H.264/H.265 GpuShared → DX12 导入 + 着色器上屏）。
        if let Some(gpu) = gpu {
            let (width, height) = (gpu.width(), gpu.height());
            self.tex_size = (width, height);
            if let Some(target_format) = self.wgpu_target_format {
                // 新 GPU 帧替换旧的 GPU 呈现帧：旧帧在上一 egui 帧的绘制早已提交，这里补发的
                // 「状态回退屏障 + release 信号」排在它之后（见 `zero_copy::release_present`）。
                release_gpu_paint(self.last_paint.as_ref());
                let paint = FramePaint::Gpu {
                    frame: gpu,
                    width,
                    height,
                    target_format,
                };
                self.last_paint = Some(paint.clone());
                return Some(paint);
            }
            // 没有 wgpu（Glow）：无法导入共享纹理，立刻交还 release（解码器下一帧退回 NV12）。
            zero_copy::release_present(&gpu);
        }

        // 2) NV12 共享合成帧（全帧 + 补丁）。
        let Some(frame) = composite else {
            return self.last_paint.clone();
        };
        // NV12 画面开始呈现：若 `last_paint` 还是零拷贝 GPU 帧，先补发它的 release。
        release_gpu_paint(self.last_paint.as_ref());
        let (width, height) = frame.dims();
        self.tex_size = (width, height);
        if let Some(target_format) = self.wgpu_target_format {
            let paint = FramePaint::Nv12 {
                frame,
                width,
                height,
                target_format,
            };
            self.last_paint = Some(paint.clone());
            return Some(paint);
        }

        // 无 wgpu：CPU 回退（过渡路径）。整帧 NV12→RGBA 很贵，故按内容标识去重。
        let key = (frame.generation(), frame.version());
        if self.nv12_key != Some(key) {
            let converted = frame.with_data(|nv12| {
                nv12_to_color_image(
                    nv12,
                    width,
                    height,
                    usize::try_from(width).unwrap_or(0),
                    usize::try_from(height).unwrap_or(0),
                )
            });
            if let Some(image) = converted {
                self.upload_texture(ctx, image, width, height);
            }
            self.nv12_key = Some(key);
        }
        self.last_paint.clone()
    }

    /// 把 RGBA 图像落到 egui 纹理，并把 `last_paint` 更新为纹理表述。
    fn upload_texture(
        &mut self,
        ctx: &egui::Context,
        image: egui::ColorImage,
        width: u32,
        height: u32,
    ) {
        if self.texture.is_some() && self.tex_size == (width, height) {
            if let Some(texture) = self.texture.as_mut() {
                texture.set(image, egui::TextureOptions::LINEAR);
            }
        } else {
            self.texture =
                Some(ctx.load_texture("remote-frame", image, egui::TextureOptions::LINEAR));
        }
        self.tex_size = (width, height);
        self.last_paint = self.texture.as_ref().map(|texture| FramePaint::Texture {
            id: texture.id(),
            width,
            height,
        });
    }

    /// 捕获会话窗口内的鼠标/键盘并转成 [`InputEvent`] 投递给引擎。
    ///
    /// `rect` 为画面显示区域；鼠标坐标从窗口内显示区域**反变换**到远程屏幕坐标（画面可能被等比
    /// 缩放）。目标坐标系是**所选显示器的尺寸**（见 [`Self::input_target_size`]），不是纹理像素
    /// 尺寸——纹理处在编码坐标系里（可能被缩放），用它算坐标会让注入落到错误位置。
    ///
    /// 「指针是否在画面上」的判据是 **`rect ∩ ui.clip_rect()` 包含指针位置**，**且**该位置最上层的
    /// 可交互 area 是本面板（挡住画面的浮层不算画面，见 `capture_input` 里的注释）。事件来源是
    /// **整窗**的，故按键/滚轮/键盘都要经 [`InputGate`] 门控（详见其文档）：鼠标按下只在指针位于
    /// 画面上时转达、抬起只要曾转达过就无条件转达；滚轮只在指针位于画面上时转达；键盘只在窗口
    /// 有焦点且无控件吃键盘输入时转达。鼠标键按下/抬起直接取 `i.events` 里的 `PointerButton`
    /// **边沿**（电平式 `button_down()` 会吞掉整帧内完成的短按，见 [`InputGate::mouse_button`]）。
    #[expect(
        clippy::too_many_lines,
        reason = "输入捕获按事件类型逐段处理；拆成子函数会让「指针在不在画面上」这份共享判据与各门控状态更难对齐"
    )]
    pub fn capture_input(&mut self, ui: &egui::Ui, session: &SessionHandle, rect: egui::Rect) {
        // 独占键盘的退出组合键**先**拦截：命中即关闭独占、本帧不转发任何输入（组合键不能泄给远端）。
        // 不置 `capture_this_frame`，让窗口回调在本帧补发一次抬起——刚改了键盘语义，先松开最安全。
        if self.exclusive_keyboard && exit_combo_pressed(ui.ctx()) {
            self.exclusive_keyboard = false;
            self.pan_anchor = None;
            return;
        }
        // 控制中心面板 / 锁屏确认弹窗打开期间不转发任何输入：浮层悬在画面之上，
        // 点击/按键都只属于本地 UI。本帧不置 `capture_this_frame`，窗口回调会据此补发一次按键抬起。
        if self.panel.is_some() || self.confirm_lock {
            self.pan_anchor = None;
            return;
        }
        // 记录「本帧已捕获」：窗口回调结尾据它决定是否补发抬起（见 [`RemoteView::capture_this_frame`]）。
        self.capture_this_frame = true;

        let display = self.selected_display.unwrap_or(0);
        // 目标坐标系 = 所选显示器的尺寸（与注入端同一套全局显示坐标），不是纹理像素尺寸。
        let (target_w, target_h) = self.input_target_size(display);

        // 有效画面区域 = 画面矩形 ∩ 裁剪矩形，且最上层可交互 area 必须是本面板（否则浮层会被当成画面）。
        // 统计角标是 `.interactable(false)` 的 `egui::Area`，`layer_id_at` 只遍历可交互层 → 点击穿透。
        let clip = rect.intersect(ui.clip_rect());
        let panel_layer = ui.layer_id();
        let in_image =
            |pos: egui::Pos2| clip.contains(pos) && ui.ctx().layer_id_at(pos) == Some(panel_layer);
        // 画面溢出滚动区（固定比例档）时，中键拖拽是**本地平移手势**：按下不转达远端，
        // 由 UI 侧 `pan_with_middle` 把指针位移换算成滚动偏移；原地松开才补发一次中键点按。
        // 「溢出」按画面矩形与视口裁剪矩形比：`Fit` 两档永远不溢出，中键照常转达。
        let pannable = rect.width() > ui.clip_rect().width() + 0.5
            || rect.height() > ui.clip_rect().height() + 0.5;
        if !pannable {
            // 不溢出（两个 fit 档 / 换回小窗口）：没有可平移的内容，锚点不该跨模式存活。
            self.pan_anchor = None;
        }

        // 1) 鼠标移动（去重后发送）。取**原始**指针位置而不是 `response.hover_pos()`——`hovered()`
        //    会被 egui 的交互簿记影响（任何别的控件被拖动、或画面上方有别的 layer 覆盖时它为
        //    `false`），远端输入不该由它决定；用「指针是否落在画面矩形内」这个判据，语义更直接也更稳。
        //    `latest_pos()` 在 `PointerGone`（指针离开视口）后为 `None`，故不会拿陈旧坐标继续注入。
        if let Some(pos) = ui
            .input(|i| i.pointer.latest_pos())
            .filter(|pos| in_image(*pos))
        {
            // 跟随远端光标形状（协议 v9）：**先**设置图标再走去重发送 MouseMove——鼠标不动、
            // 只有远端形状变化时也要立刻换图标。`Hidden`/`Unknown` 映射回默认箭头。
            ui.ctx().set_cursor_icon(cursor_icon(self.cursor_shape()));
            let x = scale_axis(pos.x - rect.min.x, rect.width(), target_w);
            let y = scale_axis(pos.y - rect.min.y, rect.height(), target_h);
            if self.last_mouse != Some((x, y)) {
                self.last_mouse = Some((x, y));
                self.forward_input(session, InputEvent::MouseMove { x, y, display });
            }
        }

        // 键盘门控：本窗口有焦点，且（非独占键盘时）没有 egui 控件在吃键盘输入。否则用户在本地
        // 输入框（剪贴板 / 上传路径）里敲的字、Ctrl+C 之类会被同时注入远端——egui 不会把这些事件
        // 从 `i.events` 里摘掉，必须由我们判断。独占键盘模式**刻意**去掉「有控件吃键盘」这一项：
        // 用户要的就是「所有键盘都给远端」。
        let focused = ui.ctx().input(|i| i.focused);
        let keyboard_enabled = if self.exclusive_keyboard {
            focused
        } else {
            focused && !ui.ctx().wants_keyboard_input()
        };

        // 本帧的原始事件（鼠标按键 / 键盘 / 文本都在其中）：只克隆一次，下面两处判定共用。
        let events = ui.input(|i| i.events.clone());
        let (scroll, mods) = ui.input(|i| (i.raw_scroll_delta, egui_modifiers(i.modifiers)));

        // 2) 鼠标按键：**按事件流里的边沿**转达（按下/抬起各是独立一条 `PointerButton` 事件）。
        //    egui 会把同一帧内发生的按下与抬起**两条都留在 `i.events` 里**（参见其
        //    `button_pressed`/`any_pressed` 的文档注记），所以这条路径不会丢短按；按顺序扫描保证
        //    「按下→抬起」的先后关系不被颠倒。
        for event in &events {
            if let egui::Event::PointerButton {
                pos,
                button,
                pressed,
                ..
            } = event
            {
                let Some(button) = mouse_button_of(*button) else {
                    continue;
                }; // 只认左/右/中键
                   // 中键在画面溢出视口时是**本地平移手势**：按下不转达（只登记锚点，UI 侧据此
                   // 平移），抬起时没拖动过才补发一次中键点按。指针不在画面上（工具条/留白）时
                   // 不算平移，锚点清空——那种按下本来也不会被门控转达。
                if button == MouseButton::Middle && pannable {
                    if *pressed {
                        self.pan_anchor = in_image(*pos).then_some(*pos);
                    } else if let Some(anchor) = self.pan_anchor.take() {
                        if anchor.distance(*pos) <= PAN_CLICK_SLOP {
                            // 原地松开：把这次中键点击补发出去（按下+抬起配对，一次发完）。
                            for pressed in [true, false] {
                                if let Some(event) = self.gate.mouse_button(button, pressed, true) {
                                    self.forward_input(session, event);
                                }
                            }
                        }
                    }
                    continue;
                }
                if let Some(event) = self.gate.mouse_button(button, *pressed, in_image(*pos)) {
                    self.forward_input(session, event);
                }
            }
        }
        // 滚轮：gate 不变，但「指针是否在画面上」取当前原始指针位置（滚轮事件不带坐标）。
        let pointer_in_image = ui.input(|i| i.pointer.latest_pos()).is_some_and(in_image);
        if pointer_in_image {
            // egui 的滚动量是**点**，注入端要的是**行（齿）**：除以 egui 自己的
            // `line_scroll_speed`（一格滚轮 = 一行 = 40 点 → 远端一格），不足一行的余量
            // 累积到下一帧（见 [`WheelAccumulator`]）。
            let points_per_line = ui.ctx().options(|o| o.line_scroll_speed);
            let (dx, dy) = self.wheel.push(scroll.x, scroll.y, points_per_line);
            // egui 的滚动量为正表示内容上移，enigo 正值为向下滚动 → 取反。
            if let Some(event) = InputGate::wheel(true, -dx, -dy) {
                self.forward_input(session, event);
            }
        } else {
            // 指针不在画面上：不累积。否则在输入框里滚一段再移回画面会补发一大截。
            self.wheel.reset();
        }
        for event in self.gate.modifiers(mods, keyboard_enabled) {
            self.forward_input(session, event);
        }
        // 键盘门控关闭（失焦 / 有控件在吃键盘输入）时每帧收敛：把「已转达按下」的键补发抬起。
        // 这里不能只依赖下面的事件循环——egui 在窗口失焦时不会合成 key-up，若不在门控关闭的这一帧
        // 回收，被控端会残留一个按住不放的键。与 `modifiers()` 的补偿路径对称；`release_keys` 幂等，
        // 状态清空后重复调用返回空，故不会每帧重发抬起。
        if !keyboard_enabled {
            for event in self.gate.release_keys() {
                self.forward_input(session, event);
            }
        }

        // 3) 键盘事件：**一律走键码**（特殊键 + 可打印键），由被控端按自己的布局与输入法解成字符。
        //
        //    刻意**不再转发 `Event::Text`**：它是控制器侧 IME/布局算出的结果，注入远端会绕过
        //    远端的布局与输入法（远端切了中文输入法也只会得到英文），且空格会与 Space 键的
        //    Key 事件双发。可打印字符已由下面的 Key 分支覆盖。
        //
        //    `Ctrl/Cmd+C/X/V` 之类被 egui-winit 吞成 `Copy`/`Cut`/`Paste`，需单独合成点按。
        let (shortcut_mod_mask, shortcut_mod_code) = if mods & modifier::META != 0 {
            (modifier::META, keycode::META)
        } else {
            (modifier::CTRL, keycode::CTRL)
        };
        for event in &events {
            match event {
                egui::Event::Key {
                    key,
                    pressed,
                    modifiers,
                    ..
                } => {
                    // 本窗口的本地快捷键不转发：`F11` 切全屏恒不转发；`Esc` 只在全屏时被本端
                    // 消费（退出全屏），非全屏时照常透传给远端。
                    if *key == egui::Key::F11 || (*key == egui::Key::Escape && self.fullscreen) {
                        continue;
                    }
                    if let Some(code) = egui_key_to_code(*key) {
                        // 修饰键位掩码取**该事件自带的**：事件可能产生于修饰键状态变化的那一帧，
                        // 用帧末的 `i.modifiers` 会让边沿前后的事件带上错误的掩码。
                        let bits = egui_modifiers(*modifiers);
                        for out in self.gate.key(code, *pressed, keyboard_enabled, bits) {
                            self.forward_input(session, out);
                        }
                    }
                }
                // 剪贴板快捷键：egui-winit 命中 `Ctrl/Cmd+C/X/V`（Windows 还有 `Ctrl+Insert` /
                // `Shift+Insert` / `Shift+Delete`）时直接产生这三类事件、不再产生对应的 `Key`，
                // 故必须在这里合成点按，否则远端永远收不到复制/剪切/粘贴。
                egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_) => {
                    if !keyboard_enabled {
                        continue;
                    }
                    let code = match event {
                        egui::Event::Cut => keycode::LETTER_A + 23,      // X
                        egui::Event::Paste(_) => keycode::LETTER_A + 21, // V
                        // Copy，以及将来可能新增的同类变体：按复制处理。
                        _ => keycode::LETTER_A + 2, // C
                    };
                    for out in
                        self.gate
                            .shortcut_click(code, shortcut_mod_mask, shortcut_mod_code, mods)
                    {
                        self.forward_input(session, out);
                    }
                }
                _ => {}
            }
        }
    }

    /// 投递一条捕获到的输入事件并计数（计数用于会话统计角标里的「输入」读数列）。
    ///
    /// 捕获路径**一律**经此投递，避免漏计；`release_input` / `end_session` 的收尾补发走
    /// [`InputGate::release_all`] 直接 `send_input`，那是清理而非用户输入，不计入速率。
    fn forward_input(&mut self, session: &SessionHandle, event: InputEvent) {
        self.input_count = self.input_count.wrapping_add(1);
        session.send_input(event);
    }

    /// 本次会话结束事件是否该触发**断线自动重连**。
    ///
    /// `ended_session` 是刚结束那场的 `session_id`。三个条件缺一不可：
    ///
    /// - 开关打开（用户没在设置里关掉）；
    /// - `deliberate == false`，即结束是**失败**而非「本端/对端主动结束」（主动结束还去重连
    ///   只会打扰用户，见 `crates/remote/src/manager.rs` 的 `session_end` 契约）；
    /// - 结束的那场正是**本端当控制器**跟踪着的那场——[`Self::last_session_id`] 只在控制器会话里
    ///   被 `begin_session` 写下，故它同时充当「跟踪目标」与角色判据。
    ///
    /// 最后一条不是洁癖：本端也可能**被别人控制**，而 `reconnect.target` 是用户上一次手动连接时
    /// 记下的、会跨会话留存。少了这一条，本端「先控制过 Y、随后被 Z 控制」时，被 Z 那场断线也会
    /// 让本端自动去拨 Y——Y 那边于是弹出一个**没人请求过**的接入确认弹窗。
    #[must_use]
    pub fn should_auto_reconnect(
        &self,
        ended_session: &str,
        deliberate: bool,
        auto_reconnect: bool,
    ) -> bool {
        auto_reconnect && !deliberate && self.last_session_id.as_deref() == Some(ended_session)
    }

    /// 多开后由 [`crate::remote::sessions::SessionViews::sync`] 每帧对**每个活动控制器槽位**调用一次：
    /// 收敛该会话本地的展示状态（新会话开窗复位、自动下发画质/帧率、会话消失时收尾）。
    ///
    /// 与多开改造前的区别：**只认 `state.active` 里 `session_id == session.id()` 的控制器会话**。
    /// 传进来的 `state` 是本槽位自己的 [`SessionHandle::snapshot`]（`snapshot_for`），但会话刚
    /// 被删时会回退成全局快照——那时 `state.active` 可能是引擎焦点上的**别的**会话；不加
    /// `session_id` 过滤，焦点一切换本视图就会把别人的会话当成自己的，或把已结束的会话误判成
    /// 仍在进行。断线重连的「开始」由 `SessionViews::sync` 在槽位消失时判定（它能同时看到
    /// 槽位表与 `session_end`），推进由 [`Self::poll_reconnect`] 负责，这里不再掺和。
    pub fn reconcile(&mut self, session: &SessionHandle, state: &RemoteUiState) {
        // 只关心控制器侧；被控端的画面发送由引擎负责。
        let active_controller = state.active.as_ref().filter(|active| {
            active.role == SessionRole::Controller && active.session_id == session.id()
        });
        match active_controller {
            Some(active) => {
                if self.last_session_id.as_deref() != Some(active.session_id.as_str()) {
                    self.begin_session(&active.session_id);
                }
                // 「仅文件传输」没有画面，文件面板是唯一入口：每场会话首次进入该模式时自动展开
                // 一次侧栏（`file_transfer_side_opened` 保证用户手动收起后不会每帧又弹出来，
                // `reset_session` 会把它复位给下一场）。
                if active.mode == RemoteMode::FileTransfer && !self.file_transfer_side_opened {
                    self.file_transfer_side_opened = true;
                    self.side_panel_open = true;
                }
                // 每场会话自动下发一次画质偏好（与帧率同理）：被控端不会主动问，漏了这一步
                // 弹窗里选的档位就只在手动点选时生效，下一场会显示已选但实际按默认档编码。
                if !self.quality_sent {
                    session.set_quality(self.quality);
                    self.quality_sent = true;
                }
                // 每场会话自动下发一次帧率偏好（`begin_session` 刚把它复位为未发送）。
                // 被控端不会主动问，漏了这一步用户的 30/60 选择就只在手动点按钮时生效。
                if !self.frame_rate_sent {
                    session.set_frame_rate(self.frame_rate);
                    self.frame_rate_sent = true;
                }
                // 会话已重新建立（可能是重连成功）→ 收起倒计时；目标保留，下次断线仍可自动重连。
                if self.reconnect.is_active() {
                    self.reconnect.cancel();
                }
                self.reconnect_active = false;
                self.reconnect_note = None;
            }
            None => {
                if self.last_session_id.is_some() {
                    self.end_session(session);
                }
            }
        }
    }

    /// 推进本视图的断线重连状态机一次（由 `SessionViews::sync` 对重连中的槽位每帧调用）。
    ///
    /// `Retry` 时用 `session.request_connect` 重发连接请求（经管理器全局排队，不影响其它会话）；
    /// 结果同时落成本帧展示文案（`reconnect_note` / `reconnect_active`，UI 只读）。
    /// 返回值交给调用方判断是否已放弃（`Exhausted`）或用户已停止（`Idle` 且不再 active）。
    pub fn poll_reconnect(&mut self, session: &SessionHandle, now: Instant) -> ReconnectStep {
        let step = self.reconnect.poll(now);
        if let ReconnectStep::Retry { target, .. } = &step {
            session.request_connect(&target.client_name, target.mode);
        }
        self.reconnect_active = self.reconnect.is_active();
        self.reconnect_note = match &step {
            ReconnectStep::Waiting {
                attempt,
                total,
                remaining,
            } => Some(format!(
                "正在重连（{attempt}/{total}），{} 秒后重试",
                remaining.as_secs().max(1)
            )),
            ReconnectStep::Retry { attempt, total, .. } => {
                Some(format!("正在重连（{attempt}/{total}）…"))
            }
            ReconnectStep::Exhausted { total } => {
                Some(format!("自动重连已放弃（已尝试 {total} 次）"))
            }
            ReconnectStep::Idle => None,
        };
        step
    }

    /// 打开 / 关闭会话窗口（`window_open` 唯一写入口）。
    ///
    /// 同步更新交给 [`GuiFrameSink`] 的唤醒闸门：窗口关闭后引擎线程不再对本视口
    /// `request_repaint_of`（见 [`GuiFrameSink::wakeup`]）。调用方为关窗/隐藏路径时记得让
    /// 父窗口尽快跑一帧，好让 egui 把这个 viewport 摘掉、窗口真正销毁。
    pub fn set_window_open(&mut self, open: bool) {
        self.window_open = open;
        self.window_visible.store(open, Ordering::Relaxed);
    }

    /// 新会话开始：复位上一场的残留、打开窗口、清掉独占键盘/全屏等一次性状态。
    fn begin_session(&mut self, session_id: &str) {
        self.reset_session();
        self.reset_clipboard_sync();
        self.reconnect_note = None;
        self.reconnect_active = false;
        self.last_session_id = Some(session_id.to_owned());
        self.set_window_open(true);
        self.size_initialized = false;
        self.exclusive_keyboard = false;
        self.fullscreen = false;
        // 新会话总是从「工具条可见」开始（首帧不该是空的）。`toolbar_autohide` 是**持久化镜像**，
        // 与 `scale`/`window_size` 一样跨会话保留——**不在这里复位**；`toolbar_rect`
        // 同理（下一帧渲染时会以实测值覆盖）。`toolbar_collapsed` 也跨会话保留：用户收起过一次，
        // 新会话就该直接只有那枚延迟胶囊。
        self.toolbar_visible = true;
        self.fps = 0;
        self.fps_since = None;
        self.keyframe_rate = 0;
        self.keyframe_base = 0;
        self.keyframe_since = None;
        // 首帧到达前的初始窗口尺寸：远端分辨率这时还未知（`reset_session` 刚清空），先用一个
        // 保守值占位；远端首帧一到，`ui::session_window::show` 会**带着真实 DPI** 重算并锁定
        // （见 `size_initialized`）。这里没有 `Context`，DPI 按 1.0 只影响占位那一帧。
        self.inner_size = self.desired_inner(None, 1.0);
    }

    /// 会话结束：补发一次输入抬起、复位视图、关掉窗口（重连若需要会重新开窗）。
    fn end_session(&mut self, session: &SessionHandle) {
        for event in self.gate.release_all() {
            session.send_input(event);
        }
        self.reset_session();
        self.reset_clipboard_sync();
        self.last_session_id = None;
        self.set_window_open(false);
        self.exclusive_keyboard = false;
        self.fullscreen = false;
        self.fps = 0;
        self.fps_since = None;
        self.keyframe_rate = 0;
        self.keyframe_base = 0;
        self.keyframe_since = None;
    }

    /// 清空剪贴板自动同步的去重基线（换会话时对端可能已经不是原来那个，旧基线无从沿用）。
    fn reset_clipboard_sync(&mut self) {
        if let Some(sync) = self.clipboard_sync.as_mut() {
            sync.reset();
        }
    }

    /// 会话结束后补发一次输入抬起并复位视图（供**窗口回调**在关窗路径上复用；父窗口路径走
    /// [`Self::end_session`]）。窗口回调不能改 `GuiApp` 状态，故这里只做与本视图有关的清理，
    /// 真正的会话中断由回调调用 `session.abort()` 完成。
    pub fn release_input(&mut self, session: &SessionHandle) {
        for event in self.gate.release_all() {
            session.send_input(event);
        }
        // 中键平移 Anchor 不能跨「本帧没捕获输入 / 窗口失焦」存活：那时抬起事件可能已经丢失，
        // 留着它会让下一次中键在画面上按下时被误认成「继续平移」（多滚一段）。
        self.pan_anchor = None;
    }

    /// 算当前档位下应下发给子窗口的内尺寸（`FitScreen` 用远端分辨率，未知时用占位分辨率）。
    ///
    /// `pixels_per_point` 必须传本机会话窗口的 DPI 缩放：远端尺寸是**物理像素**，窗口尺寸是
    /// **逻辑点**，不折算会让默认窗比远端大一个 DPI 倍数，画面被双线性放大。
    #[must_use]
    pub fn desired_inner(&self, monitor: Option<egui::Vec2>, pixels_per_point: f32) -> egui::Vec2 {
        match self.window_size {
            WindowSize::FitScreen => {
                let remote = match self.tex_size {
                    (w, h) if w > 0 && h > 0 => (w, h),
                    // 远端首帧还没到：退回引擎下发的显示器尺寸，再退回 1280×720 占位。
                    _ => self
                        .displays()
                        .into_iter()
                        .next()
                        .map_or((1280, 720), |display| (display.width, display.height)),
                };
                initial_window_size(remote, monitor, pixels_per_point)
            }
            _ => self
                .window_size
                .inner_size(pixels_per_point)
                .map_or(MIN_INNER, |size| size.max(MIN_INNER)),
        }
    }

    /// 剪贴板：入向把对端文本写本机（自动同步开时）、出向轮询本机剪贴板发给对端、并取回后台读取
    /// 的结果。由父窗口每帧调用一次（不依赖窗口是否可见——最小化时仍应同步）。
    pub fn poll_clipboard(&mut self, session: &SessionHandle, active: bool, now: Instant) {
        // 入向：对端发来的文本。始终留在本地输入态供展示；自动同步开时才写本机剪贴板。
        if let Some(text) = self.take_clipboard() {
            self.inputs.clipboard_in = Some(text.clone());
            if self.clipboard_sync_enabled {
                let sync = self
                    .clipboard_sync
                    .get_or_insert_with(ClipboardSync::default);
                if let ClipboardAction::Apply(apply) = sync.on_remote(&text) {
                    // 写本机剪贴板可能阻塞（X11 下要抢 selection），丢短命线程，绝不卡 UI。
                    std::thread::spawn(move || {
                        if let Err(err) = SystemClipboard.set(&apply) {
                            tracing::warn!("自动写入本机剪贴板失败：{err}");
                        }
                    });
                }
            }
        }

        // 出向：仅会话活跃且同步开启时轮询（读取本身在后台线程，见 `request_local_clipboard`）。
        if self.clipboard_sync_enabled && active {
            let due = self
                .clipboard_sync
                .get_or_insert_with(ClipboardSync::default)
                .should_poll(now);
            if due {
                self.request_local_clipboard();
            }
        }

        // 取回后台读取结果（手动「读取本机」与自动轮询共用这一条结果通道）。
        if let Some(result) = self.take_clipboard_read() {
            match result {
                Ok(text) => {
                    self.inputs.clipboard_out.clone_from(&text);
                    if self.clipboard_sync_enabled {
                        let sync = self
                            .clipboard_sync
                            .get_or_insert_with(ClipboardSync::default);
                        if let ClipboardAction::Send(send) = sync.on_local(&text) {
                            session.send_clipboard(send);
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!("读取本机剪贴板失败：{err}");
                    // Windows：读取失败不把该序列号记为已读，复位门控让下一次轮询重试
                    // （否则一次瞬时失败会让这份内容在剪贴板再次变化前永远不同步）。
                    #[cfg(target_os = "windows")]
                    self.clipboard_seq_gate.reset();
                }
            }
        }
    }

    /// 每秒结算一次帧率与输入速率。
    ///
    /// 帧率读共享槽里的累计帧数（引擎运行时线程自增）；输入速率读本视图的 [`Self::input_count`]
    /// （捕获路径自增）。两者都按流逝秒数算平均。
    pub fn poll_fps(&mut self, now: Instant) {
        let frames = self.shared.lock().map_or(0, |guard| guard.frame_count);
        Self::settle_rate(
            frames,
            &mut self.fps_base,
            &mut self.fps,
            &mut self.fps_since,
            now,
        );
        let inputs = self.input_count;
        Self::settle_rate(
            inputs,
            &mut self.input_base,
            &mut self.input_rate,
            &mut self.input_since,
            now,
        );
    }

    /// 每秒结算一次关键帧请求速率（累计值来自 [`RemoteUiState::keyframe_requests`] 的各原因之和）。
    ///
    /// 与 [`Self::poll_fps`] 同一套差分：管理面只累计计数，UI 每秒求差并归一成「次/秒」。
    /// 调用点在会话统计角标渲染处（只有角标可见时才需要这个读数）。
    pub fn poll_keyframe_rate(&mut self, total: u32, now: Instant) {
        Self::settle_rate(
            total,
            &mut self.keyframe_base,
            &mut self.keyframe_rate,
            &mut self.keyframe_since,
            now,
        );
    }

    /// 结算一个「每秒速率」计数器的通用步骤：距上次结算不足 1 秒不动；否则按流逝秒数算平均并推进
    /// 基线。首次调用只记下基线（`None` 起步的计数器在第二个采样窗口才有读数）。
    fn settle_rate(
        count: u32,
        base: &mut u32,
        rate: &mut u32,
        since: &mut Option<Instant>,
        now: Instant,
    ) {
        let Some(last) = *since else {
            *since = Some(now);
            *base = count;
            return;
        };
        let elapsed = now.saturating_duration_since(last);
        if elapsed < Duration::from_secs(1) {
            return;
        }
        let secs = u32::try_from(elapsed.as_secs().max(1)).unwrap_or(1);
        *rate = count.wrapping_sub(*base) / secs;
        *base = count;
        *since = Some(now);
    }

    /// 请求异步读取本机剪贴板：立刻返回，结果在下一次 [`Self::take_clipboard_read`] 取回。
    ///
    /// **不能**在 `update` 里同步调用 `SystemClipboard::get`：`arboard::Clipboard::new()` 每次
    /// 都要新建平台连接，X11 下若别的进程正持有 selection 可能长时间阻塞，会直接卡死 UI 线程。
    /// 故丢到短命线程里读，结果经共享槽交回 UI 线程。每次请求推进「代」，后发起的读取胜出；被
    /// [`Self::reset_session`] 作废的旧请求即使晚到也不会被取回。
    ///
    /// Windows 上先用 `GetClipboardSequenceNumber()` 做序列号门控（见
    /// [`super::clipboard_sync::ClipboardSequenceGate`]）：序列号与上次放行读取时一致就直接返回——不 spawn 线程、
    /// 不新建 `arboard` 连接，也不推进「代」（避免把在途读取的结果作废）。序列号在请求时
    /// 就记下：若读取期间剪贴板又变了，下一次轮询会看到新序列号而重读；若读取失败，
    /// [`Self::poll_clipboard`] 会复位门控让下次重试。非 Windows 平台没有这套廉价探测，
    /// 保持每次调用都起后台线程的旧逻辑（轮询间隔也更保守，见 [`super::clipboard_sync::POLL_INTERVAL`]）。
    pub fn request_local_clipboard(&mut self) {
        #[cfg(target_os = "windows")]
        {
            // SAFETY: `GetClipboardSequenceNumber` 无参数、无指针、无副作用；失败返回 0，
            // 门控对 0 保守放行。
            let seq =
                unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() };
            if !self.clipboard_seq_gate.observe(seq) {
                return;
            }
        }
        self.clipboard_read_gen = self.clipboard_read_gen.wrapping_add(1);
        let gen = self.clipboard_read_gen;
        let slot = Arc::clone(&self.clipboard_read);
        std::thread::spawn(move || {
            // 后台线程 panic 会静默丢掉结果并让槽位空转；用 catch_unwind 兜底成错误信息。
            let result =
                std::panic::catch_unwind(|| SystemClipboard.get().map_err(|err| err.to_string()))
                    .unwrap_or_else(|_| Err("读取本机剪贴板时发生内部错误".to_owned()));
            if let Ok(mut guard) = slot.lock() {
                // 只写入不比槽内更旧的结果：连点两次时后发起的（代更大）胜出，先发起者若晚到也不
                // 覆盖它；复位后旧代的结果同样在此被丢弃。
                let stale = matches!(&*guard, Some((older, _)) if gen < *older);
                if !stale {
                    *guard = Some((gen, result));
                }
            }
        });
    }

    /// 取回后台读取的本机剪贴板结果（取走即清）；仍在读取、无请求、或结果属于旧的一代（上一会话 /
    /// 已被更新的请求取代）时 `None`。
    #[must_use]
    pub fn take_clipboard_read(&mut self) -> Option<Result<String, String>> {
        let mut guard = self.clipboard_read.lock().ok()?;
        match guard.take() {
            Some((gen, result)) if gen == self.clipboard_read_gen => Some(result),
            _ => None,
        }
    }
}

impl Default for RemoteView {
    fn default() -> Self {
        Self::new()
    }
}
