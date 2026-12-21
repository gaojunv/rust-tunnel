//! 远程控制的 GUI 侧胶水。
//!
//! # 职责
//!
//! - **平台分派**：[`macos`] / [`windows`] / [`linux`] 只放各平台差异（权限探测、系统设置
//!   跳转、平台名）。输入注入三平台都是 [`EnigoInput`]（`enigo` 内部消化差异）；采集
//!   按平台分派：Windows 用户会话走 `win_video`，macOS 走 `mac_capture`（ScreenCaptureKit），
//!   其余平台走本模块的 [`XcapScreen`]。
//! - **帧 → UI 通道**：[`GuiFrameSink`] 在引擎的运行时线程被调用，只把**已解码**帧塞进共享槽
//!   并 `request_repaint`，绝不在该线程做解码/缩放。
//! - **会话视图状态**：[`RemoteView`] 持有 egui 纹理与输入捕获的边沿状态（上一鼠标位置、
//!   按键/修饰键状态）。
//! - **数据面建立**：[`LazyTransport`] 延迟构造 [`RemoteAccessTransport`]——`RemoteParams` 要等
//!   控制通道下发 `RemoteCapability` 才拿到，而 [`rust_tunnel_remote::RemoteManager`] 在构造时
//!   就要 `Arc<dyn TransportEstablisher>`。

pub mod clipboard_sync;
pub mod desktop_follow;
// 硬件编码器的进程级单槽复用池：Intel MFT 每实例约 15 MB 的驱动侧泄漏靠跨会话复用规避。
// 只依赖 `rust-tunnel-remote` 的编码器 trait、**不含任何平台 API**；唯一接入点是 Windows
// 的 `win_video`，故只在 Windows 编译（macOS/Linux 上没有使用点，编进来只会产生
// dead_code 警告，而 CI 的 macOS clippy 是 `-D warnings`）。
#[cfg(target_os = "windows")]
pub mod encoder_reuse;
// 实例 GPU 采集的纯逻辑策略（会话锁存 + 显示器 id 映射）。全平台编译，便于单测。
pub mod input_queue;
mod instance_gpu;
// FSR1（EASU + RCAS）放大路径：两 pass、仅控制端本机上屏；供 `nv12_renderer` 与 A/B harness 共用。
mod nv12_fsr;
pub mod nv12_renderer;
// 零拷贝直出上屏（客户端侧）：解码器 GPU 共享帧的进程级收件箱、帧生命周期与 release 协议。
// 跨平台编译（Windows 上的 D3D12 消费端在子模块 `imp` 里），单测覆盖纯逻辑 + 真机 GPU 导入。
pub mod zero_copy;
// 零拷贝直出帧的 wgpu 着色器上屏（`ZeroCopyCallback`）；与 `nv12_renderer` 同套 egui 管线约定。
pub mod zero_copy_renderer;
// NV12 上屏埋点（解码完成 → wgpu `paint` 回调的 present_ms、合并/跳过帧计数）：全平台编译，
// 写入点在 `GuiFrameSink` 与 `Nv12Callback::paint`，读取接口/周期日志见模块文档。
pub mod present_stats;
// A/B 截图 harness（CAS 放大锐化的开/关对照）：只在测试里编译，需要真 GPU，手动 `--ignored` 跑。
#[cfg(test)]
mod nv12_cas_ab;
pub mod reconnect;
/// 多会话语视图容器：每个控制端会话一份 [`RemoteView`] 与帧通道工厂。
pub mod sessions;
pub mod view_scale;
// 实例（`--instance`）的采集/注入/剪贴板：win-platform 支撑 + 桌面绑定的专用线程。
// 整模块只在 Windows 上编译；它引用的可测纯逻辑在 `desktop_follow` / `input_queue`。
// 私有模块：只有 `windows` 分派会调它的 `screen_and_input`，不对外暴露实现类型。
#[cfg(target_os = "windows")]
mod win_desktop;
// 远端光标形状采样（`GetCursorInfo` + 系统 `IDC_*` 句柄比对）；Windows GUI 与实例的
// `Default` 桌面共用，安全桌面不采样。
#[cfg(target_os = "windows")]
mod win_cursor;
// 实例的混合采集：`Default` 桌面用 WGC/DXGI + GPU 零拷贝，安全桌面回退 BitBlt。
// 依赖 win_desktop 的共享状态与 win_video 的硬件采集源，只在 Windows 编译。
#[cfg(target_os = "windows")]
mod win_hybrid;
// Windows 用户会话的硬件采集 + NVENC/MFT 编解码适配；实例的 `Default` 桌面也复用它
// （见 `win_hybrid`），安全桌面与回退场景仍走 `win-platform` 的 BitBlt。
#[cfg(target_os = "windows")]
pub mod win_video;
// 解码器健康表（DXVA 失败后的进程级降级/冷却恢复 + 候选排序纯逻辑）：只被 `win_video` 使用，
// 故与它同样只在 Windows 编译（macOS/Linux 编进来只会产生 dead_code 警告）。
#[cfg(target_os = "windows")]
mod decoder_health;
// macOS 的 VideoToolbox 硬件编解码适配（H.264/H.265）。
#[cfg(target_os = "macos")]
mod mac_video;
// macOS 的 ScreenCaptureKit 采集 + 变化检测/脏矩形补丁/光标形状适配。
#[cfg(target_os = "macos")]
mod mac_capture;

pub use clipboard_sync::{ClipboardAction, ClipboardSync};
// 剪贴板序列号门控只在 Windows 的轮询路径使用（其它平台没有廉价的序列号探测）。
#[cfg(target_os = "windows")]
use clipboard_sync::ClipboardSequenceGate;
pub use reconnect::{ReconnectState, ReconnectStep, ReconnectTarget};
pub use view_scale::{display_size, initial_window_size, ViewScale, WindowSize, MIN_INNER};

// 音频平台适配：Windows 是 WASAPI loopback，macOS 是 ScreenCaptureKit 系统声音 +
// AudioQueue；两者都经 Opus 编解码。
#[cfg(target_os = "windows")]
mod audio;
#[cfg(target_os = "macos")]
mod mac_audio;

/// 本端音频端点：被控端采集源 + 控制端播放器。非 Windows 全为 `None`。
pub struct AudioEndpoints {
    /// 被控端音频采集源。
    pub source: Option<Arc<dyn rust_tunnel_remote::AudioSource>>,
    /// 控制端音频播放器。
    pub sink: Option<Arc<dyn rust_tunnel_remote::AudioSink>>,
}

/// 构造本端音频端点。
///
/// Windows / macOS 上两端都注入（同一进程既可能是控制器也可能是被控端）；其它平台
/// 返回空，引擎会向对端上报「本机不支持音频」。
#[must_use]
pub fn audio_endpoints() -> AudioEndpoints {
    #[cfg(target_os = "windows")]
    {
        audio::endpoints()
    }
    #[cfg(target_os = "macos")]
    {
        mac_audio::endpoints()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        AudioEndpoints {
            source: None,
            sink: None,
        }
    }
}

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

// enigo 的 `move_mouse` / `button` / `scroll` / `key` 由这两个 trait 提供，必须引入。
use enigo::{Keyboard as _, Mouse as _};
// `Clipboard::get` 供后台线程读取本机剪贴板（见 `RemoteView::request_local_clipboard`）。
use rust_tunnel_common::protocol::RemoteMode;
use rust_tunnel_remote::Clipboard as _;
use rust_tunnel_remote::{
    DecodedFrame, DecodedNv12, DisplayInfo, FrameSink, InputEvent, InputSink, KeyEvent,
    MouseButton, QualityPreset, RemoteError, RemoteManager, RemoteResult, RemoteUiState,
    ScreenSource, SessionHandle, SessionRole, VideoDecoderFactory, VideoEncoderFactory,
    DEFAULT_FRAME_RATE,
};
// 补丁相关类型未在 crate 根 re-export（`screen` 是公开模块），直接按模块路径引入。
use rust_tunnel_remote::screen::{CursorShape, DecodedPatch};
// 只有非 macOS 的 `XcapScreen` 用到这两个类型（macOS 走 `mac_capture`）。
#[cfg(not(target_os = "macos"))]
use rust_tunnel_remote::screen::CaptureInfo;
#[cfg(not(target_os = "macos"))]
use rust_tunnel_remote::RawFrame;

use nv12_renderer::CompositeFrame;
use zero_copy::GpuPresentFrame;

// ── 平台模块分派 ─────────────────────────────────────────────────────
//
// 每个平台模块提供：`NAME` / `permissions()` / `open_settings()` /
// `screen_and_input(mode)`。输入注入三平台都是 `enigo`；采集按平台分派——Windows
// 用户会话走 WGC/DXGI，macOS 走 ScreenCaptureKit，其余走 xcap。`PlatformMode::Instance`
// 只有 Windows 有对应实现（见 `win_desktop`），其余平台按 GUI 那套返回。
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
mod unsupported;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
use unsupported as platform;
#[cfg(target_os = "windows")]
use windows as platform;

/// 本端平台标识（下发给服务端，用于可远程列表展示与对端提示）。
#[must_use]
pub fn platform_name() -> &'static str {
    platform::NAME
}

/// 平台权限状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permissions {
    /// 该平台是否需要/支持权限探测。
    pub supported: bool,
    /// 是否已获得屏幕录制/采集权限。
    pub screen_capture: bool,
    /// 是否已获得辅助功能（输入注入）权限。
    pub accessibility: bool,
}

impl Permissions {
    /// 是否全部就绪（可直接进入被控）。
    #[must_use]
    pub fn all_granted(self) -> bool {
        self.screen_capture && self.accessibility
    }
}

/// 需要用户到系统设置里授予的权限种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionKind {
    /// 屏幕录制/采集。
    ScreenCapture,
    /// 辅助功能（输入注入）。
    Accessibility,
}

/// 探测当前平台权限（进入远程 Tab / 被控前调用）。
#[must_use]
pub fn permissions() -> Permissions {
    platform::permissions()
}

/// 打开系统隐私设置对应面板（供 UI「去授权」按钮调用）。
pub fn open_permission_settings(kind: PermissionKind) {
    platform::open_settings(kind);
}

/// 请求某类权限（macOS 会弹系统授权框；其它平台无此模型，恒 `true`）。
pub fn request_permission(kind: PermissionKind) -> bool {
    platform::request_permission(kind)
}

/// 请求「屏幕录制」授权（macOS；可能弹一次系统框，已授予时直接返回 `true`）。
///
/// 登录窗口 agent 在没有权限时调用它——虽然那个会话里通常没人能点确认，
/// 但已通过 `persistent-content-capture` 或之前授权过时会直接成功。
/// 非 macOS 恒 `true`（没有这类运行时授权模型）。
#[cfg(target_os = "macos")]
pub(crate) fn request_screen_capture() -> bool {
    platform::request_screen_capture()
}

/// 硬件编解码工厂：按编码标准各持一对（被控端用编码器、控制器用解码器）。
///
/// 任一字段为 `None` 表示该 (方向, 标准) 不参与协商：
/// - H.264 两侧都不可用 → 数据面回退 VP9；
/// - H.265 任一侧不可用 → 协商阶段自动回退 H.264；
/// - H.265 编码器/解码器工厂额外可实现 `supports_h265_444` / `create_h265_444` 以在「文字
///   优先（4:4:4）」下协商 HEVC 4:4:4（仍复用 `h265_encoder` / `h265_decoder` 两个字段）。
///
/// 没有硬件编解码能力的平台恒为 [`Default`]（四个 `None`），行为与从前完全一致。
/// Windows 注入 NVENC/MFT，macOS 注入 VideoToolbox。
#[derive(Default)]
pub struct HardwareFactories {
    /// H.264 编码器工厂（被控端）。
    pub h264_encoder: Option<Arc<dyn VideoEncoderFactory>>,
    /// H.264 解码器工厂（控制器）。
    pub h264_decoder: Option<Arc<dyn VideoDecoderFactory>>,
    /// H.265/HEVC 编码器工厂（被控端）。
    pub h265_encoder: Option<Arc<dyn VideoEncoderFactory>>,
    /// H.265/HEVC 解码器工厂（控制器）。
    pub h265_decoder: Option<Arc<dyn VideoDecoderFactory>>,
}

/// 平台实现的选定模式。
///
/// # 为什么必须在**构造期**定下来
///
/// 引擎在**受理会话时**就把 `Arc<dyn ScreenSource>` / `Arc<dyn InputSink>` 克隆走了
/// （`crates/remote/src/manager.rs` 的 `platform_arc()`），此后 `install_platform` 再覆盖
/// 也只对**未来**的会话生效。所以「用 `xcap`/`enigo` 还是用 `win-platform` + 桌面跟随」
/// 必须在构造 `RemoteManager` 的那一次调用里定下来。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformMode {
    /// 用户会话里的常规 GUI 路径：Windows WGC/DXGI、macOS ScreenCaptureKit、其余 xcap；
    /// 输入注入统一走 `enigo`。
    Gui,
    /// SYSTEM 服务拉进控制台会话的无头实例：`win-platform` 注入/剪贴板 + 桌面跟随，
    /// 采集按桌面混合（`Default` → WGC/DXGI，安全桌面 → BitBlt）。
    Instance,
    /// macOS 登录窗口只读 agent：ScreenCaptureKit 采集 + **不注入**的空输入器 + 无剪贴板。
    ///
    /// 协议层由 `RemoteManager::set_read_only(true)` 拒绝「完全控制 / 仅文件传输」；
    /// 本模式只是平台侧的纵深防御。登录窗口没有可靠注入路径（见 `docs/macos/MACOS-UNATTENDED.md`）。
    #[cfg_attr(
        not(target_os = "macos"),
        allow(dead_code, reason = "只有 macOS 登录窗口 agent 构造它")
    )]
    LoginWindow,
}

/// 被控端平台在会话结束时的收尾钩子：补发一次「全部抬起」。
///
/// 控制器侧的 [`InputGate::release_all`] 在会话结束时会把抬起事件发过线来；但**链路被硬
/// 切断**（进程被杀、网络断）时那些事件到不了，被控端若正按住某个键/鼠标键就会永久卡住它。
/// 这个钩子让实例运行时在观察到会话结束时补一次（见 `crate::instance`）。
pub trait SessionRelease: Send + Sync + 'static {
    /// 补发一次「全部抬起」（幂等：没有按住的项时是空操作）。
    fn release_all(&self);
}

/// 平台实现四件套：采集源、注入目标、剪贴板，以及（仅实例模式）会话收尾钩子。
pub struct PlatformHandles {
    /// 屏幕采集源。
    pub screen: Arc<dyn ScreenSource>,
    /// 输入注入目标。
    pub input: Arc<dyn InputSink>,
    /// 被控端剪贴板实现。
    pub clipboard: Arc<dyn rust_tunnel_remote::Clipboard>,
    /// 会话收尾钩子（仅实例模式有；GUI 为 `None`）。
    pub release: Option<Arc<dyn SessionRelease>>,
}

/// 安装平台实现到引擎（截屏 + 输入注入 + 剪贴板），返回会话收尾钩子（仅实例模式）。
///
/// `mode` 决定用哪一套实现；GUI 路径传 [`PlatformMode::Gui`]，Windows 实例传
/// [`PlatformMode::Instance`]，macOS 登录窗口 agent 传 [`PlatformMode::LoginWindow`]
/// （见 [`PlatformMode`] 关于「构造期选定」的说明）。
pub fn install_platform(
    manager: &Arc<RemoteManager>,
    mode: PlatformMode,
) -> Option<Arc<dyn SessionRelease>> {
    let handles = platform::screen_and_input(mode);
    manager.install_platform(handles.screen, handles.input);
    manager.install_clipboard(handles.clipboard);
    handles.release
}

/// 构造 GUI 路径的默认平台三件套（`xcap` + `enigo` + `arboard`，无收尾钩子）。
#[must_use]
pub(crate) fn gui_platform_handles() -> PlatformHandles {
    // Windows 上采集优先走 WGC/DXGI（失败会逐帧回退 xcap）；macOS 走 ScreenCaptureKit。
    // 输入与剪贴板不变——`EnigoInput` 的编号查询来自 xcap，换掉采集源才不会让坐标体系分叉。
    #[cfg(target_os = "windows")]
    let screen: Arc<dyn ScreenSource> = Arc::new(win_video::screen());
    #[cfg(target_os = "macos")]
    let screen: Arc<dyn ScreenSource> = Arc::new(mac_capture::screen());
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let screen: Arc<dyn ScreenSource> = Arc::new(XcapScreen);
    PlatformHandles {
        screen,
        input: Arc::new(EnigoInput::new()),
        clipboard: Arc::new(SystemClipboard),
        release: None,
    }
}

/// 登录窗口只读平台三件套（macOS）：ScreenCaptureKit + **空注入器** + 无剪贴板。
///
/// 输入不返回错误而是静默忽略：控制器的鼠标移动按帧发送，逐条报错只会把日志刷爆；
/// 真正的「只读」保证在引擎的 `RemoteManager::set_read_only(true)`（协议层直接拒绝
/// 完全控制/文件传输），这里只是纵深防御。
#[cfg(target_os = "macos")]
#[must_use]
pub(crate) fn login_window_handles() -> PlatformHandles {
    PlatformHandles {
        screen: Arc::new(mac_capture::screen()),
        input: Arc::new(ReadOnlyInput),
        clipboard: Arc::new(NoClipboard),
        release: None,
    }
}

/// 登录窗口的输入目标：所有注入都是空操作（只读）。
#[cfg(target_os = "macos")]
struct ReadOnlyInput;

#[cfg(target_os = "macos")]
impl InputSink for ReadOnlyInput {
    fn mouse_move(&self, _x: i32, _y: i32, _display: u32) -> RemoteResult<()> {
        Ok(())
    }

    fn mouse_button(&self, _button: MouseButton, _pressed: bool) -> RemoteResult<()> {
        Ok(())
    }

    fn wheel(&self, _dx: i32, _dy: i32) -> RemoteResult<()> {
        Ok(())
    }

