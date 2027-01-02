//! 平台分派与权限/配置：平台标识、权限探测/请求、硬件编解码工厂、平台三件套装配、
//! 下载/共享目录，以及各平台实现（`linux` / `macos` / `windows` / `unsupported`）的分派。

use std::sync::Arc;

use rust_tunnel_remote::{
    InputSink, RemoteError, RemoteManager, RemoteResult, ScreenSource, VideoDecoderFactory,
    VideoEncoderFactory,
};
#[cfg(target_os = "macos")]
use rust_tunnel_remote::{KeyEvent, MouseButton};

use super::EnigoInput;

// 每个平台模块提供：`NAME` / `permissions()` / `open_settings()` /
// `screen_and_input(mode)`。输入注入三平台都是 `enigo`；采集按平台分派——Windows
// 用户会话走 WGC/DXGI，macOS 走 ScreenCaptureKit，其余走 xcap。`PlatformMode::Instance`
// 只有 Windows 有对应实现（见 `win_desktop`），其余平台按 GUI 那套返回。
#[cfg(target_os = "linux")]
use super::linux as platform;
#[cfg(target_os = "macos")]
use super::macos as platform;
#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
use super::unsupported as platform;
#[cfg(target_os = "windows")]
use super::windows as platform;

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
/// 控制器侧的 [`crate::remote::InputGate::release_all`] 在会话结束时会把抬起事件发过线来；但**链路被硬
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
    let screen: Arc<dyn ScreenSource> = Arc::new(super::win_video::screen());
    #[cfg(target_os = "macos")]
    let screen: Arc<dyn ScreenSource> = Arc::new(super::mac_capture::screen());
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let screen: Arc<dyn ScreenSource> = Arc::new(super::capture::XcapScreen);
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
        screen: Arc::new(super::mac_capture::screen()),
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
        super::win_video::factories(probe_decoders)
    }
    #[cfg(target_os = "macos")]
    {
        super::mac_video::factories(probe_decoders)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        // 其余平台没有硬件工厂，参数只为保持签名一致。
        let _ = probe_decoders;
        HardwareFactories::default()
    }
}

/// 只探测控制器侧解码器（H.264 / H.265），返回 `(h264, h265)` 工厂对。
///
/// 与 [`hardware_factories_with_decoders`] 的解码器分支同一套实现。GUI 启动时不再调用它：
/// 引擎在**第一次构造控制器会话配置**时才经惰性探测回调调用一次（见
/// `RemoteManagerConfig::lazy_decoder_factories`），被控端与无人值守实例永远不调。
/// 非 Windows/macOS 平台没有硬件解码器工厂，恒返回 `(None, None)`。
#[must_use]
pub fn decoder_factories() -> super::DecoderFactoryPair {
    #[cfg(target_os = "windows")]
    {
        super::win_video::decoder_factories()
    }
    #[cfg(target_os = "macos")]
    {
        super::mac_video::decoder_factories()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        (None, None)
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
