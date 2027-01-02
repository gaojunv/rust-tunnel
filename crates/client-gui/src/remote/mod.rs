//! 远程控制的 GUI 侧胶水。
//!
//! # 职责
//!
//! - **平台分派**（[`platform`]）：[`macos`] / [`windows`] / [`linux`] 只放各平台差异（权限探测、
//!   系统设置跳转、平台名）与平台三件套装配。输入注入三平台都是 [`EnigoInput`]（`enigo` 内部
//!   消化差异）；采集按平台分派：Windows 用户会话走 `win_video`，macOS 走 `mac_capture`
//!   （ScreenCaptureKit），其余平台走 `capture` 的 [`XcapScreen`]。
//! - **输入与键码**（`input` / [`keycode`] / [`modifier`]）：egui 键码/修饰键编码、键码 →
//!   `enigo`/VK 映射、输入门控状态机与滚轮换算。
//! - **帧 → UI 通道**（`capture`）：[`GuiFrameSink`] 在引擎的运行时线程被调用，只把**已解码**
//!   帧塞进共享槽并 `request_repaint`，绝不在该线程做解码/缩放。
//! - **会话视图状态**（`view`）：[`RemoteView`] 持有 egui 纹理与输入捕获的边沿状态（上一鼠标
//!   位置、按键/修饰键状态）；`files` 放本机文件浏览与传输速率估算的纯数据逻辑。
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
// 零拷贝直出路径的 FSR1（EASU + RCAS）放大增强：单张 BGRA8 源按 luma 锐化。
mod zero_copy_fsr;
// NV12 上屏埋点（解码完成 → wgpu `paint` 回调的 present_ms、合并/跳过帧计数）：全平台编译，
// 写入点在 `GuiFrameSink` 与 `Nv12Callback::paint`，读取接口/周期日志见模块文档。
pub mod present_stats;
// A/B 截图 harness（CAS 放大锐化的开/关对照）：只在测试里编译，需要真 GPU，手动 `--ignored` 跑。
#[cfg(test)]
mod nv12_cas_ab;
pub mod reconnect;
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

// ── 按职责拆出的子模块 ──────────────────────────────────────────────
// 各子模块的公有项都在下方 `pub use` 回根，外部路径（`crate::remote::X`）保持不变。

// 平台分派与权限/配置：平台标识、权限探测/请求、硬件编解码工厂、平台三件套装配、下载/共享目录。
mod platform;
// 跨平台输入：egui 键码/修饰键编码、键码 → enigo/VK 映射、enigo 注入、输入门控状态机、滚轮换算。
mod input;
// 屏幕采集（xcap 回退）、锁屏与「帧 → UI 通道」（画面共享槽 + egui 侧帧接收器）。
mod capture;
// 本机文件浏览器条目排序与传输速率估算（纯数据，便于单测）。
mod files;
/// 多会话语视图容器：每个控制端会话一份 [`RemoteView`] 与帧通道工厂。
pub mod sessions;
/// 会话窗口的引擎前端接口（`SessionBackend` / `UiStateSource`）：窗口只经这里读写引擎侧状态。
pub mod frontend;
/// 帧桥协议（B1 第 2 阶段）：主进程引擎 → 会话窗口子进程的共享内存帧槽线格式与三缓冲索引机。
///
/// 目前只有协议定义与单测，尚未接入运行路径（第 3 阶段接映射层/子进程入口）；接入后移除
/// 下面的死代码豁免。
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "B1 第 2 阶段先定义协议与单测，第 3 阶段接入子进程后移除")
)]
pub mod frame_bridge;
/// 会话窗口 IPC 协议（B1 第 3 阶段）：主进程 ↔ 会话窗口子进程的管道消息定义、帧格式与单测。
///
/// 与 `frame_bridge` 相同：目前只有协议定义与单测，后续阶段接入命名管道与子进程入口。
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "B1 第 3 阶段先定义协议与单测，接入子进程后移除")
)]
pub mod session_ipc;
/// 会话窗口桥传输层（B1 第 3 阶段）：回环 TCP 承载 IPC 消息 + Windows 共享内存承载帧槽。
///
/// 与 `session_ipc` 相同：单测先行，后续接入子进程入口后移除死代码豁免。
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "B1 第 3 阶段先定义传输层与单测，接入子进程后移除")
)]
pub mod session_io;
// 会话视图状态：RemoteView / SessionInputs / FramePaint / 坐标与光标换算。
mod view;
// 会话视图的纯换算辅助（帧校验/转换、坐标缩放、光标图标、退出组合键）。
mod view_ops;
// 跨平台键码表（公开路径 `crate::remote::keycode::*` 不变；见模块文档）。
pub mod keycode;
// 修饰键位掩码（公开路径 `crate::remote::modifier::*` 不变）。
pub mod modifier;

