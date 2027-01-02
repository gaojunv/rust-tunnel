//! 会话窗口的「引擎前端接口」：窗口只经这里读写引擎侧状态，不直接依赖具体引擎类型。
//!
//! # 为什么有这一层
//!
//! 方案 B（主窗口 Glow、远程会话窗口独立进程 wgpu）要求会话窗口将来跑在**另一个进程**里：
//! 那边没有 `RemoteManager`，拿不到 `SessionHandle`，只有一条到主进程的 IPC。把窗口用到的
//! 引擎能力收敛成 [`SessionBackend`]（会话级命令 + 本会话快照）与 [`UiStateSource`]（全局
//! 状态快照）两个 trait 后：
//!
//! - 进程内实现（本文件）：[`SessionHandle`] / [`RemoteManager`] 直连，行为与旧代码逐字节等价；
//! - 子进程实现（后续阶段）：命令写入命名管道、状态快照从共享内存读出即可，窗口 UI 与
//!   [`super::RemoteView`] 一行不用改。
//!
//! 约定：trait 方法必须**无阻塞、可高频调用**（窗口每帧都会调），且语义与 `SessionHandle` 上
//! 对应的固有方法完全一致——实现体只做转发，不在这里加任何策略。

use std::path::Path;
use std::sync::Arc;

use rust_tunnel_common::protocol::RemoteMode;
use rust_tunnel_remote::{InputEvent, QualityPreset, RemoteManager, RemoteUiState, SessionHandle};

/// 会话窗口依赖的**会话级**引擎能力：对该会话下命令 + 读该会话的 UI 状态快照。
///
/// 实现者：进程内的 [`SessionHandle`]（见下方 `impl`）；将来的子进程前端另有一份实现，
/// 把命令经 IPC 发回主进程、快照取最近一次同步结果。
pub trait SessionBackend: Send + Sync {
    /// 本会话 ID。
    fn id(&self) -> &str;

    /// 该会话的完整状态快照（全局字段 + 该会话读数与 `active` 信息）。
    fn snapshot(&self) -> RemoteUiState;

    /// 把该会话设为引擎焦点。
    fn focus(&self);

    /// 暂停/恢复该会话的视频解码（会话窗口关闭/隐藏时暂停，重开时恢复）。
    fn set_video_paused(&self, paused: bool);

    /// 投递输入事件到该会话。
    fn send_input(&self, event: InputEvent);

    /// 请求该会话对端切换到某台显示器。
    fn select_display(&self, display: u32);

    /// 向该会话下发画质档位。
    fn set_quality(&self, preset: QualityPreset);

    /// 向该会话下发帧率上限。
    fn set_frame_rate(&self, fps: u8);

    /// 把本机剪贴板文本发给该会话对端。
    fn send_clipboard(&self, text: String);

    /// 请求该会话对端把它的剪贴板发过来。
    fn request_clipboard(&self);

    /// 立刻对该会话探测一次延迟。
    fn ping(&self);

    /// 列出该会话对端共享目录下的内容。
    fn list_remote_dir(&self, path: &str);

    /// 下载该会话对端的某个文件到本机下载目录。
    fn download_remote_file(&self, path: &str);

    /// 上传本机文件到该会话对端的共享目录。
    fn upload_local_file(&self, local: std::path::PathBuf, remote: &str);

    /// 取消该会话里的一次在途传输。
    fn cancel_transfer(&self, id: u64);

    /// 请求该会话的被控端锁定屏幕。
    fn lock_screen(&self);

    /// 请求该会话对端启停音频采集。
    fn set_audio_enabled(&self, enabled: bool);

    /// 设置控制端本地播放音量（百分比，0–200）。
    fn set_audio_volume(&self, percent: u32);

    /// 请求该会话立即尝试路径迁移（中继 → P2P 打洞）。
    fn trigger_migration(&self);

    /// 中断本会话（只影响它，不影响其它会话）。
    fn abort(&self);

    /// 再发起一个新会话（全局操作，不改动本句柄对应的会话）。
    fn request_connect(&self, target_client: &str, mode: RemoteMode);

    /// 后台重连：新会话建好后不抢占当前焦点。
    fn request_reconnect(&self, target_client: &str, mode: RemoteMode);

    /// 本端共享目录路径（未配置时 `None`）。
    fn share_dir(&self) -> Option<&Path>;

    /// 把引擎焦点切到任意会话（标签切换 / 快捷键用，不限于本句柄绑定的会话）。
    ///
    /// 返回 `false` = 目标会话不在活动表里（调用方应忽略这次切换）。
    fn focus_session(&self, session_id: &str) -> bool;

    /// 中断任意会话（标签条上的 ✕）——只影响它。
    fn abort_session(&self, session_id: &str);
}