    fn key(&self, _event: KeyEvent) -> RemoteResult<()> {
        Ok(())
    }

    fn lock_screen(&self) -> RemoteResult<()> {
        Err(RemoteError::Platform(
            "登录窗口 agent 不会锁定屏幕".to_owned(),
        ))
    }
}

/// 登录窗口不提供剪贴板（避免读到登录界面的敏感内容）。
#[cfg(target_os = "macos")]
struct NoClipboard;

#[cfg(target_os = "macos")]
impl rust_tunnel_remote::Clipboard for NoClipboard {
    fn get(&self) -> RemoteResult<String> {
        Err(RemoteError::Platform(
            "登录窗口 agent 不提供剪贴板".to_owned(),
        ))
    }

    fn set(&self, _text: &str) -> RemoteResult<()> {
        Err(RemoteError::Platform(
            "登录窗口 agent 不提供剪贴板".to_owned(),
        ))
    }
}

/// 构造本平台的硬件编解码工厂（Windows 返回 NVENC/MFT，macOS 返回 VideoToolbox；
/// 其他平台都返回 `None`）。
///
/// 每个字段为 `None` 表示该 (方向, 标准) 不参与协商，数据面按 VP9 或 H.264 继续。
/// `probe_decoders = false` 时**跳过解码器探测**（两个解码器字段保持 `None`）。
///
/// # 为什么需要这个开关
///
/// 解码器工厂只有控制器（`crates/remote/src/controller.rs`）会读，而无人值守实例
/// （`--instance`）**永远不发起控制**——它只被控制。可是解码器的能力探测是**真实创建**
/// 一个 `MSH264DecoderMFT`（64×64）与 `MSH265DecoderMFT`（1280×720）再丢弃；实测在
/// Intel 核显上每「建→丢」一次都会在驱动侧永久留下十几 MB 的 working set（H.264 约
/// 23 MB、HEVC 720p 约 34 MB，两者叠加正是实例启动占用的主要部分），而且**探测之后再
/// 把工厂置 `None` 并不能把这些内存还回来**。
///
/// 所以实例路径传 `false`（连探测一起跳过），GUI 路径保持 `true`（它随时可能作为
/// 控制端去解码对端画面）。编码器探测不受影响：被控端仍需要 H.264/H.265 编码能力。
#[must_use]
pub fn hardware_factories_with_decoders(probe_decoders: bool) -> HardwareFactories {
    #[cfg(target_os = "windows")]
    {
        win_video::factories(probe_decoders)
    }
    #[cfg(target_os = "macos")]
    {
        mac_video::factories(probe_decoders)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        // 其余平台没有硬件工厂，参数只为保持签名一致。
        let _ = probe_decoders;
        HardwareFactories::default()
    }
}

/// H.265/HEVC 是否被环境变量强制关闭（`RUST_TUNNEL_DISABLE_H265` 任意非空值）。
///
/// 这是现场排障开关：设成 `1` 后即使双方硬件都支持、偏好也打开，也**不会**协商 H.265，
/// 数据面照旧走 H.264。读取发生在构造引擎与每次设置页改动时。
#[must_use]
pub fn h265_disabled_by_env() -> bool {
    std::env::var_os("RUST_TUNNEL_DISABLE_H265").is_some_and(|value| !value.is_empty())
}

/// `prefer H.265` 的**生效值**：用户偏好与「环境变量是否强制关闭」的纯函数组合。
///
/// 拆成纯函数是为了能在不碰进程环境（并行测试里会互相干扰）的前提下，钉住
/// 「环境变量优先于偏好开关」这条规则。环境变量的实际读取见 [`h265_disabled_by_env`]。
#[must_use]
pub fn effective_prefer_h265(prefer: bool, disabled_by_env: bool) -> bool {
    prefer && !disabled_by_env
}

/// 控制器下载文件的落地目录（系统「下载」目录；取不到时回落到临时目录）。
#[must_use]
pub fn download_dir() -> std::path::PathBuf {
    directories::UserDirs::new()
        .and_then(|d| d.download_dir().map(std::path::Path::to_path_buf))
        .unwrap_or_else(std::env::temp_dir)
}

/// 被控端对外共享的目录：`<下载目录>/rust-tunnel-share`。
///
/// 放在「下载」而不是用户主目录下，是为了让被控端用户一眼能看到别人能读到什么、也能随时
/// 自己清空；反过来，主目录会让「共享」这件事变得难以察觉。
///
/// 本端始终提供共享目录，故直接返回路径；由调用方包成
/// [`rust_tunnel_remote::RemoteManagerConfig::share_dir`] 需要的 `Some(..)`。
#[must_use]
pub fn share_dir() -> std::path::PathBuf {
    download_dir().join("rust-tunnel-share")
}

/// 基于 `arboard` 的文本剪贴板（被控端用它读写本机剪贴板）。
///
/// `arboard` 的 `Clipboard` 不是 `Sync`，且每次读写都要新建（Linux 下它要独占 X11 selection），
/// 因此这里**不缓存实例**，每次操作现开现关。
#[derive(Debug, Default)]
pub struct SystemClipboard;

impl rust_tunnel_remote::Clipboard for SystemClipboard {
    fn get(&self) -> RemoteResult<String> {
        arboard::Clipboard::new()
            .and_then(|mut cb| cb.get_text())
            .map_err(|err| RemoteError::Platform(format!("读取剪贴板失败: {err}")))
    }

    fn set(&self, text: &str) -> RemoteResult<()> {
        arboard::Clipboard::new()
            .and_then(|mut cb| cb.set_text(text.to_owned()))
            .map_err(|err| RemoteError::Platform(format!("写入剪贴板失败: {err}")))
    }
}

// ── 跨平台键码约定 ───────────────────────────────────────────────────
//
// 控制器侧（egui 捕获）与被控端（enigo 注入）必须共用同一套 `code` 语义，因为
// `rust_tunnel_remote::KeyEvent.code` 只约定「由上层约定」。此处定义：
// - 可打印键（字母/数字/标点）也发**键码事件**（按下+抬起配对），由被控端映射成
//   Windows VK / macOS CGKeyCode / Linux keysym 注入——最终字符由**被控端**的键盘布局
//   与输入法决定，而不是控制器算好的 Unicode 码点；
// - `TEXT` 是**遗留**语义（`KeyEvent.text` 承载字符），控制器不再发送，被控端保留解码
//   以兼容旧控制器；
// - 其余为特殊键/修饰键的稳定编号。
//
// 分区（**改动前先看撞号**）：0..=15 特殊键个位段、20..=31 F1..=F12、40..=43 修饰键、
// 0x100 起字母/数字/标点、0x140 起 F13..=F24。

/// 跨平台键码（控制器编码、被控端解码；见模块注释）。
pub mod keycode {
    /// 可打印文本（键值在 `KeyEvent.text` 里）。**遗留**：控制器已不再发送。
    pub const TEXT: u32 = 0;
    /// 回车。
    pub const ENTER: u32 = 1;
    /// Tab。
    pub const TAB: u32 = 2;
    /// 退格。
    pub const BACKSPACE: u32 = 3;
    /// Esc。
    pub const ESCAPE: u32 = 4;
    /// Delete。
    pub const DELETE: u32 = 5;
    /// 左方向键。
    pub const ARROW_LEFT: u32 = 6;
    /// 右方向键。
    pub const ARROW_RIGHT: u32 = 7;
    /// 上方向键。
    pub const ARROW_UP: u32 = 8;
    /// 下方向键。
    pub const ARROW_DOWN: u32 = 9;
    /// Home。
    pub const HOME: u32 = 10;
    /// End。
    pub const END: u32 = 11;
    /// PageUp。
    pub const PAGE_UP: u32 = 12;
    /// PageDown。
    pub const PAGE_DOWN: u32 = 13;
    /// 空格。
    pub const SPACE: u32 = 14;
    /// Insert。
    pub const INSERT: u32 = 15;
    /// F1（F1..=F12 为连续区间 20..=31）。
    pub const F1: u32 = 20;
    /// Ctrl。
    pub const CTRL: u32 = 40;
    /// Shift。
    pub const SHIFT: u32 = 41;
    /// Alt / Option。
    pub const ALT: u32 = 42;
    /// Meta / Cmd / Win。
    pub const META: u32 = 43;

    /// 字母 A（`LETTER_A + (b'A'..=b'Z')` 的偏移，0x100..=0x119）。
    pub const LETTER_A: u32 = 0x100;
    /// 字母 Z。
    pub const LETTER_Z: u32 = 0x119;
    /// 数字 0（`DIGIT_0 + b'0'..=b'9'` 的偏移，0x120..=0x129）。
    pub const DIGIT_0: u32 = 0x120;
    /// 数字 9。
    pub const DIGIT_9: u32 = 0x129;
    /// `-`。
    pub const MINUS: u32 = 0x12A;
    /// `=`。
    pub const EQUALS: u32 = 0x12B;
    /// `[`。
    pub const OPEN_BRACKET: u32 = 0x12C;
    /// `]`。
    pub const CLOSE_BRACKET: u32 = 0x12D;
    /// `\`。
    pub const BACKSLASH: u32 = 0x12E;
    /// `;`。
    pub const SEMICOLON: u32 = 0x12F;
    /// `'`。
    pub const QUOTE: u32 = 0x130;
    /// `` ` ``。
    pub const BACKTICK: u32 = 0x131;
    /// `,`。
    pub const COMMA: u32 = 0x132;
    /// `.`。
    pub const PERIOD: u32 = 0x133;
    /// `/`。
    pub const SLASH: u32 = 0x134;
    /// F13（F13..=F24 为连续区间 0x140..=0x14B，与 F1..=F12 分开以免和修饰键撞号）。
    pub const F13: u32 = 0x140;
    /// F24。
    pub const F24: u32 = 0x14B;
}

/// 修饰键位掩码（与 `KeyEvent.modifiers` 对应）。
pub mod modifier {
    /// Alt / Option。
    pub const ALT: u8 = 1 << 0;
    /// Ctrl。
    pub const CTRL: u8 = 1 << 1;
    /// Shift。
    pub const SHIFT: u8 = 1 << 2;
    /// Meta / Cmd / Win。
    pub const META: u8 = 1 << 3;
}

/// 把 egui 修饰键状态编码为位掩码。
///
/// **META 只来自 `mac_cmd`，绝不来自 `command`**：egui 的 `command` 在 macOS 上是 ⌘、在
/// Windows/Linux 上是 Ctrl（`command == ctrl`）。若按 `command` 置 META，Windows 上每敲一次
/// Ctrl 都会同时给远端按下 Win 键，污染所有 Ctrl 快捷键（且本机键盘根本发不出 Win 键，
/// 用户无从察觉）。
#[must_use]
pub fn egui_modifiers(m: egui::Modifiers) -> u8 {
    let mut bits = 0_u8;
    if m.alt {
        bits |= modifier::ALT;
    }
    if m.ctrl {
        bits |= modifier::CTRL;
    }
    if m.shift {
        bits |= modifier::SHIFT;
    }
    if m.mac_cmd {
        bits |= modifier::META;
    }
    bits
}

/// egui 逻辑键 → 跨平台键码；无法映射的键（egui 的伪键 `Copy`/`Cut`/`Paste`、F25 以上等）
/// 返回 `None`（静默忽略）。
///
/// # 为什么用 `Event::Key.key`（logical-or-physical fallback）而不是 `physical_key`
///
/// 远端要的是「按**远端桌面**的布局与输入法输入」。VK / CGKeyCode / keysym 都是**逻辑键**：
/// 被控端拿它去查**自己**的布局决定字符。用物理位置反而会把控制器的布局强加给远端（同一
/// 个物理键在两种布局下是不同的字符）——跨布局场景下「按键位」比「按位置」更符合语义。
///
/// 上档标点（`:`/`+`/`!` 等）映射到**同一物理键**：Shift 由修饰键事件单独转发，远端按下
/// Shift + 该键自然得到上档字符。
#[must_use]
pub fn egui_key_to_code(key: egui::Key) -> Option<u32> {
    use egui::Key;
    Some(match key {
        Key::Enter => keycode::ENTER,
        Key::Tab => keycode::TAB,
        Key::Backspace => keycode::BACKSPACE,
        Key::Escape => keycode::ESCAPE,
        Key::Delete => keycode::DELETE,
        Key::ArrowLeft => keycode::ARROW_LEFT,
        Key::ArrowRight => keycode::ARROW_RIGHT,
        Key::ArrowUp => keycode::ARROW_UP,
        Key::ArrowDown => keycode::ARROW_DOWN,
        Key::Home => keycode::HOME,
        Key::End => keycode::END,
        Key::PageUp => keycode::PAGE_UP,
        Key::PageDown => keycode::PAGE_DOWN,
        Key::Space => keycode::SPACE,
        Key::Insert => keycode::INSERT,
        Key::F1 => keycode::F1,
        Key::F2 => keycode::F1 + 1,
        Key::F3 => keycode::F1 + 2,
        Key::F4 => keycode::F1 + 3,
        Key::F5 => keycode::F1 + 4,
        Key::F6 => keycode::F1 + 5,
        Key::F7 => keycode::F1 + 6,
        Key::F8 => keycode::F1 + 7,
        Key::F9 => keycode::F1 + 8,
        Key::F10 => keycode::F1 + 9,
        Key::F11 => keycode::F1 + 10,
        Key::F12 => keycode::F1 + 11,
        // F13..=F24 用独立区间（0x140 起）：否则会与修饰键 40..=43 撞号。
        Key::F13 => keycode::F13,
        Key::F14 => keycode::F13 + 1,
        Key::F15 => keycode::F13 + 2,
        Key::F16 => keycode::F13 + 3,
        Key::F17 => keycode::F13 + 4,
        Key::F18 => keycode::F13 + 5,
        Key::F19 => keycode::F13 + 6,
        Key::F20 => keycode::F13 + 7,
        Key::F21 => keycode::F13 + 8,
        Key::F22 => keycode::F13 + 9,
        Key::F23 => keycode::F13 + 10,
        Key::F24 => keycode::F13 + 11,
        Key::A => keycode::LETTER_A,
        Key::B => keycode::LETTER_A + 1,
        Key::C => keycode::LETTER_A + 2,
        Key::D => keycode::LETTER_A + 3,
        Key::E => keycode::LETTER_A + 4,
        Key::F => keycode::LETTER_A + 5,
        Key::G => keycode::LETTER_A + 6,
        Key::H => keycode::LETTER_A + 7,
        Key::I => keycode::LETTER_A + 8,
        Key::J => keycode::LETTER_A + 9,
        Key::K => keycode::LETTER_A + 10,
        Key::L => keycode::LETTER_A + 11,
        Key::M => keycode::LETTER_A + 12,
        Key::N => keycode::LETTER_A + 13,
        Key::O => keycode::LETTER_A + 14,
        Key::P => keycode::LETTER_A + 15,
        Key::Q => keycode::LETTER_A + 16,
        Key::R => keycode::LETTER_A + 17,
        Key::S => keycode::LETTER_A + 18,
        Key::T => keycode::LETTER_A + 19,
        Key::U => keycode::LETTER_A + 20,
        Key::V => keycode::LETTER_A + 21,
        Key::W => keycode::LETTER_A + 22,
        Key::X => keycode::LETTER_A + 23,
        Key::Y => keycode::LETTER_A + 24,
        Key::Z => keycode::LETTER_A + 25,
        Key::Num0 => keycode::DIGIT_0,
        Key::Num1 | Key::Exclamationmark => keycode::DIGIT_0 + 1,
        Key::Num2 => keycode::DIGIT_0 + 2,
        Key::Num3 => keycode::DIGIT_0 + 3,
        Key::Num4 => keycode::DIGIT_0 + 4,
        Key::Num5 => keycode::DIGIT_0 + 5,
        Key::Num6 => keycode::DIGIT_0 + 6,
        Key::Num7 => keycode::DIGIT_0 + 7,
        Key::Num8 => keycode::DIGIT_0 + 8,
        Key::Num9 => keycode::DIGIT_0 + 9,
        Key::Minus => keycode::MINUS,
        Key::Equals | Key::Plus => keycode::EQUALS,
        Key::OpenBracket | Key::OpenCurlyBracket => keycode::OPEN_BRACKET,
        Key::CloseBracket | Key::CloseCurlyBracket => keycode::CLOSE_BRACKET,
        Key::Backslash | Key::Pipe => keycode::BACKSLASH,
        Key::Semicolon | Key::Colon => keycode::SEMICOLON,
        Key::Quote => keycode::QUOTE,
        Key::Backtick => keycode::BACKTICK,
        Key::Comma => keycode::COMMA,
        Key::Period => keycode::PERIOD,
        Key::Slash | Key::Questionmark => keycode::SLASH,
        _ => return None,
    })
}

/// F1..=F20 对应的 enigo 键（索引 = `code - keycode::F1` 或 `12 + code - keycode::F13`）。
///
/// F21..=F24 的 enigo 变体带 `#[cfg(any(windows, unix not macos))]`，不能放进这张全平台表，
/// 由 [`f_key_extended`] 按平台补。
const F_KEYS: [enigo::Key; 20] = [
    enigo::Key::F1,
    enigo::Key::F2,
    enigo::Key::F3,
    enigo::Key::F4,
    enigo::Key::F5,
    enigo::Key::F6,
    enigo::Key::F7,
    enigo::Key::F8,
    enigo::Key::F9,
    enigo::Key::F10,
    enigo::Key::F11,
    enigo::Key::F12,
    enigo::Key::F13,
    enigo::Key::F14,
    enigo::Key::F15,
    enigo::Key::F16,
    enigo::Key::F17,
    enigo::Key::F18,
    enigo::Key::F19,
    enigo::Key::F20,
];

/// F1..=F24 的 enigo 键；索引 0..=23 依次对应 F1..=F24。
fn f_key(index: u32) -> Option<enigo::Key> {
    F_KEYS
        .get(usize::try_from(index).ok()?)
        .copied()
        .or_else(|| f_key_extended(index))
}