pub use clipboard_sync::{ClipboardAction, ClipboardSync};
pub use reconnect::{ReconnectState, ReconnectStep, ReconnectTarget};
pub use view_scale::{display_size, initial_window_size, ViewScale, WindowSize, MIN_INNER};

pub(crate) use platform::gui_platform_handles;
#[cfg(target_os = "macos")]
pub(crate) use platform::login_window_handles;
#[cfg(target_os = "macos")]
pub(crate) use platform::request_screen_capture;
pub use platform::{
    decoder_factories, download_dir, effective_prefer_h265, h265_disabled_by_env,
    hardware_factories_with_decoders, install_platform, open_permission_settings, permissions,
    platform_name, request_permission, share_dir, HardwareFactories, PermissionKind, Permissions,
    PlatformHandles, PlatformMode, SessionRelease, SystemClipboard,
};

/// `(H.264 解码器, H.265 解码器)` 工厂对（控制器侧；引擎的惰性探测回调返回它）。
pub type DecoderFactoryPair = rust_tunnel_remote::DecoderFactoryPair;

/// 交给引擎的**惰性解码器探测**回调（`RemoteManagerConfig::lazy_decoder_factories`）。
///
/// 引擎在第一次构造控制器会话配置时调用它一次并缓存结果；启动阶段、纯被控用户因此都不再
/// 为解码器探测付驱动侧常驻内存（见 `platform::decoder_factories` 的说明）。
#[must_use]
pub fn lazy_decoder_probe() -> rust_tunnel_remote::DecoderFactoryProbe {
    std::sync::Arc::new(|| {
        let started = std::time::Instant::now();
        let (h264, h265) = decoder_factories();
        tracing::info!(
            h264 = h264.is_some(),
            h265 = h265.is_some(),
            elapsed_ms = started.elapsed().as_millis(),
            "首次控制会话：解码器探测完成（惰性，仅一次）"
        );
        (h264, h265)
    })
}

pub use input::{
    code_to_enigo, code_to_vk, egui_key_to_code, egui_modifiers, EnigoInput, InputGate,
};

pub(crate) use capture::lock_platform_screen;
#[cfg(not(target_os = "macos"))]
pub use capture::XcapScreen;
pub use capture::{FrameState, GuiFrameSink};

pub use files::{
    list_local_entries, local_home_dir, sort_local_entries, LocalEntry, TransferSample,
    LOCAL_PICKER_LIMIT,
};

pub use view::{ControlPanelKind, FramePaint, RemoteView, SessionInputs, ViewPrefs};

// 音频平台适配：Windows 是 WASAPI loopback，macOS 是 ScreenCaptureKit 系统声音 +
// AudioQueue；两者都经 Opus 编解码。
#[cfg(target_os = "windows")]
mod audio;
#[cfg(target_os = "macos")]
mod mac_audio;

use std::sync::Arc;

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

// ── 数据面建立（延迟构造）────────────────────────────────────────────
//
// 实现在 `rust-tunnel-remote` 的 `signaling::LazyTransport`：它把 `RemoteAccessTransport` 的构造
// 推迟到 `RemoteParams` 到手，并在拿到参数时**立即**构造（= 立即向会合服务器登记），
// 避免「控制器先发中继请求、被控端还没登记」导致的推送丢失。这里只做转出，便于本模块引用。
pub use rust_tunnel_remote::signaling::LazyTransport;

#[cfg(test)]
mod tests;
/// 会话窗口子进程拆分（B1 第 3 阶段落地）：主进程桥接 + 子进程会话窗口入口。
pub mod window_bridge;