impl SessionBackend for SessionHandle {
    fn id(&self) -> &str {
        SessionHandle::id(self)
    }

    fn snapshot(&self) -> RemoteUiState {
        SessionHandle::snapshot(self)
    }

    fn focus(&self) {
        SessionHandle::focus(self);
    }

    fn set_video_paused(&self, paused: bool) {
        SessionHandle::set_video_paused(self, paused);
    }

    fn send_input(&self, event: InputEvent) {
        SessionHandle::send_input(self, event);
    }

    fn select_display(&self, display: u32) {
        SessionHandle::select_display(self, display);
    }

    fn set_quality(&self, preset: QualityPreset) {
        SessionHandle::set_quality(self, preset);
    }

    fn set_frame_rate(&self, fps: u8) {
        SessionHandle::set_frame_rate(self, fps);
    }

    fn send_clipboard(&self, text: String) {
        SessionHandle::send_clipboard(self, text);
    }

    fn request_clipboard(&self) {
        SessionHandle::request_clipboard(self);
    }

    fn ping(&self) {
        SessionHandle::ping(self);
    }

    fn list_remote_dir(&self, path: &str) {
        SessionHandle::list_remote_dir(self, path);
    }

    fn download_remote_file(&self, path: &str) {
        SessionHandle::download_remote_file(self, path);
    }

    fn upload_local_file(&self, local: std::path::PathBuf, remote: &str) {
        SessionHandle::upload_local_file(self, local, remote);
    }

    fn cancel_transfer(&self, id: u64) {
        SessionHandle::cancel_transfer(self, id);
    }

    fn lock_screen(&self) {
        SessionHandle::lock_screen(self);
    }

    fn set_audio_enabled(&self, enabled: bool) {
        SessionHandle::set_audio_enabled(self, enabled);
    }

    fn set_audio_volume(&self, percent: u32) {
        SessionHandle::set_audio_volume(self, percent);
    }

    fn trigger_migration(&self) {
        SessionHandle::trigger_migration(self);
    }

    fn abort(&self) {
        SessionHandle::abort(self);
    }

    fn request_connect(&self, target_client: &str, mode: RemoteMode) {
        SessionHandle::request_connect(self, target_client, mode);
    }

    fn request_reconnect(&self, target_client: &str, mode: RemoteMode) {
        SessionHandle::request_reconnect(self, target_client, mode);
    }

    fn share_dir(&self) -> Option<&Path> {
        SessionHandle::share_dir(self)
    }

    fn focus_session(&self, session_id: &str) -> bool {
        self.manager().focus_session(session_id)
    }

    fn abort_session(&self, session_id: &str) {
        self.manager().abort_session(session_id);
    }
}

/// `Arc<dyn SessionBackend>` 自身也实现 [`SessionBackend`]（逐方法转发内层）。
///
/// 这样句柄的持有/传递形式（`Arc<dyn SessionBackend>`）与「把它当 `&dyn SessionBackend` 用」
/// 之间不用在每个调用点写 `.as_ref()`：`&arc` 经 Deref + unsize 自动成为 `&dyn SessionBackend`。
impl<T: SessionBackend + ?Sized> SessionBackend for Arc<T> {
    fn id(&self) -> &str {
        (**self).id()
    }

    fn snapshot(&self) -> RemoteUiState {
        (**self).snapshot()
    }

    fn focus(&self) {
        (**self).focus();
    }

    fn set_video_paused(&self, paused: bool) {
        (**self).set_video_paused(paused);
    }

    fn send_input(&self, event: InputEvent) {
        (**self).send_input(event);
    }

    fn select_display(&self, display: u32) {
        (**self).select_display(display);
    }

    fn set_quality(&self, preset: QualityPreset) {
        (**self).set_quality(preset);
    }

    fn set_frame_rate(&self, fps: u8) {
        (**self).set_frame_rate(fps);
    }

    fn send_clipboard(&self, text: String) {
        (**self).send_clipboard(text);
    }

    fn request_clipboard(&self) {
        (**self).request_clipboard();
    }

    fn ping(&self) {
        (**self).ping();
    }

    fn list_remote_dir(&self, path: &str) {
        (**self).list_remote_dir(path);
    }

    fn download_remote_file(&self, path: &str) {
        (**self).download_remote_file(path);
    }

    fn upload_local_file(&self, local: std::path::PathBuf, remote: &str) {
        (**self).upload_local_file(local, remote);
    }

    fn cancel_transfer(&self, id: u64) {
        (**self).cancel_transfer(id);
    }

    fn lock_screen(&self) {
        (**self).lock_screen();
    }

    fn set_audio_enabled(&self, enabled: bool) {
        (**self).set_audio_enabled(enabled);
    }

    fn set_audio_volume(&self, percent: u32) {
        (**self).set_audio_volume(percent);
    }

    fn trigger_migration(&self) {
        (**self).trigger_migration();
    }