/// F21..=F24（索引 20..=23）：Windows/Linux 有对应 enigo 变体。
#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
fn f_key_extended(index: u32) -> Option<enigo::Key> {
    Some(match index {
        20 => enigo::Key::F21,
        21 => enigo::Key::F22,
        22 => enigo::Key::F23,
        23 => enigo::Key::F24,
        _ => return None,
    })
}

/// F21..=F24：macOS 的 enigo 没有这些变体（键盘上也没有这些键），不注入。
#[cfg(not(any(target_os = "windows", all(unix, not(target_os = "macos")))))]
fn f_key_extended(_index: u32) -> Option<enigo::Key> {
    None
}

/// Insert 的 enigo 键：Windows/Linux 有专门变体，macOS 用 `Other(kVK_Help)`。
#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
fn insert_key() -> enigo::Key {
    enigo::Key::Insert
}

/// macOS 的 enigo 没有 `Insert` 变体：`kVK_Help`（0x72）就是 Mac 键盘上 Insert 的等价键。
#[cfg(not(any(target_os = "windows", all(unix, not(target_os = "macos")))))]
fn insert_key() -> enigo::Key {
    enigo::Key::Other(0x72)
}

/// 跨平台键码 → enigo 键；未知码返回 `None`（静默忽略）。
///
/// 可打印键（字母/数字/标点）返回 `enigo::Key::Other(raw)`，`raw` 是**目标平台的原生键值**
/// （见 [`printable_raw`]）。刻意**不用** `enigo::Key::A` 之类的字母变体：它们带
/// `#[cfg(target_os = "windows")]`，在 macOS 上编译不过。
#[must_use]
pub fn code_to_enigo(code: u32) -> Option<enigo::Key> {
    use enigo::Key;
    match code {
        keycode::ENTER => Some(Key::Return),
        keycode::TAB => Some(Key::Tab),
        keycode::BACKSPACE => Some(Key::Backspace),
        keycode::ESCAPE => Some(Key::Escape),
        keycode::DELETE => Some(Key::Delete),
        keycode::ARROW_LEFT => Some(Key::LeftArrow),
        keycode::ARROW_RIGHT => Some(Key::RightArrow),
        keycode::ARROW_UP => Some(Key::UpArrow),
        keycode::ARROW_DOWN => Some(Key::DownArrow),
        keycode::HOME => Some(Key::Home),
        keycode::END => Some(Key::End),
        keycode::PAGE_UP => Some(Key::PageUp),
        keycode::PAGE_DOWN => Some(Key::PageDown),
        keycode::SPACE => Some(Key::Space),
        keycode::INSERT => Some(insert_key()),
        keycode::CTRL => Some(Key::Control),
        keycode::SHIFT => Some(Key::Shift),
        keycode::ALT => Some(Key::Alt),
        keycode::META => Some(Key::Meta),
        _ => {
            // F1..=F12（20..=31）与 F13..=F24（0x140..=0x14B）是两段独立的连续区间。
            if (keycode::F1..=keycode::F1 + 11).contains(&code) {
                return f_key(code - keycode::F1);
            }
            if (keycode::F13..=keycode::F24).contains(&code) {
                return f_key(12 + (code - keycode::F13));
            }
            printable_raw(code).map(Key::Other)
        }
    }
}

/// 跨平台键码 → **Windows 虚拟键码（VK）**；未知码返回 `None`（静默忽略）。
///
/// 实例（`--instance`）用 `win-platform` 的 `SendInput` 注入，走的是 VK（`InjectStep::KeyVk`），
/// 而不是 `enigo` 的键枚举。这张表与 [`code_to_enigo`] 是同一套跨平台键码的两个后端，
/// 故放在一起、并各有单测（VK 值是手抄的常量，与 `windows-sys` 的常量同名同值）。
///
/// 可打印键也映射成 VK（而不是 `KEYEVENTF_UNICODE`）：VK 是**逻辑键**，由被控端的键盘布局
/// 与输入法决定最终字符。文本键（[`keycode::TEXT`]）不在表里：那是旧控制器的遗留路径。
#[cfg_attr(
    not(target_os = "windows"),
    allow(
        dead_code,
        reason = "只有 Windows 实例路径（remote::win_desktop）调用它"
    )
)]
#[must_use]
pub fn code_to_vk(code: u32) -> Option<u16> {
    /// `VK_*` 常量（手抄自 `windows-sys` 的 `Win32::UI::Input::KeyboardAndMouse`）。
    const VK_BACK: u16 = 0x08;
    const VK_TAB: u16 = 0x09;
    const VK_RETURN: u16 = 0x0D;
    const VK_SHIFT: u16 = 0x10;
    const VK_CONTROL: u16 = 0x11;
    const VK_MENU: u16 = 0x12; // Alt
    const VK_ESCAPE: u16 = 0x1B;
    const VK_SPACE: u16 = 0x20;
    const VK_PRIOR: u16 = 0x21; // PageUp
    const VK_NEXT: u16 = 0x22; // PageDown
    const VK_END: u16 = 0x23;
    const VK_HOME: u16 = 0x24;
    const VK_LEFT: u16 = 0x25;
    const VK_UP: u16 = 0x26;
    const VK_RIGHT: u16 = 0x27;
    const VK_DOWN: u16 = 0x28;
    const VK_INSERT: u16 = 0x2D;
    const VK_DELETE: u16 = 0x2E;
    const VK_LWIN: u16 = 0x5B;
    const VK_F1: u16 = 0x70;
    const VK_F13: u16 = 0x7C;

    let vk = match code {
        keycode::ENTER => VK_RETURN,
        keycode::TAB => VK_TAB,
        keycode::BACKSPACE => VK_BACK,
        keycode::ESCAPE => VK_ESCAPE,
        keycode::DELETE => VK_DELETE,
        keycode::ARROW_LEFT => VK_LEFT,
        keycode::ARROW_RIGHT => VK_RIGHT,
        keycode::ARROW_UP => VK_UP,
        keycode::ARROW_DOWN => VK_DOWN,
        keycode::HOME => VK_HOME,
        keycode::END => VK_END,
        keycode::PAGE_UP => VK_PRIOR,
        keycode::PAGE_DOWN => VK_NEXT,
        keycode::SPACE => VK_SPACE,
        keycode::INSERT => VK_INSERT,
        keycode::CTRL => VK_CONTROL,
        keycode::SHIFT => VK_SHIFT,
        keycode::ALT => VK_MENU,
        keycode::META => VK_LWIN,
        _ => {
            // F1..=F12 是连续区间（`VK_F1..=VK_F12`），F13..=F24 是另一段（`VK_F13..=VK_F24`）。
            if (keycode::F1..=keycode::F1 + 11).contains(&code) {
                return Some(VK_F1 + u16::try_from(code - keycode::F1).ok()?);
            }
            if (keycode::F13..=keycode::F24).contains(&code) {
                return Some(VK_F13 + u16::try_from(code - keycode::F13).ok()?);
            }
            return printable_vk(code);
        }
    };
    Some(vk)
}

/// 可打印键码 → Windows VK（字母 `0x41+idx`、数字 `0x30+idx`，标点用 OEM 键的 VK）。
fn printable_vk(code: u32) -> Option<u16> {
    // 字母 A..=Z → VK_A(0x41)..=VK_Z(0x5A)。
    if (keycode::LETTER_A..=keycode::LETTER_Z).contains(&code) {
        return Some(0x41 + u16::try_from(code - keycode::LETTER_A).ok()?);
    }
    // 数字 0..=9 → VK_0(0x30)..=VK_9(0x39)。
    if (keycode::DIGIT_0..=keycode::DIGIT_9).contains(&code) {
        return Some(0x30 + u16::try_from(code - keycode::DIGIT_0).ok()?);
    }
    Some(match code {
        keycode::MINUS => 0xBD,         // VK_OEM_MINUS
        keycode::EQUALS => 0xBB,        // VK_OEM_PLUS
        keycode::OPEN_BRACKET => 0xDB,  // VK_OEM_4
        keycode::CLOSE_BRACKET => 0xDD, // VK_OEM_6
        keycode::BACKSLASH => 0xDC,     // VK_OEM_5
        keycode::SEMICOLON => 0xBA,     // VK_OEM_1
        keycode::QUOTE => 0xDE,         // VK_OEM_7
        keycode::BACKTICK => 0xC0,      // VK_OEM_3
        keycode::COMMA => 0xBC,         // VK_OEM_COMMA
        keycode::PERIOD => 0xBE,        // VK_OEM_PERIOD
        keycode::SLASH => 0xBF,         // VK_OEM_2
        _ => return None,
    })
}

/// 可打印键码 → **目标平台的原生键值**，供 `enigo::Key::Other` 使用。
///
/// `enigo::Key::Other(v)` 的语义按平台不同：Windows 是虚拟键码、macOS 是 `CGKeyCode`、
/// Linux 是 keysym。故这里按平台分派；不支持的平台返回 `None`（静默忽略）。
///
/// Windows 下直接复用 [`code_to_vk`]（实例路径与 enigo 路径共用同一张表）。
#[cfg(target_os = "windows")]
fn printable_raw(code: u32) -> Option<u32> {
    printable_vk(code).map(u32::from)
}

/// macOS：`CGKeyCode`（Carbon HIToolbox `Events.h` 的 `kVK_*`，手抄常量）。
#[cfg(target_os = "macos")]
fn printable_raw(code: u32) -> Option<u32> {
    // 字母 A..=Z。
    const LETTERS: [u32; 26] = [
        0,  // A
        11, // B
        8,  // C
        2,  // D
        14, // E
        3,  // F
        5,  // G
        4,  // H
        34, // I
        38, // J
        40, // K
        37, // L
        46, // M
        45, // N
        31, // O
        35, // P
        12, // Q
        15, // R
        1,  // S
        17, // T
        32, // U
        9,  // V
        13, // W
        7,  // X
        16, // Y
        6,  // Z
    ];
    // 数字 0..=9（主键盘行）。
    const DIGITS: [u32; 10] = [29, 18, 19, 20, 21, 23, 22, 26, 28, 25];

    if (keycode::LETTER_A..=keycode::LETTER_Z).contains(&code) {
        let offset = usize::try_from(code - keycode::LETTER_A).ok()?;
        return LETTERS.get(offset).copied();
    }
    if (keycode::DIGIT_0..=keycode::DIGIT_9).contains(&code) {
        let offset = usize::try_from(code - keycode::DIGIT_0).ok()?;
        return DIGITS.get(offset).copied();
    }
    Some(match code {
        keycode::MINUS => 27,
        keycode::EQUALS => 24,
        keycode::OPEN_BRACKET => 33,
        keycode::CLOSE_BRACKET => 30,
        keycode::BACKSLASH => 42,
        keycode::SEMICOLON => 41,
        keycode::QUOTE => 39,
        keycode::BACKTICK => 50,
        keycode::COMMA => 43,
        keycode::PERIOD => 47,
        keycode::SLASH => 44,
        _ => return None,
    })
}

/// Linux：keysym（ASCII 可打印字符的码点即其 keysym）。
#[cfg(all(unix, not(target_os = "macos")))]
fn printable_raw(code: u32) -> Option<u32> {
    if (keycode::LETTER_A..=keycode::LETTER_Z).contains(&code) {
        return Some(u32::from(b'a') + (code - keycode::LETTER_A));
    }
    if (keycode::DIGIT_0..=keycode::DIGIT_9).contains(&code) {
        return Some(u32::from(b'0') + (code - keycode::DIGIT_0));
    }
    Some(match code {
        keycode::MINUS => u32::from(b'-'),
        keycode::EQUALS => u32::from(b'='),
        keycode::OPEN_BRACKET => u32::from(b'['),
        keycode::CLOSE_BRACKET => u32::from(b']'),
        keycode::BACKSLASH => u32::from(b'\\'),
        keycode::SEMICOLON => u32::from(b';'),
        keycode::QUOTE => u32::from(b'\''),
        keycode::BACKTICK => u32::from(b'`'),
        keycode::COMMA => u32::from(b','),
        keycode::PERIOD => u32::from(b'.'),
        keycode::SLASH => u32::from(b'/'),
        _ => return None,
    })
}

/// 其它平台：没有可用的原生键值映射，静默忽略。
#[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
fn printable_raw(_code: u32) -> Option<u32> {
    None
}

// ── 输入门控 ─────────────────────────────────────────────────────────
//
// 控制器侧的鼠标/键盘事件来自**整窗**（`ui.input(..)` 不区分是哪个控件收到的），若不门控
// 就会把用户在工具条、剪贴板输入框、文件列表上的操作一并注入远端；而远端输入是**有状态**的
// （按下与抬起必须配对），所以又不能「只看指针在不在画面上」一刀切——那样移出画面后的抬起
// 会丢，远端会卡键。下面这个状态机把「是否转达」的判定独立出来，与 egui 运行时解耦，便于单测。

/// 修饰键位掩码 → 跨平台键码（顺序固定，便于边沿检测）。
const MODIFIER_CODES: [(u8, u32); 4] = [
    (modifier::ALT, keycode::ALT),
    (modifier::CTRL, keycode::CTRL),
    (modifier::SHIFT, keycode::SHIFT),
    (modifier::META, keycode::META),
];

/// 中键「点按」与「拖拽平移」的分界（逻辑点）：按下到抬起的位移不超过它，就当成一次中键点按。
///
/// 画面溢出滚动区时中键是**本地平移手势**（见 [`RemoteView::pan_anchor`]）。原地松手仍要
/// 把这次中键点击送给远端，否则「平移可用」就顺带废掉了远端的中键（浏览器自动滚动、CAD 等）。
const PAN_CLICK_SLOP: f32 = 4.0;

/// 鼠标键顺序（下标与 `mouse_forwarded` 对应）。
const MOUSE_BUTTONS: [MouseButton; 3] =
    [MouseButton::Left, MouseButton::Right, MouseButton::Middle];

/// 组一个键盘 [`InputEvent`]（减少重复字面量）。
fn key_event(code: u32, pressed: bool, text: Option<String>, modifiers: u8) -> InputEvent {
    InputEvent::Key(KeyEvent {
        code,
        pressed,
        text,
        modifiers,
    })
}

/// `MouseButton` → 数组下标（与 [`MOUSE_BUTTONS`] 对应）。
fn mouse_index(button: MouseButton) -> usize {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
    }
}

/// egui 的指针键 → 引擎鼠标键；只认 [`MOUSE_BUTTONS`] 里的三个，侧键（`Extra1`/`Extra2`）不转达。
fn mouse_button_of(button: egui::PointerButton) -> Option<MouseButton> {
    match button {
        egui::PointerButton::Primary => Some(MouseButton::Left),
        egui::PointerButton::Secondary => Some(MouseButton::Right),
        egui::PointerButton::Middle => Some(MouseButton::Middle),
        egui::PointerButton::Extra1 | egui::PointerButton::Extra2 => None,
    }
}

/// 输入门控状态机（**只做「是否转达」的判定，不依赖 egui 运行时**，便于单测）。
///
/// # 为什么不能只用 `hovered()` 一把梭
///
/// 远端（被控端）的输入是**有状态**的：按下与抬起必须配对，否则会卡住一个按住不放的键或
/// 鼠标键。而 egui 的鼠标/键盘事件是**整窗**的（`ui.input(..)` 不分控件），所以两个方向
/// 要分开处理：
///
/// - **按下必须门控**：只有指针位于画面内（`pointer_in_image`）时才转达。否则点「中断会话」
///   按钮、在剪贴板/上传路径的输入框里打字、滚动文件列表，都会在最后悬停的远端坐标上凭空
///   注入一次操作；
/// - **抬起必须无条件转达**：只要这次按下**曾经**转达过，其抬起就必须发出去——哪怕指针已
///   移出画面、甚至移出窗口。否则远端会残留一个按下的键或鼠标键。
///
/// 为此这里跟踪「已转达按下、等待抬起」的集合（`*_forwarded`）；**鼠标键不做自己的边沿检测**，
/// 而是要求调用方直接喂「按下边沿」（见 [`Self::mouse_button`]）。键盘与修饰键同一门控：只有
/// 「本窗口有焦点」且「没有 egui 控件在吃键盘输入」时才转发按下，避免把用户在本地输入框里敲的
/// 字、Ctrl+C 之类同时注入远端。
#[derive(Debug, Default)]
pub struct InputGate {
    /// 已转达按下、尚未转达抬起的鼠标键（下标见 [`MOUSE_BUTTONS`]）。
    mouse_forwarded: [bool; 3],
    /// 已转达按下、尚未转达抬起的键（跨平台键码；`TEXT` 遗留路径没有配对抬起，不进此集合）。
    keys_forwarded: BTreeSet<u32>,
    /// 上一帧观察到的修饰键位掩码（边沿检测基线）。
    modifiers_seen: u8,
    /// 已转达按下的修饰键位掩码。
    modifiers_forwarded: u8,
}