    fn abort(&self) {
        (**self).abort();
    }

    fn request_connect(&self, target_client: &str, mode: RemoteMode) {
        (**self).request_connect(target_client, mode);
    }

    fn request_reconnect(&self, target_client: &str, mode: RemoteMode) {
        (**self).request_reconnect(target_client, mode);
    }

    fn share_dir(&self) -> Option<&Path> {
        (**self).share_dir()
    }

    fn focus_session(&self, session_id: &str) -> bool {
        (**self).focus_session(session_id)
    }

    fn abort_session(&self, session_id: &str) {
        (**self).abort_session(session_id);
    }
}

/// 会话窗口每帧读取「引擎当前全局状态」的来源（`RemoteUiState` 快照）。
///
/// 进程内实现直接读 `RemoteManager`；子进程实现读 IPC 同步线程写入的最新快照。
pub trait UiStateSource: Send + Sync {
    /// 当前引擎全局状态快照（含会话列表 / 焦点 / 待确认请求等）。
    fn snapshot(&self) -> RemoteUiState;
}

impl UiStateSource for RemoteManager {
    fn snapshot(&self) -> RemoteUiState {
        RemoteManager::snapshot(self)
    }
}

/// 把 `Arc<RemoteManager>` 包装成 `Arc<dyn UiStateSource>`（调用点写起来最短）。
#[must_use]
pub fn ui_state_source(manager: &Arc<RemoteManager>) -> Arc<dyn UiStateSource> {
    Arc::clone(manager) as Arc<dyn UiStateSource>
}

#[cfg(test)]
mod tests {
    //! 接口转发单测：进程内实现（`SessionHandle` / `RemoteManager`）经 `dyn` 调用必须与直连
    //! 固有方法一致——这是方案 B 后续用 IPC 实现替换时唯一要守住的契约。

    use std::sync::atomic::AtomicBool;

    use rust_tunnel_remote::{
        ApprovalPolicy, EncodeOptions, EstablishRequest, EstablishedStream, RemoteError,
        RemoteManagerConfig, RemoteResult, Role, TransportEstablisher,
    };

    use super::*;

    /// 演示用建立器：不发起任何网络连接。
    struct NeverEstablisher;

    #[async_trait::async_trait]
    impl TransportEstablisher for NeverEstablisher {
        async fn establish(
            &self,
            _request: EstablishRequest,
            _role: Role,
        ) -> RemoteResult<EstablishedStream> {
            Err(RemoteError::Unavailable("测试不建立传输".to_owned()))
        }
    }

    fn manager() -> Arc<RemoteManager> {
        let manager = RemoteManager::new(RemoteManagerConfig {
            server_host: "tunnel.example.com:3000".to_owned(),
            self_client_name: "home-pc".to_owned(),
            platform: "windows".to_owned(),
            displays: 1,
            enabled: true,
            establisher: Arc::new(NeverEstablisher),
            allow_native_resolution: false,
            encode: EncodeOptions::default(),
            share_dir: None,
            download_dir: std::env::temp_dir(),
            approval_policy: ApprovalPolicy::Confirm,
            h264_encoder_factory: None,
            h264_decoder_factory: None,
            h265_encoder_factory: None,
            h265_decoder_factory: None,
            lazy_decoder_factories: None,
            controller_prefer_h265: false,
            controller_prefer_444: false,
            allow_444: false,
            audio_source: None,
            audio_sink: None,
            audio_enabled: false,
            audio_allowed: Arc::new(AtomicBool::new(false)),
            punch_migration: false,
        });
        manager.preview_seed_ui(|state| {
            state.connected = true;
            state.capability = true;
            state.enabled = true;
        });
        manager
    }

    /// 经 `&dyn SessionBackend` 取的 id / 快照必须与 `SessionHandle` 固有方法一致；
    /// 不存在的会话上切焦点/中断只返回失败/无操作，不得 panic。
    #[test]
    fn session_handle_forwards_through_dyn_backend() {
        let mgr = manager();
        let handle = mgr.session_handle("s1");
        let backend: &dyn SessionBackend = &handle;
        assert_eq!(backend.id(), "s1");
        assert_eq!(backend.id(), handle.id());
        assert_eq!(backend.snapshot(), handle.snapshot());
        assert_eq!(backend.snapshot(), mgr.snapshot());
        assert!(!backend.focus_session("missing"));
        backend.abort_session("missing");
        assert_eq!(backend.share_dir(), handle.share_dir());
    }

    /// `UiStateSource` 进程内实现必须读的是同一份引擎快照。
    #[test]
    fn ui_state_source_forwards_to_manager_snapshot() {
        let mgr = manager();
        let source = ui_state_source(&mgr);
        assert_eq!(source.snapshot(), mgr.snapshot());
    }
}