impl InputGate {
    /// 鼠标按键门控。`pressed` 为**本帧是否发生「按下」边沿**（不是「当前是否按住」——
    /// egui 的 `i.events` 里每次都带一条独立的 `PointerButton{pressed:false}` 抬起事件，边沿由
    /// 调用方直接从事件流取，不要用 [`egui::PointerState::button_down`] 这类**电平**替代）；
    /// `pointer_in_image` 为按下那一刻指针是否位于画面内。返回要转达的按下/抬起事件，不转达时为
    /// `None`。语义见类型文档。
    ///
    /// **为什么必须是边沿而不是电平**：`button_down()` 是电平，而 egui 自己的文档就写着「a press
    /// can be shorter than one frame」——按下与抬起都落在两次 egui pass 之间的那次短按，在下一帧
    /// 读到的电平已经是 `false`，电平式边沿检测会把**整个点击**吞掉（而鼠标移动是读指针位置的
    /// 电平，照常工作，于是表现成「画面在动、悬停正常，就是点不动」）。更糟的是 `PointerState.down[]`
    /// 跨帧保持、只由按键事件改写：漏掉一次抬起事件会让电平**永久**停在按下，此后每一次按下都被当成
    /// 「无变化」丢掉。改成边沿后这两条都不复存在：事件流里有什么边沿就转达什么边沿。
    #[must_use]
    pub fn mouse_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
        pointer_in_image: bool,
    ) -> Option<InputEvent> {
        let idx = mouse_index(button);
        if pressed {
            // 按下：只有指针在画面上才转达。
            if !pointer_in_image {
                return None;
            }
            self.mouse_forwarded[idx] = true;
            Some(InputEvent::MouseButton {
                button,
                pressed: true,
            })
        } else if self.mouse_forwarded[idx] {
            // 抬起：这次按下曾转达过 → 无条件转达（哪怕指针已移出画面）。
            self.mouse_forwarded[idx] = false;
            Some(InputEvent::MouseButton {
                button,
                pressed: false,
            })
        } else {
            // 这次按下从未转达（当时指针在画面外）→ 不能凭空给远端发抬起。
            None
        }
    }

    /// 滚轮门控：只有指针位于画面内时才转达（避免在文件列表 / 输入框上滚动时误滚远端）。
    ///
    /// 参数单位是**行（齿）**，不是 egui 的「点」——两者差 `line_scroll_speed` 倍，
    /// 由 [`WheelAccumulator`] 负责换算，不要在这里重新解释。
    #[must_use]
    pub fn wheel(pointer_in_image: bool, dx: i32, dy: i32) -> Option<InputEvent> {
        if !pointer_in_image || (dx == 0 && dy == 0) {
            return None;
        }
        Some(InputEvent::Wheel { dx, dy })
    }

    /// 键门控。`code` 为跨平台键码（特殊键、修饰键与**可打印键**都走这里），`pressed` 由
    /// egui 事件直接给出（自带边沿）；`keyboard_enabled` = 本窗口有焦点且无控件在吃键盘输入。
    ///
    /// 与 [`Self::modifiers`] 的补偿路径对称：`keyboard_enabled == false` 时不再转发任何按下，
    /// 而是返回 [`Self::release_keys`] 的结果（回收所有「已转达按下」的键并清空状态）。这条路径
    /// 必不可少——窗口失焦时 egui **不会**合成 key-up（egui 0.31 的 `keys_down` 只由真实的
    /// `Event::Key` 清除，物理抬起交给了获得焦点的另一个应用），若不在此回收，被控端会一直保持
    /// 该键按下，直到用户再按一次并释放。
    ///
    /// **自动重复**：egui 把按住不放的键按 `repeat` 反复送来 `Event::Key{pressed:true}`，这里
    /// 就照原样再发一次「按下」。注入的 keydown 是否在远端触发自动重复取决于被控端前台程序的
    /// 输入处理（多数窗口程序按 keydown 事件重复，少数看的是按键状态），故不能在控制器侧把它
    /// 折成一条「按下」——那样两端都会失去自动重复。
    #[must_use]
    pub fn key(
        &mut self,
        code: u32,
        pressed: bool,
        keyboard_enabled: bool,
        modifiers: u8,
    ) -> Vec<InputEvent> {
        if !keyboard_enabled {
            return self.release_keys();
        }
        if pressed {
            self.keys_forwarded.insert(code);
            return vec![key_event(code, true, None, modifiers)];
        }
        if self.keys_forwarded.remove(&code) {
            // 抬起：曾转达过就无条件转达（与鼠标键同一条不变量）。
            return vec![key_event(code, false, None, modifiers)];
        }
        Vec::new()
    }

    /// 合成一次「修饰键 + 键」的**点按**（Ctrl/Cmd + C/X/V 用）。
    ///
    /// egui-winit 把 `Ctrl/Cmd+C/X/V`（Windows 还有 `Ctrl+Insert` / `Shift+Insert` /
    /// `Shift+Delete`）吞成 [`egui::Event::Copy`] / [`egui::Event::Cut`] / [`egui::Event::Paste`]，
    /// 不再是普通 `Event::Key`，故这里反过来合成点按发给远端——远端应用看到的是真实快捷键。
    ///
    /// 两条路径：修饰键**本帧已转达按下**（`modifiers_forwarded` 含 `mod_mask`）时只发键本身
    /// 的按下+抬起；否则临时补一对修饰键按下/抬起，把点按包在里面。后者是必需的：egui 的修饰键
    /// 边沿由 [`Self::modifiers`] 按「帧」推进，而 Copy/Cut/Paste 可能落在修饰键刚按下的那一帧
    /// （`modifiers()` 在同一帧里先跑，一般会补上，但失焦恢复、`keyboard_enabled` 翻转等边界下
    /// 未必），少了这一对，远端只会收到一个裸 `C`。
    ///
    /// 这些 `InputEvent` 的按下/抬起在本次调用内**配对发完**，故不进 `keys_forwarded` /
    /// `modifiers_forwarded`（不留下需要回收的状态）。
    #[must_use]
    pub fn shortcut_click(
        &mut self,
        code: u32,
        mod_mask: u8,
        mod_code: u32,
        modifiers: u8,
    ) -> Vec<InputEvent> {
        if self.modifiers_forwarded & mod_mask != 0 {
            return vec![
                key_event(code, true, None, modifiers),
                key_event(code, false, None, modifiers),
            ];
        }
        vec![
            key_event(mod_code, true, None, modifiers),
            key_event(code, true, None, modifiers),
            key_event(code, false, None, modifiers),
            key_event(mod_code, false, None, modifiers),
        ]
    }

    /// 修饰键门控。`bits` 为当前位掩码（[`egui_modifiers`] 的结果），`keyboard_enabled` 同键盘。
    /// 返回本帧需要转达的修饰键按下/抬起事件。
    #[must_use]
    pub fn modifiers(&mut self, bits: u8, keyboard_enabled: bool) -> Vec<InputEvent> {
        if !keyboard_enabled {
            // 门控关闭：把已转达按下的修饰键补发抬起，并把观察基线同步到当前物理状态——
            // 否则重新放行时会凭空产生一次「按下」边沿（远端会多按一个修饰键）。
            let out = self.release_modifiers();
            self.modifiers_seen = bits;
            return out;
        }
        let changed = bits ^ self.modifiers_seen;
        self.modifiers_seen = bits;
        let mut out = Vec::new();
        for (mask, code) in MODIFIER_CODES {
            if changed & mask != 0 {
                let pressed = bits & mask != 0;
                if pressed {
                    self.modifiers_forwarded |= mask;
                } else {
                    self.modifiers_forwarded &= !mask;
                }
                out.push(key_event(code, pressed, None, bits));
            }
        }
        out
    }

    /// 释放所有「已转达按下」的鼠标键 / 修饰键 / 键（补发抬起），并清空状态。
    ///
    /// 退出捕获（会话结束、切 Tab、切到非「完全控制」模式）时调用；返回的事件应投递给引擎——
    /// 会话已结束时 `send_input` 会静默丢弃，无副作用。
    #[must_use]
    pub fn release_all(&mut self) -> Vec<InputEvent> {
        let mut out = Vec::new();
        for (idx, button) in MOUSE_BUTTONS.iter().enumerate() {
            if self.mouse_forwarded[idx] {
                self.mouse_forwarded[idx] = false;
                out.push(InputEvent::MouseButton {
                    button: *button,
                    pressed: false,
                });
            }
        }
        out.extend(self.release_modifiers());
        out.extend(self.release_keys());
        // 观察基线一并清零：重新进入捕获时不因残留基线凭空产生边沿。
        self.modifiers_seen = 0;
        out
    }

    /// 回收所有「已转达按下」的键（补发抬起）并清空集合，返回事件列表。
    ///
    /// 与 [`Self::release_all`] 的区别：只动键盘、不动鼠标——键盘门控关闭（失焦 / 有控件在吃
    /// 键盘输入）但鼠标仍可能在使用时只回收键盘。**幂等**：状态清空后再调用返回空，故可每帧安全
    /// 调用而不重发抬起。修饰键不在此处处理，由 [`Self::modifiers`] 的补偿路径负责释放并同步基线。
    #[must_use]
    pub fn release_keys(&mut self) -> Vec<InputEvent> {
        std::mem::take(&mut self.keys_forwarded)
            .into_iter()
            .map(|code| key_event(code, false, None, 0))
            .collect()
    }

    /// 清空所有状态、**不**补发事件（会话已确定不可达、或纯 UI 复位时用）。
    pub fn reset(&mut self) {
        self.mouse_forwarded = [false; 3];
        self.keys_forwarded.clear();
        self.modifiers_seen = 0;
        self.modifiers_forwarded = 0;
    }

    /// 把已转达按下的修饰键补发抬起并清零，返回事件列表。
    fn release_modifiers(&mut self) -> Vec<InputEvent> {
        let mut out = Vec::new();
        for (mask, code) in MODIFIER_CODES {
            if self.modifiers_forwarded & mask != 0 {
                out.push(key_event(code, false, None, 0));
            }
        }
        self.modifiers_forwarded = 0;
        out
    }
}

/// egui `line_scroll_speed` 失效时（0 / 非有限值）的兜底换算：一行 = 40 点。
///
/// 40 是 egui 在原生 winit 下的默认值（`egui::Options::line_scroll_speed`）。
const FALLBACK_POINTS_PER_LINE: f32 = 40.0;

/// 滚轮换算：把 egui 的**点**位移折算成注入端要求的**行（齿）**，小数部分累积到下次。
///
/// 为什么需要它（2026-11-19 修「滚一下滑出去很远」）：egui 的 `raw_scroll_delta` 单位是
/// **点**，而 [`InputEvent::Wheel`] 的单位是**行**（注入端每行发 `WHEEL_DELTA` = 120 的
/// `mouseData`）。Windows 上鼠标滚轮一格是 `LineDelta(0, 1)`，egui 再乘
/// `line_scroll_speed`（原生默认 40）得到 **40 点**；此前把 40 直接当 40 行转发，远端一次
/// 就滚 40 格。这里以 egui 自己的 `line_scroll_speed` 为除数，于是**一格本地滚轮 = 一格远端
/// 滚轮**，与用户在本地控件里看到的滚动距离一致。
///
/// 触控板之类的 `PixelDelta` 来源给出的是零碎点数（每帧几个点），不足一行的部分留在
/// 累积器里，攒够一行才发——直接取整会让慢速小幅度滚动完全不动。反向滚动时丢弃旧余量，
/// 否则「往上滚一点再往下滚」的第一次会先补发之前的不足一行。
#[derive(Default)]
struct WheelAccumulator {
    /// 横向 / 纵向尚未满一行的余量（单位：行）。
    x: f32,
    y: f32,
}

impl WheelAccumulator {
    /// 投入本帧的点位移（横向 / 纵向），返回已攒够的整行数（可能为 0）。`points_per_line`
    /// 取 `egui::Options::line_scroll_speed`。
    fn push(
        &mut self,
        horizontal_points: f32,
        vertical_points: f32,
        points_per_line: f32,
    ) -> (i32, i32) {
        let per_line = if points_per_line.is_finite() && points_per_line >= 1.0 {
            points_per_line
        } else {
            FALLBACK_POINTS_PER_LINE
        };
        (
            take_whole_lines(&mut self.x, horizontal_points / per_line),
            take_whole_lines(&mut self.y, vertical_points / per_line),
        )
    }

    /// 清空余量（指针离开画面 / 会话结束）。
    fn reset(&mut self) {
        self.x = 0.0;
        self.y = 0.0;
    }
}

/// 把 `lines`（可带小数）并入余量并取出整数行。
///
/// `trunc` 向零取整：正负两侧都只在「攒够一整行」时才发事件（+0.9 不发、−0.9 也不发），
/// 不会因为符号而出现半行抖动。
#[expect(
    clippy::cast_possible_truncation,
    reason = "滚轮行数是有界小整数；f32→i32 的转换在本平台是饱和的，不会 wrap"
)]
fn take_whole_lines(remainder: &mut f32, lines: f32) -> i32 {
    if !lines.is_finite() || lines == 0.0 {
        return 0;
    }
    if remainder.signum() != lines.signum() {
        // 反向：旧方向的余量作废（否则第一次反向会是「补偿上一次」的假滚动）。
        *remainder = 0.0;
    }
    *remainder += lines;
    let whole = remainder.trunc();
    *remainder -= whole;
    whole as i32
}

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
fn lock_platform_screen() -> RemoteResult<()> {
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

// ── 输入注入（enigo，三平台通用）────────────────────────────────────

/// 把 enigo 注入错误转成引擎错误（作为 `map_err` 的函数指针按值接收）。
#[expect(
    clippy::needless_pass_by_value,
    reason = "直接作为 map_err 的函数指针使用，按值接收更贴合签名"
)]
fn input_err(err: enigo::InputError) -> RemoteError {
    RemoteError::Platform(format!("输入注入失败: {err}"))
}

/// 基于 `enigo` 的输入注入目标。
///
/// `enigo::Enigo` 的所有方法都要 `&mut self`，故内部用 [`Mutex`] 包裹。构造时若权限不足
/// （如 macOS 未授予「辅助功能」），注入方法返回 [`RemoteError::Platform`]。
pub struct EnigoInput {
    /// 注入器；初始化失败时为 `None`（使用时给出明确错误）。
    inner: Mutex<Option<enigo::Enigo>>,
    /// 显示器编号 → 虚拟桌面原点缓存（`(id, x, y)`）。
    origins: Mutex<Vec<(u32, i32, i32)>>,
}

impl EnigoInput {
    /// 构造注入器（不弹系统授权框；权限由 UI 显式引导）。
    #[must_use]
    pub fn new() -> Self {
        let settings = enigo::Settings {
            open_prompt_to_get_permissions: false,
            ..enigo::Settings::default()
        };
        Self {
            inner: Mutex::new(enigo::Enigo::new(&settings).ok()),
            origins: Mutex::new(Vec::new()),
        }
    }

    /// 在注入器上执行一段操作；未初始化时返回明确错误。
    fn with_enigo<R>(
        &self,
        f: impl FnOnce(&mut enigo::Enigo) -> RemoteResult<R>,
    ) -> RemoteResult<R> {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let enigo = guard.as_mut().ok_or_else(|| {
            RemoteError::Platform("输入注入不可用（请授予辅助功能权限）".to_owned())
        })?;
        f(enigo)
    }

    /// 取指定显示器在虚拟桌面中的原点（缓存未命中时刷新一次）。
    fn origin_for(&self, display: u32) -> (i32, i32) {
        let mut origins = self.origins.lock().unwrap_or_else(PoisonError::into_inner);
        if !origins.iter().any(|(id, _, _)| *id == display) {
            *origins = query_origins();
        }
        origins
            .iter()
            .find(|(id, _, _)| *id == display)
            .map_or((0, 0), |(_, x, y)| (*x, *y))
    }
}

impl Default for EnigoInput {
    fn default() -> Self {
        Self::new()
    }
}

impl InputSink for EnigoInput {
    fn mouse_move(&self, x: i32, y: i32, display: u32) -> RemoteResult<()> {
        let (origin_x, origin_y) = self.origin_for(display);
        let (global_x, global_y) = (origin_x.saturating_add(x), origin_y.saturating_add(y));
        self.with_enigo(|enigo| {
            enigo
                .move_mouse(global_x, global_y, enigo::Coordinate::Abs)
                .map_err(input_err)
        })
    }

    fn mouse_button(&self, button: MouseButton, pressed: bool) -> RemoteResult<()> {
        let button = match button {
            MouseButton::Left => enigo::Button::Left,
            MouseButton::Right => enigo::Button::Right,
            MouseButton::Middle => enigo::Button::Middle,
        };
        let direction = if pressed {
            enigo::Direction::Press
        } else {
            enigo::Direction::Release
        };
        self.with_enigo(|enigo| enigo.button(button, direction).map_err(input_err))
    }

    fn wheel(&self, dx: i32, dy: i32) -> RemoteResult<()> {
        self.with_enigo(|enigo| {
            if dy != 0 {
                enigo.scroll(dy, enigo::Axis::Vertical).map_err(input_err)?;
            }
            if dx != 0 {
                enigo
                    .scroll(dx, enigo::Axis::Horizontal)
                    .map_err(input_err)?;
            }
            Ok(())
        })
    }

    fn key(&self, event: KeyEvent) -> RemoteResult<()> {
        // 键码事件（特殊键、修饰键、可打印键）：按按下/抬起方向注入（有配对事件）。
        // 可打印键经 `code_to_enigo` 变成目标平台的原生键值（VK/CGKeyCode/keysym），
        // 由**被控端**的键盘布局与输入法决定最终字符。
        if event.code != keycode::TEXT {
            if let Some(key) = code_to_enigo(event.code) {
                let direction = if event.pressed {
                    enigo::Direction::Press
                } else {
                    enigo::Direction::Release
                };
                return self.with_enigo(|enigo| enigo.key(key, direction).map_err(input_err));
            }
        }
        // 遗留路径：旧控制器把可打印字符放在 `text` 里（`TEXT` 语义）。它没有配对抬起，
        // 故按「点按」展开（按下+抬起）。新控制器不再发送，保留只为兼容。
        if let Some(text) = event.text.as_deref() {
            for ch in text.chars() {
                self.with_enigo(|enigo| {
                    enigo
                        .key(enigo::Key::Unicode(ch), enigo::Direction::Click)
                        .map_err(input_err)
                })?;
            }
        }
        Ok(())
    }

    fn lock_screen(&self) -> RemoteResult<()> {
        // 与输入注入无关，故刻意**不**走 `with_enigo`（注入器初始化失败时锁屏仍应可用）。
        lock_platform_screen()
    }
}

/// 查询所有显示器在虚拟桌面中的原点。
fn query_origins() -> Vec<(u32, i32, i32)> {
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
    composite: Option<Arc<CompositeFrame>>,
    /// 最新一帧**零拷贝 GPU 共享帧**（H.264/H.265 `GpuShared` 解码 → `ZeroCopyCallback` 上屏）。
    ///
    /// 与 `composite` / `latest` 三者互斥：任一到达都会清掉另外两者。`upload()` 把它取走包成
    /// `FramePaint::Gpu`；被新帧替换 / 会话复位时由 sink 或 `upload()` 补发 release 信号。
    gpu: Option<Arc<GpuPresentFrame>>,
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
    /// 只有**完全控制**模式会把它映射成 egui 光标图标（见 [`RemoteView::capture_input`]）；
    /// [`CursorShape::Hidden`] 与 [`CursorShape::Unknown`] 都显示默认箭头。
    pub cursor_shape: Option<CursorShape>,
}

/// 把线上的采集时刻转成「可信时间戳」：`0` 是对端未填的哨兵，按未知处理。
fn capture_timestamp(capture_ts_us: u64) -> Option<u64> {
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
    /// 与 [`RemoteView`] 共享的画面槽。
    shared: Arc<Mutex<FrameState>>,
    /// egui 上下文（唤醒重绘）。
    ctx: egui::Context,
    /// 帧到达要唤醒的 viewport（见上面所有 `request_repaint_of` 的说明）。
    viewport: egui::ViewportId,
    /// 「会话窗口当前打开」的唤醒闸门，与 [`RemoteView::window_open`] 同源（无锁，供引擎线程读）。
    ///
    /// 关窗后父窗口不再注册该 viewport，egui 会把它从 `viewports` 里删掉；此时再调
    /// `request_repaint_of(已删除的 viewport)` 会让 egui 每帧 `viewports.entry(id).or_default()`
    /// 重建一个僵尸 `ViewportState`、拿全局 Context 写锁并回调 eframe 唤醒事件循环（映射到已
    /// 销毁的窗口，白忙一场），还会和 UI 线程争锁。故窗口关闭期间帧通道不再唤醒会话视口。
    wakeup: Arc<AtomicBool>,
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
    fn on_surface_frame(&self, capture_ts: Option<u64>) {
        let Some(entry) = zero_copy::pop() else {
            tracing::debug!("收到零拷贝占位帧但收件箱为空（会话已复位或未启用），保留上一帧");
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
        // 采集时刻与被控端时钟（协议 v8）；`on_frame` 之后 `frame` 的其余字段会 move 进合成缓冲，
        // 故先取出。`0` 表示对端未填，按未知处理。
        let capture_ts = capture_timestamp(frame.capture_ts_us);
        // ① 零拷贝占位帧（`is_surface_frame`：`rgba` 空、`nv12` 为 `None`）：像素在解码器的 GPU
        // 共享纹理里，收件箱里有对应帧。取出来交给渲染回调零拷贝上屏；被替换的旧待呈现帧立刻释放。
        if frame.is_surface_frame() {
            self.on_surface_frame(capture_ts);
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
            if let Some(entry) = zero_copy::pop() {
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

// ── 会话视图状态 ────────────────────────────────────────────────────

/// 本机文件浏览器单次最多列出的条目数（超大目录只展示前若干项，避免拖慢 UI 线程）。
pub const LOCAL_PICKER_LIMIT: usize = 200;

/// 本机文件浏览器的一条目录项（纯数据；排序与渲染分离，便于单测）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEntry {
    /// 文件 / 目录名（不含路径）。
    pub name: String,
    /// 完整本机路径。
    pub path: PathBuf,
    /// 是否为目录。
    pub is_dir: bool,
    /// 文件大小（字节；目录为 0）。
    pub size: u64,
}

/// 传输速度估算的采样间隔：不足该间隔时沿用上次估算，避免进度抖动把速度算飞。
const TRANSFER_SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

/// 单个传输的速率采样状态（`id` 对应 [`TransferProgress::id`]）。
///
/// `rate_bps` 是上一次满间隔采样的结果；`None` 表示样本还不够（刚开始或刚启动）。
#[derive(Debug, Clone)]
pub struct TransferSample {
    /// 传输 ID。
    pub id: u64,
    /// 上次采样时的已传字节。
    pub done: u64,
    /// 上次采样时刻。
    pub at: Instant,
    /// 最近一次估算的速度（字节/秒）。
    pub rate_bps: Option<f64>,
}

/// 本机用户主目录（取不到时回退到当前目录，保证文件浏览器仍可打开）。
#[must_use]
pub fn local_home_dir() -> PathBuf {
    directories::BaseDirs::new()
        .map_or_else(|| PathBuf::from("."), |base| base.home_dir().to_path_buf())
}

/// 读取本机目录并整理成可展示的条目：目录优先、名称不区分大小写排序，并截断到
/// [`LOCAL_PICKER_LIMIT`] 条。
///
/// # Errors
///
/// 目录不存在或无权限读取时返回系统错误文本（UI 直接展示给用户）。
pub fn list_local_entries(dir: &Path) -> Result<Vec<LocalEntry>, String> {
    let read_dir = std::fs::read_dir(dir).map_err(|err| err.to_string())?;
    let mut entries = Vec::new();
    for entry in read_dir.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let is_dir = file_type.is_dir();
        let name = entry.file_name().to_string_lossy().into_owned();
        // 目录不需要大小（读 metadata 可能触发额外 IO / 权限失败），文件取不到时按 0 处理。
        let size = if is_dir {
            0
        } else {
            entry.metadata().map_or(0, |meta| meta.len())
        };
        entries.push(LocalEntry {
            path: entry.path(),
            name,
            is_dir,
            size,
        });
    }
    sort_local_entries(&mut entries);
    entries.truncate(LOCAL_PICKER_LIMIT);
    Ok(entries)
}

/// 本机文件浏览器条目排序：目录优先，其次按名称不区分大小写（稳定排序）。
pub fn sort_local_entries(entries: &mut [LocalEntry]) {
    // `sort_by_cached_key` 是稳定排序，且只对每个条目计算一次小写键（避免比较时反复分配）。
    entries.sort_by_cached_key(|entry| (!entry.is_dir, entry.name.to_lowercase()));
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
    /// 本机文件浏览器当前目录的条目（已按 [`sort_local_entries`] 排好）。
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
    shared: Arc<Mutex<FrameState>>,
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
    clipboard_read: ClipboardReadSlot,
    /// 剪贴板读取的「代」：每次发起请求 +1；[`Self::reset_session`] 也 +1 以作废在途读取。
    /// 取回时只认当前代的结果，从而丢弃跨会话 / 被后续请求取代的陈旧结果。
    clipboard_read_gen: u64,
    /// 本机剪贴板序列号门控（仅 Windows）：`GetClipboardSequenceNumber()` 返回值与上次
    /// 放行读取时一致就直接跳过读取——不起线程、不新建 `arboard` 平台连接，也不推进
    /// 上面的「代」（不会作废在途结果）。
    #[cfg(target_os = "windows")]
    clipboard_seq_gate: ClipboardSequenceGate,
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
    /// 设置弹窗开关，不落盘（纯运行时状态：会话结束时关闭）。
    pub settings_open: bool,
    /// 工具条上的「会话切换」菜单是否展开（不落盘，会话结束时关闭）。
    ///
    /// 菜单是浮在画面之上的浮层，展开期间 [`Self::capture_input`] 直接返回、工具条也不自动隐藏
    /// （同 `settings_open` 的门控），否则点菜单项的点击/按键会被同时注入远端。
    pub switch_menu_open: bool,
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
    last_session_id: Option<String>,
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
            inputs: SessionInputs::default(),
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
            settings_open: false,
            switch_menu_open: false,
            confirm_lock: false,
            session_hint_dismissed: false,
            file_transfer_side_opened: false,
            quality: QualityPreset::default(),
            quality_sent: false,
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
    fn cursor_shape(&self) -> Option<CursorShape> {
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

    /// 与帧通道共享的画面槽句柄（[`sessions`] 的帧工厂为新会话构造 [`GuiFrameSink`] 时克隆）。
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
        self.settings_open = false;
        self.switch_menu_open = false;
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
        // 设置 / 锁屏确认弹窗 / 会话切换菜单打开期间不转发任何输入：浮层悬在画面之上，
        // 点击/按键都只属于本地 UI。本帧不置 `capture_this_frame`，窗口回调会据此补发一次按键抬起。
        if self.settings_open || self.confirm_lock || self.switch_menu_open {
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

    /// 多开后由 [`sessions::SessionViews::sync`] 每帧对**每个活动控制器槽位**调用一次：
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
    /// [`clipboard_sync::ClipboardSequenceGate`]）：序列号与上次放行读取时一致就直接返回——不 spawn 线程、
    /// 不新建 `arboard` 连接，也不推进「代」（避免把在途读取的结果作废）。序列号在请求时
    /// 就记下：若读取期间剪贴板又变了，下一次轮询会看到新序列号而重读；若读取失败，
    /// [`Self::poll_clipboard`] 会复位门控让下次重试。非 Windows 平台没有这套廉价探测，
    /// 保持每次调用都起后台线程的旧逻辑（轮询间隔也更保守，见 [`clipboard_sync::POLL_INTERVAL`]）。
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

/// 校验整帧像素数据是否自洽，返回 `(宽像素, 高像素)`；不合法时 `None`。
///
/// 两种合法形状：RGBA（`rgba.len() == w*h*4`）或紧包 NV12（`y == w*h` 且 `uv == w*h/2`）。
fn valid_frame_dims(frame: &DecodedFrame) -> Option<(usize, usize)> {
    let (pixel_w, pixel_h) = (
        usize::try_from(frame.width).ok()?,
        usize::try_from(frame.height).ok()?,
    );
    if pixel_w == 0 || pixel_h == 0 {
        return None;
    }
    if let Some(nv12) = &frame.nv12 {
        let pixels = pixel_w.checked_mul(pixel_h)?;
        return (nv12.y.len() == pixels && nv12.uv.len() == pixels / 2)
            .then_some((pixel_w, pixel_h));
    }
    let expected = pixel_w.checked_mul(pixel_h)?.checked_mul(4)?;
    (frame.rgba.len() == expected).then_some((pixel_w, pixel_h))
}

/// 把一帧解码结果转成 egui 可直接上传的 RGBA 图像；转换失败时返回 `None`。
fn frame_to_image(
    frame: &DecodedFrame,
    pixel_w: usize,
    pixel_h: usize,
) -> Option<egui::ColorImage> {
    if let Some(nv12) = &frame.nv12 {
        return nv12_to_color_image(nv12, frame.width, frame.height, pixel_w, pixel_h);
    }
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [pixel_w, pixel_h],
        &frame.rgba,
    ))
}

/// Windows：用 `win-video` 的 CPU 回退把 NV12 转成 RGBA（过渡路径，阶段 1b 换 GPU 着色器）。
#[cfg(target_os = "windows")]
fn nv12_to_color_image(
    nv12: &DecodedNv12,
    width: u32,
    height: u32,
    pixel_w: usize,
    pixel_h: usize,
) -> Option<egui::ColorImage> {
    match rust_tunnel_win_video::decode::nv12_to_rgba(&nv12.y, &nv12.uv, width, height) {
        Ok(rgba) => Some(egui::ColorImage::from_rgba_unmultiplied(
            [pixel_w, pixel_h],
            &rgba,
        )),
        Err(err) => {
            tracing::warn!(error = %err, "NV12→RGBA 转换失败，丢弃该帧");
            None
        }
    }
}

/// macOS：VideoToolbox 的 H.264/H.265 解码输出是 NV12；Glow 回退时用
/// `mac-video` 的 BT.709 limited CPU 转换，避免整帧被丢弃。
#[cfg(target_os = "macos")]
fn nv12_to_color_image(
    nv12: &DecodedNv12,
    width: u32,
    height: u32,
    pixel_w: usize,
    pixel_h: usize,
) -> Option<egui::ColorImage> {
    match rust_tunnel_mac_video::color::nv12_limited_to_rgba(&nv12.y, &nv12.uv, width, height) {
        Ok(rgba) => Some(egui::ColorImage::from_rgba_unmultiplied(
            [pixel_w, pixel_h],
            &rgba,
        )),
        Err(err) => {
            tracing::warn!(error = %err, "NV12→RGBA 转换失败，丢弃该帧");
            None
        }
    }
}

/// 其余平台不会收到 NV12（VP9 恒为 RGBA），保留一个安全分支让编译通过。
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn nv12_to_color_image(
    _nv12: &DecodedNv12,
    _width: u32,
    _height: u32,
    _pixel_w: usize,
    _pixel_h: usize,
) -> Option<egui::ColorImage> {
    tracing::warn!("收到 NV12 帧，但当前平台没有 CPU 回退转换；丢弃该帧");
    None
}

/// 把窗口内偏移按比例映射到远程像素坐标（有界，非负）。
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "屏幕像素坐标有界且非负，远小于 u32/i32 上限"
)]
fn scale_axis(offset: f32, extent: f32, max: u32) -> i32 {
    if extent <= 0.0 {
        return 0;
    }
    let fraction = (offset / extent).clamp(0.0, 1.0);
    (fraction * max as f32).round() as i32
}

/// 远端光标形状 → egui 光标图标（纯函数，单测覆盖全部变体）。
///
/// 语义由用户拍板：
/// - `None`（对端平台不支持/还没收到）、[`CursorShape::Unknown`]（自定义光标）、
///   [`CursorShape::UpArrow`] 与 [`CursorShape::Hidden`]（远端隐藏光标）**一律显示默认箭头**；
/// - 其余形状按语义一一对应。
fn cursor_icon(shape: Option<CursorShape>) -> egui::CursorIcon {
    use egui::CursorIcon as Icon;
    match shape {
        None
        | Some(
            CursorShape::Arrow | CursorShape::Unknown | CursorShape::UpArrow | CursorShape::Hidden,
        ) => Icon::Default,
        Some(CursorShape::IBeam) => Icon::Text,
        Some(CursorShape::Hand) => Icon::PointingHand,
        Some(CursorShape::Crosshair) => Icon::Crosshair,
        Some(CursorShape::Wait) => Icon::Wait,
        Some(CursorShape::AppStarting) => Icon::Progress,
        Some(CursorShape::Help) => Icon::Help,
        Some(CursorShape::SizeNS) => Icon::ResizeVertical,
        Some(CursorShape::SizeWE) => Icon::ResizeHorizontal,
        Some(CursorShape::SizeNWSE) => Icon::ResizeNwSe,
        Some(CursorShape::SizeNESW) => Icon::ResizeNeSw,
        Some(CursorShape::SizeAll) => Icon::Move,
        Some(CursorShape::No) => Icon::NotAllowed,
    }
}

/// 独占键盘的退出组合键是否本帧按下：`Ctrl/Cmd + Alt + Shift + K`。
///
/// 之所以要一个**专门**的退出组合键：独占键盘会把除它之外的所有键盘事件（含本端快捷键）都发给
/// 远端，用户若没有一条本端通道就再也退不出来了。用四键组合是为了几乎不可能与远端应用冲突。
fn exit_combo_pressed(ctx: &egui::Context) -> bool {
    ctx.input(|i| {
        (i.modifiers.ctrl || i.modifiers.command)
            && i.modifiers.alt
            && i.modifiers.shift
            && i.key_pressed(egui::Key::K)
    })
}

// ── 数据面建立（延迟构造）────────────────────────────────────────────
//
// 实现在 `rust-tunnel-remote` 的 `signaling::LazyTransport`：它把 `RemoteAccessTransport` 的构造
// 推迟到 `RemoteParams` 到手，并在拿到参数时**立即**构造（= 立即向会合服务器登记），
// 避免「控制器先发中继请求、被控端还没登记」导致的推送丢失。这里只做转出，便于本模块引用。
pub use rust_tunnel_remote::signaling::LazyTransport;

#[cfg(test)]
mod tests {
    //! 只覆盖**纯逻辑**：门控状态机与坐标/尺寸换算。真实鼠标/键盘行为（egui 的 `hovered()`、
    //! `wants_keyboard_input()`、平台注入）无法在无头环境验证，只能由这些单测锁住判定规则。

    use super::*;
    use crate::remote::nv12_renderer::UploadChunk;
    use rust_tunnel_remote::screen::ScreenPatch;

    /// 构造一条鼠标按键事件（测试用）。
    fn mouse_btn(button: MouseButton, pressed: bool) -> InputEvent {
        InputEvent::MouseButton { button, pressed }
    }

    /// 构造一条键盘事件（测试用）。
    fn key_ev(code: u32, pressed: bool) -> InputEvent {
        InputEvent::Key(KeyEvent {
            code,
            pressed,
            text: None,
            modifiers: 0,
        })
    }

    /// `prefer H.265` 的生效值：只有「偏好开 **且** 环境变量未强制关闭」才为真。
    ///
    /// 钉住「环境变量优先于用户偏好」——`RUST_TUNNEL_DISABLE_H265=1` 是现场排障开关，
    /// 必须无条件压过设置页的开关。纯函数，不读环境变量（并行测试下读环境会互相干扰）。
    #[test]
    fn effective_prefer_h265_requires_pref_and_no_env_kill() {
        assert!(effective_prefer_h265(true, false), "偏好开 + 未禁用 → 生效");
        assert!(
            !effective_prefer_h265(true, true),
            "环境变量强制关闭必须压过偏好"
        );
        assert!(!effective_prefer_h265(false, false), "偏好关 → 不生效");
        assert!(!effective_prefer_h265(false, true), "两者都关 → 不生效");
    }

    // ── InputGate：鼠标按键门控矩阵 ──────────────────────────────────

    #[test]
    fn mouse_press_outside_image_is_not_forwarded() {
        let mut gate = InputGate::default();
        // 指针不在画面上（点工具条 / 在输入框里点）→ 按下绝不转达。
        assert_eq!(gate.mouse_button(MouseButton::Left, true, false), None);
        // 这次按下从未转达，抬起也不能凭空发出。
        assert_eq!(gate.mouse_button(MouseButton::Left, false, false), None);
    }

    #[test]
    fn mouse_press_inside_image_is_forwarded() {
        let mut gate = InputGate::default();
        assert_eq!(
            gate.mouse_button(MouseButton::Left, true, true),
            Some(mouse_btn(MouseButton::Left, true))
        );
    }

    /// 同一帧内完成的「按下 + 抬起」：两条边沿都必须转达（点击不能凭空消失）。
    ///
    /// 回归锁：修之前这里读的是 `PointerState::button_down()` 的**电平**，而 egui 文档明说
    /// 「a press can be shorter than one frame」——短按的那一帧读到的电平已经是 `false`，电平式
    /// 边沿检测把整次点击吞掉；而鼠标移动是读指针位置（电平），照常工作，于是现场表现就是
    /// 「画面在动、悬停正常，唯独点击没反应」。
    #[test]
    fn press_and_release_in_one_frame_are_both_forwarded() {
        let mut gate = InputGate::default();
        assert_eq!(
            gate.mouse_button(MouseButton::Left, true, true),
            Some(mouse_btn(MouseButton::Left, true))
        );
        assert_eq!(
            gate.mouse_button(MouseButton::Left, false, true),
            Some(mouse_btn(MouseButton::Left, false))
        );
    }

    /// 漏掉一次「抬起」事件之后，下一次「按下」仍必须转达。
    ///
    /// 回归锁：修之前门控用 `mouse_seen[idx]` 电平做边沿检测，而电平跨帧保持、只由按键事件改写——
    /// 一次漏掉的抬起会让它**永久**停在「按下」，此后每次按下都被当成「无状态变化」丢掉，表现为
    /// 「点过一次之后鼠标键彻底失效」。改成边沿后，事件流里有什么边沿就转达什么边沿。
    #[test]
    fn missed_release_does_not_swallow_the_next_press() {
        let mut gate = InputGate::default();
        assert_eq!(
            gate.mouse_button(MouseButton::Left, true, true),
            Some(mouse_btn(MouseButton::Left, true))
        );
        // 抬起事件丢了（未调用 `mouse_button(.., false, ..)`）→ 直接又来一次按下边沿，仍要转达。
        assert_eq!(
            gate.mouse_button(MouseButton::Left, true, true),
            Some(mouse_btn(MouseButton::Left, true))
        );
        // 远端此刻只见过按下：会话收尾的 `release_all` 会把抬起补齐（幂等，重复调用返回空）。
        assert_eq!(
            gate.release_all(),
            vec![mouse_btn(MouseButton::Left, false)]
        );
    }

    #[test]
    fn mouse_release_is_forwarded_even_after_pointer_left_image() {
        let mut gate = InputGate::default();
        assert!(gate.mouse_button(MouseButton::Left, true, true).is_some());
        // 按下已转达过 → 即便指针已移出画面（甚至窗口），抬起仍必须转达。
        assert_eq!(
            gate.mouse_button(MouseButton::Left, false, false),
            Some(mouse_btn(MouseButton::Left, false))
        );
        // 再抬起（本就没按下）→ 不转达。
        assert_eq!(gate.mouse_button(MouseButton::Left, false, false), None);
    }

    #[test]
    fn mouse_button_gating_is_per_button() {
        let mut gate = InputGate::default();
        // 右键在画面外按下不转达；左键在画面内按下转达——两者互不影响。
        assert_eq!(gate.mouse_button(MouseButton::Right, true, false), None);
        assert!(gate.mouse_button(MouseButton::Left, true, true).is_some());
        assert_eq!(gate.mouse_button(MouseButton::Right, false, true), None);
        assert!(gate.mouse_button(MouseButton::Left, false, true).is_some());
    }

    /// 在画面上拖出画面：按下时在画面内、抬起时指针已在画面外 —— 抬起仍要转达。
    #[test]
    fn mouse_drag_starting_in_image_releases_when_outside() {
        let mut gate = InputGate::default();
        assert!(gate.mouse_button(MouseButton::Left, true, true).is_some());
        // 拖动期间指针离开画面：`pointer_in_image` 由「指针是否落在画面矩形内」决定，这里验证
        // 「指针在画面外」时不会凭空多出一次按下、抬起照发。
        assert_eq!(gate.mouse_button(MouseButton::Left, true, false), None);
        assert_eq!(
            gate.mouse_button(MouseButton::Left, false, false),
            Some(mouse_btn(MouseButton::Left, false))
        );
    }

    // ── InputGate：滚轮门控 ──────────────────────────────────────────

    #[test]
    fn wheel_only_forwards_when_pointer_in_image() {
        assert_eq!(InputGate::wheel(false, 3, -4), None);
        assert_eq!(InputGate::wheel(true, 0, 0), None);
        assert_eq!(
            InputGate::wheel(true, 3, -4),
            Some(InputEvent::Wheel { dx: 3, dy: -4 })
        );
    }

    // ── 滚轮换算：egui 的点 → 注入端的行（齿）────────────────────────

    #[test]
    fn wheel_points_convert_to_notches() {
        let mut wheel = WheelAccumulator::default();
        // 一格鼠标滚轮 = `line_scroll_speed`(40) 点 → 恰好一行（注入端一次 WHEEL_DELTA）。
        assert_eq!(wheel.push(0.0, 40.0, 40.0), (0, 1));
        assert_eq!(wheel.push(0.0, -40.0, 40.0), (0, -1));
        // 同一帧里连滚两格 / 横向同理。
        assert_eq!(wheel.push(0.0, 80.0, 40.0), (0, 2));
        assert_eq!(wheel.push(40.0, 0.0, 40.0), (1, 0));
        assert_eq!(wheel.push(0.0, 0.0, 40.0), (0, 0));
    }

    #[test]
    fn wheel_touchpad_deltas_accumulate_across_frames() {
        let mut wheel = WheelAccumulator::default();
        // 触控板每帧 15 点：30 点还不够一行，攒到 45 点发一行、余 5 点。
        assert_eq!(wheel.push(0.0, 15.0, 40.0), (0, 0));
        assert_eq!(wheel.push(0.0, 15.0, 40.0), (0, 0));
        assert_eq!(wheel.push(0.0, 15.0, 40.0), (0, 1));
        // 余量留到下一帧：再来 35 点正好凑满一行。
        assert_eq!(wheel.push(0.0, 35.0, 40.0), (0, 1));
    }

    #[test]
    fn wheel_reversal_discards_partial_remainder() {
        let mut wheel = WheelAccumulator::default();
        assert_eq!(wheel.push(0.0, 30.0, 40.0), (0, 0));
        // 反向：旧的 30 点余量作废，本次 20 点不足一行 → 不发。
        assert_eq!(wheel.push(0.0, -20.0, 40.0), (0, 0));
        // 继续反向攒到 40 点 → 发一行。
        assert_eq!(wheel.push(0.0, -20.0, 40.0), (0, -1));
    }

    #[test]
    fn wheel_falls_back_when_points_per_line_invalid() {
        let mut wheel = WheelAccumulator::default();
        // 0 / NaN / 负数都退回 40 点一行：绝不能除出 inf 或把滚动吞掉。
        assert_eq!(wheel.push(0.0, 40.0, 0.0), (0, 1));
        assert_eq!(wheel.push(0.0, 40.0, f32::NAN), (0, 1));
        assert_eq!(wheel.push(0.0, 40.0, -5.0), (0, 1));
    }

    // ── InputGate：键盘 / 文本 / 修饰键门控 ──────────────────────────

    #[test]
    fn key_press_requires_keyboard_gate() {
        let mut gate = InputGate::default();
        // 有控件在吃键盘（或窗口失焦）→ 按下不转达。
        assert!(gate.key(keycode::ENTER, true, false, 0).is_empty());
        // 未转达过按下的抬起也不转达。
        assert!(gate.key(keycode::ENTER, false, false, 0).is_empty());
    }

    #[test]
    fn key_release_is_forwarded_after_gated_press_even_if_gate_closed() {
        let mut gate = InputGate::default();
        assert_eq!(
            gate.key(keycode::ENTER, true, true, 0),
            vec![key_ev(keycode::ENTER, true)]
        );
        // 随后门控关闭（失焦 / 输入框获得焦点）→ key() 的补偿路径把该键补发抬起，远端不会卡住 Enter。
        assert_eq!(
            gate.key(keycode::ENTER, false, false, 0),
            vec![key_ev(keycode::ENTER, false)]
        );
    }

    /// 门控关闭时 `key()` 走与 `modifiers()` 对称的补偿路径：回收已转达按下的键。
    #[test]
    fn key_recovers_forwarded_keys_when_gate_closes() {
        let mut gate = InputGate::default();
        // 门控开启时按下方向键 → 转达按下。
        assert_eq!(
            gate.key(keycode::ARROW_UP, true, true, 0),
            vec![key_ev(keycode::ARROW_UP, true)]
        );
        // 失焦（门控关闭）：不再转发任何按下，而是把该键补发抬起。
        assert_eq!(
            gate.key(keycode::ARROW_UP, true, false, 0),
            vec![key_ev(keycode::ARROW_UP, false)]
        );
        // 幂等：状态已清干净，重复调用（无论 pressed 真假）都不再重发抬起。
        assert!(gate.key(keycode::ARROW_UP, true, false, 0).is_empty());
        assert!(gate.key(keycode::ARROW_UP, false, false, 0).is_empty());
        // 退出捕获用的 `release_all` 也已是空。
        assert!(gate.release_all().is_empty());
    }

    /// 门控关闭后重新开启，同一个键必须能再次产生「按下」边沿（不因状态残留被吞掉）。
    #[test]
    fn key_can_press_again_after_gate_reopens() {
        let mut gate = InputGate::default();
        assert_eq!(
            gate.key(keycode::ENTER, true, true, 0),
            vec![key_ev(keycode::ENTER, true)]
        );
        // 门控关闭 → 补发抬起、清空 keys_forwarded。
        assert_eq!(
            gate.key(keycode::ENTER, true, false, 0),
            vec![key_ev(keycode::ENTER, false)]
        );
        // 重新放行：同一键再次按下必须能产生新的「按下」边沿。
        assert_eq!(
            gate.key(keycode::ENTER, true, true, 0),
            vec![key_ev(keycode::ENTER, true)]
        );
    }

    /// `release_keys` 只回收键盘（不动鼠标），且幂等。
    #[test]
    fn release_keys_leaves_mouse_untouched_and_is_idempotent() {
        let mut gate = InputGate::default();
        assert!(gate.mouse_button(MouseButton::Left, true, true).is_some());
        assert_eq!(
            gate.key(keycode::ENTER, true, true, 0),
            vec![key_ev(keycode::ENTER, true)]
        );
        assert_eq!(
            gate.key(keycode::F1, true, true, 0),
            vec![key_ev(keycode::F1, true)]
        );
        let released = gate.release_keys();
        assert!(released.contains(&key_ev(keycode::ENTER, false)));
        assert!(released.contains(&key_ev(keycode::F1, false)));
        // 鼠标键未被键盘回收触碰，仍处于「已转达按下」。
        assert_eq!(
            gate.mouse_button(MouseButton::Left, false, true),
            Some(mouse_btn(MouseButton::Left, false))
        );
        // 幂等：再次回收键盘返回空。
        assert!(gate.release_keys().is_empty());
    }

    #[test]
    fn modifiers_forward_edge_then_release_when_gate_closes() {
        let mut gate = InputGate::default();
        // Ctrl 按下边沿 → 转达按下。
        assert_eq!(
            gate.modifiers(modifier::CTRL, true),
            vec![InputEvent::Key(KeyEvent {
                code: keycode::CTRL,
                pressed: true,
                text: None,
                modifiers: modifier::CTRL
            })]
        );
        // 门控关闭 → 补发 Ctrl 抬起（否则远端残留一个按下的 Ctrl）。
        assert_eq!(
            gate.modifiers(modifier::CTRL, false),
            vec![key_ev(keycode::CTRL, false)]
        );
        // 重新放行：基线已同步为 CTRL，不应凭空再产生一次「按下」边沿。
        assert!(gate.modifiers(modifier::CTRL, true).is_empty());
        // 真正的抬起边沿照常转达。
        assert_eq!(gate.modifiers(0, true), vec![key_ev(keycode::CTRL, false)]);
    }

    #[test]
    fn modifiers_single_disabled_frame_without_forwarded_modifier_emits_nothing() {
        let mut gate = InputGate::default();
        // 从没转达过修饰键按下时，门控关闭不应凭空发抬起。
        assert!(gate.modifiers(modifier::SHIFT, false).is_empty());
    }

    // ── InputGate：退出捕获时的清理 ─────────────────────────────────

    #[test]
    fn reset_clears_state_without_releasing() {
        let mut gate = InputGate::default();
        assert!(gate.mouse_button(MouseButton::Left, true, true).is_some());
        assert!(!gate.key(keycode::ENTER, true, true, 0).is_empty());
        assert!(!gate.modifiers(modifier::CTRL, true).is_empty());
        // 会话结束 / 切模式：状态清干净，且不补发（会话已不可达）。
        gate.reset();
        assert!(gate.release_all().is_empty());
        // 复位后，未转达过按下的抬起不会被转发（避免凭空发松开）。
        assert_eq!(gate.mouse_button(MouseButton::Left, false, true), None);
        assert!(gate.key(keycode::ENTER, false, true, 0).is_empty());
        assert!(gate.modifiers(0, true).is_empty());
    }

    #[test]
    fn release_all_emits_release_for_everything_forwarded_then_empties() {
        let mut gate = InputGate::default();
        assert!(gate.mouse_button(MouseButton::Left, true, true).is_some());
        assert!(gate.mouse_button(MouseButton::Middle, true, true).is_some());
        assert!(!gate.key(keycode::ENTER, true, true, 0).is_empty());
        assert!(!gate.modifiers(modifier::CTRL, true).is_empty());

        let released = gate.release_all();
        assert!(released.contains(&mouse_btn(MouseButton::Left, false)));
        assert!(released.contains(&mouse_btn(MouseButton::Middle, false)));
        assert!(released.contains(&key_ev(keycode::ENTER, false)));
        assert!(released.contains(&key_ev(keycode::CTRL, false)));
        // 第二次调用已无内容可释放。
        assert!(gate.release_all().is_empty());
    }

    // ── 键码 / 修饰键映射 ───────────────────────────────────────────

    #[test]
    fn egui_key_to_code_maps_specials() {
        assert_eq!(egui_key_to_code(egui::Key::Enter), Some(keycode::ENTER));
        assert_eq!(egui_key_to_code(egui::Key::Escape), Some(keycode::ESCAPE));
        assert_eq!(
            egui_key_to_code(egui::Key::ArrowUp),
            Some(keycode::ARROW_UP)
        );
        assert_eq!(
            egui_key_to_code(egui::Key::ArrowLeft),
            Some(keycode::ARROW_LEFT)
        );
        assert_eq!(egui_key_to_code(egui::Key::Insert), Some(keycode::INSERT));
        assert_eq!(egui_key_to_code(egui::Key::F1), Some(keycode::F1));
        assert_eq!(egui_key_to_code(egui::Key::F12), Some(keycode::F1 + 11));
        assert_eq!(egui_key_to_code(egui::Key::F13), Some(keycode::F13));
        assert_eq!(egui_key_to_code(egui::Key::F24), Some(keycode::F24));
        // F25 以上没有跨平台键码；egui 的伪键（Copy/Cut/Paste）也不能当普通键发。
        assert_eq!(egui_key_to_code(egui::Key::F25), None);
        assert_eq!(egui_key_to_code(egui::Key::Copy), None);
        assert_eq!(egui_key_to_code(egui::Key::Cut), None);
        assert_eq!(egui_key_to_code(egui::Key::Paste), None);
    }

    /// 可打印键也必须映射成键码（`A`/`Num0` 不再是 `None`）——否则 Ctrl+A 之类的组合键
    /// 根本发不出去。
    #[test]
    fn egui_key_to_code_maps_printable_keys() {
        assert_eq!(egui_key_to_code(egui::Key::A), Some(keycode::LETTER_A));
        assert_eq!(egui_key_to_code(egui::Key::Z), Some(keycode::LETTER_Z));
        assert_eq!(egui_key_to_code(egui::Key::C), Some(keycode::LETTER_A + 2));
        assert_eq!(egui_key_to_code(egui::Key::Num0), Some(keycode::DIGIT_0));
        assert_eq!(egui_key_to_code(egui::Key::Num9), Some(keycode::DIGIT_9));
        assert_eq!(egui_key_to_code(egui::Key::Minus), Some(keycode::MINUS));
        assert_eq!(egui_key_to_code(egui::Key::Equals), Some(keycode::EQUALS));
        assert_eq!(
            egui_key_to_code(egui::Key::OpenBracket),
            Some(keycode::OPEN_BRACKET)
        );
        assert_eq!(
            egui_key_to_code(egui::Key::CloseBracket),
            Some(keycode::CLOSE_BRACKET)
        );
        assert_eq!(
            egui_key_to_code(egui::Key::Backslash),
            Some(keycode::BACKSLASH)
        );
        assert_eq!(
            egui_key_to_code(egui::Key::Semicolon),
            Some(keycode::SEMICOLON)
        );
        assert_eq!(egui_key_to_code(egui::Key::Quote), Some(keycode::QUOTE));
        assert_eq!(
            egui_key_to_code(egui::Key::Backtick),
            Some(keycode::BACKTICK)
        );
        assert_eq!(egui_key_to_code(egui::Key::Comma), Some(keycode::COMMA));
        assert_eq!(egui_key_to_code(egui::Key::Period), Some(keycode::PERIOD));
        assert_eq!(egui_key_to_code(egui::Key::Slash), Some(keycode::SLASH));
        assert_eq!(egui_key_to_code(egui::Key::Space), Some(keycode::SPACE));
        // 上档标点 → 同一物理键（Shift 由修饰键事件单独转发）。
        assert_eq!(egui_key_to_code(egui::Key::Colon), Some(keycode::SEMICOLON));
        assert_eq!(egui_key_to_code(egui::Key::Plus), Some(keycode::EQUALS));
        assert_eq!(
            egui_key_to_code(egui::Key::Exclamationmark),
            Some(keycode::DIGIT_0 + 1)
        );
        assert_eq!(
            egui_key_to_code(egui::Key::OpenCurlyBracket),
            Some(keycode::OPEN_BRACKET)
        );
        assert_eq!(
            egui_key_to_code(egui::Key::CloseCurlyBracket),
            Some(keycode::CLOSE_BRACKET)
        );
        assert_eq!(egui_key_to_code(egui::Key::Pipe), Some(keycode::BACKSLASH));
        assert_eq!(
            egui_key_to_code(egui::Key::Questionmark),
            Some(keycode::SLASH)
        );
    }

    /// 键码区间不得撞号：若按「F1 + (n-1)」扩展，F21..=F24 会落在 40..=43，正好与
    /// CTRL/SHIFT/ALT/META 撞在一起（F21 会被注入成 Ctrl）。
    #[test]
    fn keycode_ranges_do_not_collide() {
        assert_eq!(keycode::F13, 0x140);
        assert_eq!(keycode::F24, 0x14B);
        assert_eq!(keycode::CTRL, 40);
        assert_ne!(egui_key_to_code(egui::Key::F21), Some(keycode::CTRL));
        assert_ne!(egui_key_to_code(egui::Key::F22), Some(keycode::SHIFT));
        assert_ne!(egui_key_to_code(egui::Key::F23), Some(keycode::ALT));
        assert_ne!(egui_key_to_code(egui::Key::F24), Some(keycode::META));
        // 可打印区间与修饰键/功能键也不重叠（编译期断言）。
        const { assert!(keycode::LETTER_A > keycode::META) };
        const { assert!(keycode::F13 > keycode::SLASH) };
    }

    #[test]
    fn code_to_enigo_round_trips_specials_and_f_keys() {
        assert_eq!(code_to_enigo(keycode::ENTER), Some(enigo::Key::Return));
        assert_eq!(code_to_enigo(keycode::ESCAPE), Some(enigo::Key::Escape));
        assert_eq!(code_to_enigo(keycode::CTRL), Some(enigo::Key::Control));
        assert_eq!(code_to_enigo(keycode::INSERT), Some(insert_key()));
        assert!(code_to_enigo(keycode::INSERT).is_some());
        assert_eq!(code_to_enigo(keycode::F1), Some(enigo::Key::F1));
        assert_eq!(code_to_enigo(keycode::F1 + 11), Some(enigo::Key::F12));
        assert_eq!(code_to_enigo(keycode::F13), Some(enigo::Key::F13));
        // F21..=F24 在 macOS 没有 enigo 变体，故只在 Windows/Linux 断言。
        #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
        {
            assert_eq!(code_to_enigo(keycode::F13 + 8), Some(enigo::Key::F21));
            assert_eq!(code_to_enigo(keycode::F24), Some(enigo::Key::F24));
        }
        // 未知码静默忽略（不 panic）。
        assert_eq!(code_to_enigo(keycode::TEXT), None);
        assert_eq!(code_to_enigo(keycode::F1 + 12), None);
        assert_eq!(code_to_enigo(u32::MAX), None);
    }

    /// 可打印键一律走 `Key::Other(raw)`（VK / CGKeyCode / keysym），由被控端布局解成字符。
    #[test]
    fn code_to_enigo_maps_printables_to_platform_raw_keys() {
        for code in [
            keycode::LETTER_A,
            keycode::LETTER_Z,
            keycode::DIGIT_0,
            keycode::DIGIT_9,
            keycode::MINUS,
            keycode::EQUALS,
            keycode::OPEN_BRACKET,
            keycode::CLOSE_BRACKET,
            keycode::BACKSLASH,
            keycode::SEMICOLON,
            keycode::QUOTE,
            keycode::BACKTICK,
            keycode::COMMA,
            keycode::PERIOD,
            keycode::SLASH,
        ] {
            assert!(
                matches!(code_to_enigo(code), Some(enigo::Key::Other(_))),
                "键码 {code:#x} 应映射成 Key::Other"
            );
        }
        #[cfg(target_os = "windows")]
        {
            assert_eq!(
                code_to_enigo(keycode::LETTER_A),
                Some(enigo::Key::Other(0x41))
            );
            assert_eq!(
                code_to_enigo(keycode::DIGIT_0),
                Some(enigo::Key::Other(0x30))
            );
            assert_eq!(
                code_to_enigo(keycode::SEMICOLON),
                Some(enigo::Key::Other(0xBA))
            );
        }
        #[cfg(target_os = "macos")]
        {
            assert_eq!(code_to_enigo(keycode::LETTER_A), Some(enigo::Key::Other(0)));
            assert_eq!(code_to_enigo(keycode::DIGIT_0), Some(enigo::Key::Other(29)));
            assert_eq!(
                code_to_enigo(keycode::SEMICOLON),
                Some(enigo::Key::Other(41))
            );
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            assert_eq!(
                code_to_enigo(keycode::LETTER_A),
                Some(enigo::Key::Other(u32::from(b'a')))
            );
            assert_eq!(
                code_to_enigo(keycode::SEMICOLON),
                Some(enigo::Key::Other(u32::from(b';')))
            );
        }
    }

    /// 跨平台键码 → Windows 虚拟键码（实例注入路径）。锁住几个易错项：
    /// 方向键的 VK 顺序、F1..=F12 / F13..=F24 两段连续区间、可打印键的 OEM VK、
    /// 以及「文本键/未知码不给 VK」。
    #[test]
    fn code_to_vk_maps_specials_and_f_keys() {
        assert_eq!(code_to_vk(keycode::ENTER), Some(0x0D));
        assert_eq!(code_to_vk(keycode::TAB), Some(0x09));
        assert_eq!(code_to_vk(keycode::BACKSPACE), Some(0x08));
        assert_eq!(code_to_vk(keycode::ESCAPE), Some(0x1B));
        assert_eq!(code_to_vk(keycode::DELETE), Some(0x2E));
        assert_eq!(code_to_vk(keycode::INSERT), Some(0x2D));
        // 方向键不是按上下左右的「直觉顺序」排的：LEFT/UP/RIGHT/DOWN = 25/26/27/28。
        assert_eq!(code_to_vk(keycode::ARROW_LEFT), Some(0x25));
        assert_eq!(code_to_vk(keycode::ARROW_UP), Some(0x26));
        assert_eq!(code_to_vk(keycode::ARROW_RIGHT), Some(0x27));
        assert_eq!(code_to_vk(keycode::ARROW_DOWN), Some(0x28));
        assert_eq!(code_to_vk(keycode::HOME), Some(0x24));
        assert_eq!(code_to_vk(keycode::END), Some(0x23));
        assert_eq!(code_to_vk(keycode::PAGE_UP), Some(0x21));
        assert_eq!(code_to_vk(keycode::PAGE_DOWN), Some(0x22));
        assert_eq!(code_to_vk(keycode::SPACE), Some(0x20));
        assert_eq!(code_to_vk(keycode::CTRL), Some(0x11));
        assert_eq!(code_to_vk(keycode::SHIFT), Some(0x10));
        assert_eq!(code_to_vk(keycode::ALT), Some(0x12));
        assert_eq!(code_to_vk(keycode::META), Some(0x5B));
        // F1..=F12 是 0x70..=0x7B 的连续区间（跨平台键码只给 F1，F12 = F1 + 11）。
        assert_eq!(code_to_vk(keycode::F1), Some(0x70));
        assert_eq!(code_to_vk(keycode::F1 + 11), Some(0x7B));
        for i in 0..12 {
            assert_eq!(
                code_to_vk(keycode::F1 + i),
                Some(0x70 + u16::try_from(i).unwrap())
            );
        }
        // F13..=F24 是 0x7C..=0x87 的另一段连续区间。
        assert_eq!(code_to_vk(keycode::F13), Some(0x7C));
        assert_eq!(code_to_vk(keycode::F24), Some(0x87));
        for i in 0..12 {
            assert_eq!(
                code_to_vk(keycode::F13 + i),
                Some(0x7C + u16::try_from(i).unwrap())
            );
        }
        // 文本键与未知码不给 VK（文本是旧控制器的遗留路径）。
        assert_eq!(code_to_vk(keycode::TEXT), None);
        assert_eq!(code_to_vk(keycode::F1 + 12), None);
        assert_eq!(code_to_vk(u32::MAX), None);
    }

    /// 可打印键 → VK。这些常量是所有平台都能编译/运行的（`code_to_vk` 不依赖目标平台）。
    #[test]
    fn code_to_vk_maps_printables() {
        // 字母 A..=Z → 0x41..=0x5A；数字 0..=9 → 0x30..=0x39。
        assert_eq!(code_to_vk(keycode::LETTER_A), Some(0x41));
        assert_eq!(code_to_vk(keycode::LETTER_Z), Some(0x5A));
        assert_eq!(code_to_vk(keycode::DIGIT_0), Some(0x30));
        assert_eq!(code_to_vk(keycode::DIGIT_9), Some(0x39));
        for i in 0..26 {
            assert_eq!(
                code_to_vk(keycode::LETTER_A + i),
                Some(0x41 + u16::try_from(i).unwrap())
            );
        }
        // OEM 标点键。
        assert_eq!(code_to_vk(keycode::MINUS), Some(0xBD));
        assert_eq!(code_to_vk(keycode::EQUALS), Some(0xBB));
        assert_eq!(code_to_vk(keycode::OPEN_BRACKET), Some(0xDB));
        assert_eq!(code_to_vk(keycode::CLOSE_BRACKET), Some(0xDD));
        assert_eq!(code_to_vk(keycode::BACKSLASH), Some(0xDC));
        assert_eq!(code_to_vk(keycode::SEMICOLON), Some(0xBA));
        assert_eq!(code_to_vk(keycode::QUOTE), Some(0xDE));
        assert_eq!(code_to_vk(keycode::BACKTICK), Some(0xC0));
        assert_eq!(code_to_vk(keycode::COMMA), Some(0xBC));
        assert_eq!(code_to_vk(keycode::PERIOD), Some(0xBE));
        assert_eq!(code_to_vk(keycode::SLASH), Some(0xBF));
    }

    #[test]
    fn egui_modifiers_sets_each_bit() {
        assert_eq!(egui_modifiers(egui::Modifiers::NONE), 0);
        assert_eq!(egui_modifiers(egui::Modifiers::ALT), modifier::ALT);
        assert_eq!(egui_modifiers(egui::Modifiers::CTRL), modifier::CTRL);
        assert_eq!(egui_modifiers(egui::Modifiers::SHIFT), modifier::SHIFT);
        assert_eq!(egui_modifiers(egui::Modifiers::MAC_CMD), modifier::META);
        assert_eq!(
            egui_modifiers(egui::Modifiers::CTRL | egui::Modifiers::ALT | egui::Modifiers::SHIFT),
            modifier::CTRL | modifier::ALT | modifier::SHIFT
        );
    }

    /// 回归锁：META **只能**来自 `mac_cmd`。
    ///
    /// 修之前用的是 `m.command`，而 egui 的 `command` 在 Windows/Linux 上就等于 Ctrl——
    /// 于是按一次 Ctrl 会同时给远端按下 Win 键，污染所有 Ctrl 快捷键。
    #[test]
    fn egui_modifiers_never_derives_meta_from_command() {
        // Windows/Linux 的 Ctrl（`command = true` 但 `mac_cmd = false`）只有 CTRL 位。
        assert_eq!(egui_modifiers(egui::Modifiers::COMMAND), 0);
        let windows_ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..egui::Modifiers::NONE
        };
        assert_eq!(egui_modifiers(windows_ctrl), modifier::CTRL);
        assert_eq!(egui_modifiers(windows_ctrl) & modifier::META, 0);
        // 真正的 ⌘（macOS）才给 META。
        assert_eq!(egui_modifiers(egui::Modifiers::MAC_CMD), modifier::META);
    }

    // ── InputGate：剪贴板快捷键合成 ─────────────────────────────────

    #[test]
    fn shortcut_click_uses_already_forwarded_modifier() {
        let mut gate = InputGate::default();
        // Ctrl 已由 `modifiers()` 转达按下 → 只发 C 的按下+抬起。
        assert_eq!(gate.modifiers(modifier::CTRL, true).len(), 1);
        assert_eq!(
            gate.shortcut_click(
                keycode::LETTER_A + 2,
                modifier::CTRL,
                keycode::CTRL,
                modifier::CTRL
            ),
            vec![
                key_event(keycode::LETTER_A + 2, true, None, modifier::CTRL),
                key_event(keycode::LETTER_A + 2, false, None, modifier::CTRL),
            ]
        );
        // 合成点按不进 `keys_forwarded`：会话收尾不会补发一对多余的抬起。
        assert!(gate.release_keys().is_empty());
    }

    #[test]
    fn shortcut_click_synthesises_modifier_when_not_forwarded() {
        let mut gate = InputGate::default();
        // 修饰键边沿没赶上：临时补一对，顺序必须是 mod down / key down / key up / mod up。
        assert_eq!(
            gate.shortcut_click(
                keycode::LETTER_A + 23,
                modifier::CTRL,
                keycode::CTRL,
                modifier::CTRL
            ),
            vec![
                key_event(keycode::CTRL, true, None, modifier::CTRL),
                key_event(keycode::LETTER_A + 23, true, None, modifier::CTRL),
                key_event(keycode::LETTER_A + 23, false, None, modifier::CTRL),
                key_event(keycode::CTRL, false, None, modifier::CTRL),
            ]
        );
        // 临时补的修饰键抬起后状态归零，不留待回收。
        assert!(gate.release_all().is_empty());
    }

    // ── 坐标 / 尺寸换算的边界 ───────────────────────────────────────

    #[test]
    fn scale_axis_is_bounded_and_never_panics() {
        // 显示区域宽度为 0（画面还没布局好）→ 0，不做除零。
        assert_eq!(scale_axis(10.0, 0.0, 1920), 0);
        assert_eq!(scale_axis(0.0, -5.0, 1920), 0);
        // 左 / 上溢出被夹到 0；右 / 下溢出被夹到 max。
        assert_eq!(scale_axis(-100.0, 100.0, 100), 0);
        assert_eq!(scale_axis(50.0, 100.0, 100), 50);
        assert_eq!(scale_axis(200.0, 100.0, 100), 100);
        // 极大 / 极小偏移不 panic、不产生负数或溢出。
        assert!(scale_axis(f32::MAX, 1.0, u32::MAX) > 0);
        assert_eq!(scale_axis(f32::MIN, 1.0, u32::MAX), 0);
    }

    /// 远端光标形状 → egui 图标：**每个变体**都覆盖。
    ///
    /// 关键语义（用户明确要求）：`Hidden`（远端隐藏光标）、`Unknown`（自定义光标）、
    /// `UpArrow` 与 `None`（对端平台不支持）一律显示**默认箭头**——不要改成隐藏本机光标。
    #[test]
    fn cursor_icon_maps_every_shape() {
        use egui::CursorIcon as Icon;
        let cases = [
            (None, Icon::Default),
            (Some(CursorShape::Arrow), Icon::Default),
            (Some(CursorShape::IBeam), Icon::Text),
            (Some(CursorShape::Hand), Icon::PointingHand),
            (Some(CursorShape::Crosshair), Icon::Crosshair),
            (Some(CursorShape::Wait), Icon::Wait),
            (Some(CursorShape::AppStarting), Icon::Progress),
            (Some(CursorShape::Help), Icon::Help),
            (Some(CursorShape::SizeNS), Icon::ResizeVertical),
            (Some(CursorShape::SizeWE), Icon::ResizeHorizontal),
            (Some(CursorShape::SizeNWSE), Icon::ResizeNwSe),
            (Some(CursorShape::SizeNESW), Icon::ResizeNeSw),
            (Some(CursorShape::SizeAll), Icon::Move),
            (Some(CursorShape::No), Icon::NotAllowed),
            (Some(CursorShape::UpArrow), Icon::Default),
            (Some(CursorShape::Unknown), Icon::Default),
            (Some(CursorShape::Hidden), Icon::Default),
        ];
        for (shape, want) in cases {
            assert_eq!(cursor_icon(shape), want, "形状 {shape:?} 应映射为 {want:?}");
        }
    }

    /// 关窗后（`wakeup = false`）帧通道不得再对会话 viewport 请求重绘：对已销毁的 viewport
    /// 调 `request_repaint_of` 会让 egui 每帧重建僵尸 `ViewportState`、抢 Context 写锁并
    /// 唤醒事件循环（见 `GuiFrameSink::wakeup`）。
    #[test]
    fn sink_skips_viewport_wakeup_when_window_closed() {
        use std::sync::atomic::AtomicUsize;

        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        let ctx = egui::Context::default();
        ctx.set_request_repaint_callback(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        let shared: Arc<Mutex<FrameState>> = Arc::new(Mutex::new(FrameState::default()));
        let wakeup = Arc::new(AtomicBool::new(false));
        let sink = GuiFrameSink {
            shared: Arc::clone(&shared),
            ctx: ctx.clone(),
            viewport: egui::ViewportId::ROOT,
            wakeup: Arc::clone(&wakeup),
        };
        sink.on_cursor(CursorShape::IBeam);
        assert_eq!(
            wakes.load(Ordering::Relaxed),
            0,
            "窗口关闭时不应唤醒会话视口重绘"
        );
        wakeup.store(true, Ordering::Relaxed);
        sink.on_cursor(CursorShape::IBeam);
        assert!(
            wakes.load(Ordering::Relaxed) > 0,
            "窗口打开后应恢复唤醒会话视口"
        );
    }

    /// 引擎侧收到的光标形状必须写进共享槽（UI 每帧从那里读）。
    #[test]
    fn sink_records_cursor_shape() {
        let shared: Arc<Mutex<FrameState>> = Arc::new(Mutex::new(FrameState::default()));
        let sink = GuiFrameSink {
            shared: Arc::clone(&shared),
            ctx: egui::Context::default(),
            viewport: egui::ViewportId::ROOT,
            wakeup: Arc::new(AtomicBool::new(true)),
        };
        assert_eq!(shared.lock().unwrap().cursor_shape, None);
        sink.on_cursor(CursorShape::IBeam);
        assert_eq!(
            shared.lock().unwrap().cursor_shape,
            Some(CursorShape::IBeam)
        );
        // 隐藏光标也是一条有效形状（映射成默认箭头发生在 UI 侧，不在接收侧）。
        sink.on_cursor(CursorShape::Hidden);
        assert_eq!(
            shared.lock().unwrap().cursor_shape,
            Some(CursorShape::Hidden)
        );
    }

    #[test]
    fn valid_frame_dims_checks_length_and_nonzero_size() {
        let frame = DecodedFrame {
            display: 0,
            width: 2,
            height: 2,
            seq: 0,
            rgba: vec![0; 16],
            nv12: None,
            capture_ts_us: 0,
        };
        assert_eq!(valid_frame_dims(&frame), Some((2, 2)));
        // 像素数据长度与尺寸不符 → 拒。
        let short = DecodedFrame {
            rgba: vec![0; 15],
            ..frame.clone()
        };
        assert_eq!(valid_frame_dims(&short), None);
        let long = DecodedFrame {
            rgba: vec![0; 17],
            ..frame.clone()
        };
        assert_eq!(valid_frame_dims(&long), None);
        // 任一维为 0 → 拒。
        let zero_w = DecodedFrame {
            width: 0,
            height: 2,
            rgba: Vec::new(),
            ..frame.clone()
        };
        assert_eq!(valid_frame_dims(&zero_w), None);
        let zero_h = DecodedFrame {
            width: 2,
            height: 0,
            rgba: Vec::new(),
            ..frame.clone()
        };
        assert_eq!(valid_frame_dims(&zero_h), None);
        // 尺寸乘积溢出 usize → 拒（不 panic）。用 u32::MAX×u32::MAX×4 会溢出。
        let huge = DecodedFrame {
            width: u32::MAX,
            height: u32::MAX,
            rgba: Vec::new(),
            ..frame
        };
        assert_eq!(valid_frame_dims(&huge), None);
    }

    /// 回归锁：补丁路径必须**复用同一块共享缓冲**，不得再「`composite` 一份 + `latest` 一份」
    /// 或 clone 整帧；渲染侧拿到的应是脏矩形，而不是整帧。
    #[test]
    fn patch_path_reuses_the_shared_buffer_without_cloning() {
        let shared: Arc<Mutex<FrameState>> = Arc::new(Mutex::new(FrameState::default()));
        let sink = GuiFrameSink {
            shared: Arc::clone(&shared),
            ctx: egui::Context::default(),
            viewport: egui::ViewportId::ROOT,
            wakeup: Arc::new(AtomicBool::new(true)),
        };
        sink.on_frame(DecodedFrame {
            display: 0,
            width: 8,
            height: 8,
            seq: 1,
            rgba: Vec::new(),
            nv12: Some(DecodedNv12 {
                y: vec![0x11; 64],
                uv: vec![0x22; 32],
            }),
            capture_ts_us: 0,
        });
        let first = shared
            .lock()
            .unwrap()
            .composite
            .clone()
            .expect("全帧应建立合成缓冲");
        assert!(matches!(
            first.take_upload(false),
            Some(UploadChunk::Full { .. })
        ));
        // 全帧不再留一份在 `latest` 里（RGBA 路径专用）。
        assert!(shared.lock().unwrap().latest.is_none());

        sink.on_patch(DecodedPatch {
            display: 0,
            width: 8,
            height: 8,
            rects: vec![ScreenPatch {
                x: 2,
                y: 2,
                width: 4,
                height: 2,
                nv12: vec![0x33; 12],
            }],
            capture_ts_us: 0,
        });
        let second = shared
            .lock()
            .unwrap()
            .composite
            .clone()
            .expect("补丁不应清空缓冲");
        assert!(
            Arc::ptr_eq(&first, &second),
            "补丁路径必须复用同一块缓冲（不得 clone 整帧/换实例）"
        );
        assert_eq!(shared.lock().unwrap().patch_count, 1);
        match second.take_upload(false) {
            Some(UploadChunk::Rects(rects)) => {
                assert_eq!(rects.len(), 1);
                assert_eq!(
                    rects[0].rect,
                    nv12_renderer::DirtyRect {
                        x: 2,
                        y: 2,
                        width: 4,
                        height: 2
                    }
                );
                assert_eq!(rects[0].y, vec![0x33; 8]);
                assert_eq!(rects[0].uv, vec![0x33; 4]);
            }
            _ => panic!("补丁应只登记脏矩形，不应整帧上传"),
        }
        // 数据确实原地写进共享缓冲。
        second.with_data(|data| {
            assert_eq!(data.y[2 * 8 + 2], 0x33);
            assert_eq!(data.y[0], 0x11, "矩形外不应被写");
        });
    }

    /// 没有基底 / 尺寸不符 / 矩形非法：整批丢弃，缓冲与计数都不动（等引擎回关键帧）。
    #[test]
    fn patch_is_dropped_without_a_matching_composite() {
        let shared: Arc<Mutex<FrameState>> = Arc::new(Mutex::new(FrameState::default()));
        let sink = GuiFrameSink {
            shared: Arc::clone(&shared),
            ctx: egui::Context::default(),
            viewport: egui::ViewportId::ROOT,
            wakeup: Arc::new(AtomicBool::new(true)),
        };
        let valid = ScreenPatch {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
            nv12: vec![0x44; 6],
        };
        // 1) 还没有全帧。
        sink.on_patch(DecodedPatch {
            display: 0,
            width: 8,
            height: 8,
            rects: vec![valid.clone()],
            capture_ts_us: 0,
        });
        assert_eq!(shared.lock().unwrap().patch_count, 0);

        // 2) 有基底但尺寸不符。
        sink.on_frame(DecodedFrame {
            display: 0,
            width: 8,
            height: 8,
            seq: 1,
            rgba: Vec::new(),
            nv12: Some(DecodedNv12 {
                y: vec![0x11; 64],
                uv: vec![0x22; 32],
            }),
            capture_ts_us: 0,
        });
        let composite = shared.lock().unwrap().composite.clone().unwrap();
        assert!(composite.take_upload(false).is_some());
        sink.on_patch(DecodedPatch {
            display: 0,
            width: 4,
            height: 4,
            rects: vec![valid.clone()],
            capture_ts_us: 0,
        });
        assert_eq!(shared.lock().unwrap().patch_count, 0);

        // 3) 尺寸对上但矩形越界：整批丢弃、缓冲不变、不登记脏区。
        sink.on_patch(DecodedPatch {
            display: 0,
            width: 8,
            height: 8,
            rects: vec![
                ScreenPatch {
                    x: 0,
                    ..valid.clone()
                },
                ScreenPatch { x: 8, ..valid },
            ],
            capture_ts_us: 0,
        });
        assert_eq!(shared.lock().unwrap().patch_count, 0);
        assert!(
            composite.take_upload(false).is_none(),
            "非法批次不应登记脏区"
        );
        composite.with_data(|data| assert_eq!(data.y, vec![0x11; 64]));
    }

    /// 采集时刻的哨兵语义：`0` 是对端未填（→ `None`），非零原样保留。
    #[test]
    fn capture_timestamp_treats_zero_as_unknown() {
        assert_eq!(capture_timestamp(0), None);
        assert_eq!(capture_timestamp(1), Some(1));
        assert_eq!(capture_timestamp(u64::MAX), Some(u64::MAX));
    }

    /// 成功上屏的全帧必须把被控端采集时刻记进共享槽（角标据此算「采集 → 上屏」）。
    #[test]
    fn sink_records_capture_timestamp_of_applied_frames() {
        let shared: Arc<Mutex<FrameState>> = Arc::new(Mutex::new(FrameState::default()));
        let sink = GuiFrameSink {
            shared: Arc::clone(&shared),
            ctx: egui::Context::default(),
            viewport: egui::ViewportId::ROOT,
            wakeup: Arc::new(AtomicBool::new(true)),
        };
        assert_eq!(shared.lock().unwrap().last_capture_ts_us, None);
        sink.on_frame(DecodedFrame {
            display: 0,
            width: 4,
            height: 4,
            seq: 1,
            rgba: vec![0; 64],
            nv12: None,
            capture_ts_us: 1234,
        });
        assert_eq!(shared.lock().unwrap().last_capture_ts_us, Some(1234));
        // 对端未填（旧协议/降级）→ 回到未知，不把 0 当成一个真实时刻。
        sink.on_frame(DecodedFrame {
            display: 0,
            width: 4,
            height: 4,
            seq: 2,
            rgba: vec![0; 64],
            nv12: None,
            capture_ts_us: 0,
        });
        assert_eq!(shared.lock().unwrap().last_capture_ts_us, None);
    }

    #[test]
    fn valid_frame_dims_accepts_packed_nv12() {
        let nv12_frame = |y: Vec<u8>, uv: Vec<u8>| DecodedFrame {
            display: 0,
            width: 4,
            height: 4,
            seq: 0,
            rgba: Vec::new(),
            nv12: Some(DecodedNv12 { y, uv }),
            capture_ts_us: 0,
        };
        // 4×4 → Y 16 字节、UV 8 字节。
        assert_eq!(
            valid_frame_dims(&nv12_frame(vec![0; 16], vec![0; 8])),
            Some((4, 4))
        );
        // 任一平面长度不符 → 拒。
        assert_eq!(valid_frame_dims(&nv12_frame(vec![0; 15], vec![0; 8])), None);
        assert_eq!(valid_frame_dims(&nv12_frame(vec![0; 16], vec![0; 7])), None);
        assert_eq!(valid_frame_dims(&nv12_frame(vec![0; 16], vec![0; 9])), None);
        // 0 尺寸即便长度看起来自洽也拒（0 长度会匹配 0*0）。
        let zero = DecodedFrame {
            width: 0,
            height: 0,
            ..nv12_frame(Vec::new(), Vec::new())
        };
        assert_eq!(valid_frame_dims(&zero), None);
    }

    // ── RemoteView：会话复位时的剪贴板读取槽清理 ─────────────────────

    /// 会话复位必须清空本机剪贴板读取槽，并作废上一会话在途读取的结果（防跨会话残留）。
    #[test]
    fn reset_session_clears_clipboard_read_slot_and_invalidates_in_flight() {
        let mut view = RemoteView::new();
        // 上一会话遗留的读取结果：复位后应被清空。
        let stale_gen = view.clipboard_read_gen;
        if let Ok(mut guard) = view.clipboard_read.lock() {
            *guard = Some((stale_gen, Ok("上一会话".to_owned())));
        }
        // 上一会话的光标形状同样不能带进下一场（否则新会话首条 CursorShape 到达前会显示旧图标）。
        if let Ok(mut guard) = view.shared.lock() {
            guard.cursor_shape = Some(CursorShape::IBeam);
        }
        assert_eq!(view.cursor_shape(), Some(CursorShape::IBeam));
        view.reset_session();
        assert_eq!(view.take_clipboard_read(), None);
        assert_eq!(view.cursor_shape(), None);

        // 在途线程在复位之后才写回旧一代的结果：必须被丢弃，不能流入下一次取回。
        if let Ok(mut guard) = view.clipboard_read.lock() {
            *guard = Some((stale_gen, Ok("迟到的上一会话".to_owned())));
        }
        assert_eq!(view.take_clipboard_read(), None);

        // 当前一代的结果正常返回。
        let fresh_gen = view.clipboard_read_gen;
        if let Ok(mut guard) = view.clipboard_read.lock() {
            *guard = Some((fresh_gen, Ok("当前会话".to_owned())));
        }
        assert_eq!(view.take_clipboard_read(), Some(Ok("当前会话".to_owned())));
        // 取走即清，第二次取回为空。
        assert_eq!(view.take_clipboard_read(), None);
    }

    /// Windows：会话复位必须复位剪贴板序列号门控，保证新会话第一次轮询真正读一次本机
    /// 剪贴板（即使系统剪贴板内容与上一会话结束时相同）。
    #[cfg(target_os = "windows")]
    #[test]
    fn reset_session_resets_clipboard_sequence_gate() {
        let mut view = RemoteView::new();
        assert!(view.clipboard_seq_gate.observe(42));
        assert!(!view.clipboard_seq_gate.observe(42));
        view.reset_session();
        assert!(view.clipboard_seq_gate.observe(42));
    }

    /// 会话复位必须清掉共享槽里的上一场画面（RGBA `latest` 与 NV12 `composite`）：
    /// 残留会让重连后的新会话首帧到达前显示上次最后一帧；若新会话视频未就绪，画面会
    /// 一直冻结在旧帧而输入通道仍工作。
    #[test]
    fn reset_session_clears_stale_frames() {
        let mut view = RemoteView::new();
        if let Ok(mut guard) = view.shared.lock() {
            guard.latest = Some(DecodedFrame {
                display: 0,
                width: 2,
                height: 2,
                seq: 7,
                rgba: vec![9; 16],
                nv12: None,
                capture_ts_us: 123,
            });
            guard.composite = CompositeFrame::new(
                2,
                2,
                DecodedNv12 {
                    y: vec![1; 4],
                    uv: vec![2; 2],
                },
            )
            .map(Arc::new);
            guard.displays.push(DisplayInfo {
                id: 0,
                width: 2,
                height: 2,
                name: "old".into(),
                primary: true,
            });
            guard.closed = Some("上一场结束".into());
            guard.clipboard_in = Some("old".into());
            guard.patch_count = 3;
        }
        view.reset_session();
        let guard = view.shared.lock().expect("锁");
        assert!(guard.latest.is_none(), "旧 RGBA 帧不得残留");
        assert!(guard.composite.is_none(), "旧 NV12 合成帧不得残留");
        assert!(guard.displays.is_empty(), "旧显示器列表不得残留");
        assert!(guard.closed.is_none(), "旧关闭原因不得污染新会话");
        assert!(guard.clipboard_in.is_none());
        assert_eq!(guard.patch_count, 0);
        assert!(guard.last_capture_ts_us.is_none());
        assert!(guard.cursor_shape.is_none());
    }

    /// 断线自动重连的判据：开关 + 非主动结束 + **结束的是本端当控制器的那场**。
    ///
    /// 最后一条是真实场景里最容易漏的：`reconnect.target` 是用户上次手动连接时记下的、跨会话
    /// 留存，而本端也可能被别人控制。若不比对 `session_id`，被控会话断线会让本端去拨上一次的
    /// 对端，对端那边弹出没人请求过的接入确认弹窗。
    #[test]
    fn auto_reconnect_requires_the_ended_session_to_be_our_own_controller_session() {
        let mut view = RemoteView::new();
        view.last_session_id = Some("sess-ctl".to_owned());

        assert!(
            view.should_auto_reconnect("sess-ctl", false, true),
            "本端控制器会话断线 → 重连"
        );
        assert!(
            !view.should_auto_reconnect("sess-other", false, true),
            "结束的是别的会话（本端被控）→ 不该由本端拨号"
        );
        assert!(
            !view.should_auto_reconnect("sess-ctl", true, true),
            "主动结束 → 不重连"
        );
        assert!(
            !view.should_auto_reconnect("sess-ctl", false, false),
            "开关关闭 → 不重连"
        );

        // 从未跟踪过控制器会话（本端只被控过）：任何结束事件都不触发。
        view.last_session_id = None;
        assert!(!view.should_auto_reconnect("sess-ctl", false, true));
    }

    /// 工具条收起/展开的一对动作必须同时改「显式选择」与「自动隐藏结果」。
    ///
    /// 回归锁：收起态由 `toolbar_collapsed` 决定，但渲染分支读的是 `toolbar_visible`——只改前者
    /// 会让下一帧照样画出整条工具条；反过来展开时不重置计时，工具条会立刻被自动隐藏吞掉。
    #[test]
    fn collapsing_and_expanding_toolbar_toggle_both_flags() {
        let mut view = RemoteView::new();
        view.toolbar_visible = true;
        view.collapse_toolbar();
        assert!(view.toolbar_collapsed);
        assert!(!view.toolbar_visible, "收起后不应再画展开态工具条");

        // 假装用户已经静止很久；展开必须把这个计时拉回现在。
        view.last_pointer_move = Instant::now()
            .checked_sub(Duration::from_secs(600))
            .expect("测试时钟应能回退十分钟");
        view.expand_toolbar();
        assert!(!view.toolbar_collapsed);
        assert!(view.toolbar_visible, "展开后必须立刻可见");
        assert!(
            view.last_pointer_move.elapsed() < Duration::from_secs(1),
            "展开应重置自动隐藏计时，否则开启自动隐藏时它会瞬间消失"
        );
    }

    /// 本机文件浏览器排序：目录在前、同类按名称不区分大小写（稳定）。
    #[test]
    fn local_entries_sort_dirs_first_then_case_insensitive_name() {
        let entry = |name: &str, is_dir: bool| LocalEntry {
            name: name.to_owned(),
            path: PathBuf::from(name),
            is_dir,
            size: 0,
        };
        let mut entries = vec![
            entry("zeta.txt", false),
            entry("Beta", true),
            entry("alpha.txt", false),
            entry("alpha", true),
            entry("Gamma.txt", false),
        ];
        sort_local_entries(&mut entries);
        let order: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            order,
            vec!["alpha", "Beta", "alpha.txt", "Gamma.txt", "zeta.txt"],
            "目录必须排在文件前，同类按名称不区分大小写"
        );
    }

    /// 传输速度估算：首次只记基线；满 0.5 秒才重算；不足间隔沿用上次；完成后可清理。
    #[test]
    fn transfer_rate_samples_after_interval_and_cleans_up() {
        let mut inputs = SessionInputs::default();
        let t0 = Instant::now();
        assert_eq!(
            inputs.update_transfer_rate(7, 0, t0),
            None,
            "首次只登记基线"
        );
        // 未满 0.5 秒：不更新速率（仍为 None），也不改写基线。
        assert_eq!(
            inputs.update_transfer_rate(7, 100, t0 + Duration::from_millis(200)),
            None
        );
        // 满 1 秒、已传 1000 字节：速率 = 1000 B/s。
        let rate = inputs.update_transfer_rate(7, 1000, t0 + Duration::from_secs(1));
        assert_eq!(rate, Some(1000.0));
        // 紧接着的调用（不足间隔）沿用上次速率，不因 1 帧的抖动重算。
        let held = inputs.update_transfer_rate(7, 1000, t0 + Duration::from_millis(1100));
        assert_eq!(held, Some(1000.0));
        // 清理不在途的传输采样。
        inputs.retain_transfer_samples(&[]);
        assert!(inputs.transfer_samples.is_empty());
    }
}
