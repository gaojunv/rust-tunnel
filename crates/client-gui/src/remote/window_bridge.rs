//! 会话窗口子进程拆分（方案 B1 第 3 阶段落地）：主进程侧桥接 [`WindowHost`] 与会话窗口
//! 子进程入口 [`run_session_window`]。
//!
//! # 拆分后的进程分工
//!
//! - **主进程**（主窗口，Windows 默认 Glow）：照旧跑引擎/控制通道/`SessionViews`，但**不再**
//!   在进程内渲染会话窗口，也不持有 wgpu。它仍是所有控制器会话的帧生产者：按会话帧工厂给
//!   每条控制器会话发 [`ShmFrameSink`]，帧写进共享内存槽并通过 IPC 发 `FrameReady`；把
//!   `RemoteUiState` 快照按 100 ms 定频推给子进程；把子进程发来的输入/命令落到对应的
//!   `SessionHandle`。
//! - **会话窗口子进程**（同一 exe 的 `--session-window <port> --session-shm <name>` 模式）：
//!   独立 eframe + **wgpu**，复用同一套 `ui::session_window` 与 `RemoteView`——`SessionViews`
//!   的槽位句柄是 [`IpcBackend`]（`SessionBackend` 的 IPC 实现，命令走管道、快照读缓存），
//!   帧从共享内存槽取出来喂给本进程的 `GuiFrameSink`（与进程内路径同一套组装/补丁逻辑）。
//!   子进程根窗口隐藏，只显示 `session_window::show` 注册的延迟视口（一扇会话窗 + 标签条）。
//!
//! # 生命周期
//!
//! 主进程每帧 [`WindowHost::tick`]：有可显示的控制器会话（`SessionViews::displayed_window`
//! 非空）且子进程不在 → 建共享内存区 + 回环监听 + 拉起子进程（接受线程握手发 `Hello`）；
//! 子进程在 `eframe` 创建闭包里连上主进程、应答 `HelloAck`、映射共享内存、建好自己的窗口；
//! 无会话可显示 / 用户点 ✕ / 子进程异常退出 → 主进程杀掉并丢弃子进程（帧槽共享内存与
//! wgpu 占用的显存全部归还）。下次再显示会话时重新拉起。
//!
//! # 已知边界（首版拆分）
//!
//! - 零拷贝 GPU 直出只在进程内路径有效；拆分路径主进程是 Glow（无 wgpu present），解码器
//!   本来就输出紧包 NV12 → 子进程用 wgpu 的 NV12 着色器上屏（`nv12_renderer`）。
//! - 跨进程帧走「拷贝进槽 + 拷贝出槽」两次 memcpy（4K60 NV12 ≈ 740 MB/s × 2），后续可改
//!   共享内存零拷贝/GPU 共享纹理。

use std::io;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use rust_tunnel_common::protocol::RemoteMode;
use rust_tunnel_remote::screen::{DecodedPatch, ScreenPatch};
use rust_tunnel_remote::{
    CursorShape, DecodedFrame, DecodedNv12, DisplayInfo, FrameSink, InputEvent, QualityPreset,
    RemoteManager, RemoteUiState, SessionHandle,
};

use super::capture::GuiFrameSink;
use super::frame_bridge::{FrameKind, SlotHeader};
use super::frontend::{SessionBackend, UiStateSource};
use super::session_io::{
    FrameRingReader, FrameRingWriter, HostConn, IpcListener, ReceivedFrame, WindowConn,
};
use super::session_ipc::{
    accept_hello, accept_hello_ack, host_hello, window_hello_ack, DetachReason, HostToWindow,
    SessionCommand, WindowToHost, WireGeometry,
};
use super::sessions::SessionViews;

/// 是否启用「会话窗口子进程」拆分。主进程启动时按「Windows + Glow 渲染器」设定；环境变量
/// `RUST_TUNNEL_SESSION_WINDOW=inline` 可强制走旧的进程内会话窗口（排障回退）。
static SPLIT_ENABLED: AtomicBool = AtomicBool::new(false);

/// 设置拆分开关（`run_app` 启动时调用一次）。
pub fn set_split_enabled(on: bool) {
    SPLIT_ENABLED.store(on, Ordering::Relaxed);
}

/// 当前是否走会话窗口子进程拆分。
#[must_use]
pub fn split_enabled() -> bool {
    SPLIT_ENABLED.load(Ordering::Relaxed)
}

/// 推送状态快照的最小间隔（100 ms；状态里含统计读数，界面本来按秒级刷新）。
const STATE_PUSH_INTERVAL: Duration = Duration::from_millis(100);
/// 等待子进程连上来握手的总超时。
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);

// ════════════════════════════════════════════════════════════════════
//  主进程侧：桥接
// ════════════════════════════════════════════════════════════════════

/// 一条活跃子进程的目标：当前显示的会话 + 帧槽写端 + IPC 连接（帧线程用它写槽并发
/// `FrameReady`）。
#[derive(Clone)]
struct RingTarget {
    /// 帧槽写端。
    ring: Arc<FrameRingWriter>,
    /// IPC 连接（发 `FrameReady`）。
    conn: Arc<HostConn>,
    /// 当前显示的会话 ID：只有这个会话的帧才写槽（其余会话的帧直接丢弃——子进程只显示它）。
    session_id: String,
}

/// 帧通道与子进程之间的路由器：按会话 ID 过滤，只在当前显示的会话上写槽。
#[derive(Default)]
struct ShmSinkRouter {
    /// 当前目标（无子进程时为 `None`）。
    target: Mutex<Option<RingTarget>>,
}

impl ShmSinkRouter {
    /// 设置目标（子进程接入 / 切换显示的会话时更新 `session_id`）。
    fn set_target(&self, session_id: String, ring: Arc<FrameRingWriter>, conn: Arc<HostConn>) {
        *self.target.lock().unwrap_or_else(PoisonError::into_inner) = Some(RingTarget {
            ring,
            conn,
            session_id,
        });
    }

    /// 只改过滤会话（标签切换时）。
    fn retarget(&self, session_id: &str) {
        if let Some(target) = self
            .target
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            if target.session_id != session_id {
                target.session_id = session_id.to_owned();
            }
        }
    }

    /// 清空目标（子进程退出/分离）。
    fn clear(&self) {
        *self.target.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// 取某会话的写端快照；不是当前显示会话时返回 `None`（帧丢弃）。
    fn target_for(&self, session_id: &str) -> Option<RingTarget> {
        self.target
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .filter(|target| target.session_id == session_id)
            .cloned()
    }
}

/// 引擎 `FrameSink` 的拆分发端：把解码帧写进共享内存槽并通知子进程。
///
/// 在引擎线程调用；只做一次槽写入（拷贝）+ 一条小 IPC 消息，不阻塞。
struct ShmFrameSink {
    /// 路由器（目标由主线程的 [`WindowHost`] 维护）。
    router: Arc<ShmSinkRouter>,
    /// 本 sink 绑定的会话 ID。
    session_id: String,
}

impl ShmFrameSink {
    /// 写一槽并通知子进程。
    fn publish(&self, target: &RingTarget, header: &SlotHeader, plane0: &[u8], plane1: &[u8]) {
        match target.ring.publish_frame(header, plane0, plane1) {
            Ok(slot) => {
                if let Err(err) = target.conn.send(&HostToWindow::FrameReady {
                    slot,
                    seq: header.seq,
                }) {
                    tracing::debug!(error = %err, "发送 FrameReady 失败（子进程可能已退出）");
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "帧写入共享内存槽失败，丢弃该帧");
            }
        }
    }
}

impl FrameSink for ShmFrameSink {
    fn on_displays(&self, displays: Vec<DisplayInfo>) {
        if let Some(target) = self.router.target_for(&self.session_id) {
            let _ = target.conn.send(&HostToWindow::Displays(displays));
        }
    }

    fn on_frame(&self, frame: DecodedFrame) {
        let Some(target) = self.router.target_for(&self.session_id) else {
            return;
        };
        // 零拷贝占位帧只在进程内有 wgpu present 时出现；拆分路径（主进程 Glow）不会走到这里。
        if frame.is_surface_frame() {
            return;
        }
        if let Some(nv12) = frame.nv12.as_ref() {
            let Ok(header) = SlotHeader::nv12_full(
                frame.display,
                frame.width,
                frame.height,
                frame.seq,
                frame.capture_ts_us,
            ) else {
                return;
            };
            self.publish(&target, &header, &nv12.y, &nv12.uv);
        } else if !frame.rgba.is_empty() {
            let Ok(header) = SlotHeader::rgba_full(
                frame.display,
                frame.width,
                frame.height,
                frame.seq,
                frame.capture_ts_us,
            ) else {
                return;
            };
            self.publish(&target, &header, &frame.rgba, &[]);
        }
    }

    fn on_cursor(&self, shape: CursorShape) {
        // 远端光标形状：转发给子进程（子进程的 `GuiFrameSink::on_cursor` 写进本地 FrameState）。
        if let Some(target) = self.router.target_for(&self.session_id) {
            let _ = target.conn.send(&HostToWindow::Cursor(shape));
        }
    }

    fn on_clipboard(&self, text: String) {
        // 对端剪贴板文本：转发给子进程（子进程「粘贴到本机」与自动同步读本地 FrameState）。
        if let Some(target) = self.router.target_for(&self.session_id) {
            let _ = target.conn.send(&HostToWindow::Clipboard(text));
        }
    }

    fn on_closed(&self, reason: String) {
        // 会话结束由主进程经 `State`（session_end）同步；这里只记一笔便于对照日志。
        tracing::debug!(reason = %reason, "拆分会话帧通道收到 on_closed");
    }

    fn on_patch(&self, patch: DecodedPatch) {
        let Some(target) = self.router.target_for(&self.session_id) else {
            return;
        };
        for rect in &patch.rects {
            let Ok(header) = SlotHeader::nv12_patch(
                patch.display,
                patch.width,
                patch.height,
                (rect.x, rect.y, rect.width, rect.height),
                0,
                patch.capture_ts_us,
            ) else {
                continue;
            };
            // `ScreenPatch::nv12` 是紧包 Y‖UV（长度 = w*h*3/2）：拆成两段喂槽。
            let Some(y_len) = usize::try_from(rect.width)
                .ok()
                .and_then(|w| usize::try_from(rect.height).ok().map(|h| w * h))
                .filter(|len| rect.nv12.len() == len + len / 2)
            else {
                continue;
            };
            let (y, uv) = rect.nv12.split_at(y_len);
            self.publish(&target, &header, y, uv);
        }
    }
}

/// 一个活跃的会话窗口子进程。
struct ActiveChild {
    /// 子进程句柄（`Drop` 时杀掉）。
    child: Child,
    /// 与子进程的 IPC 连接。
    conn: Arc<HostConn>,
    /// 帧槽写端（共享内存 + 三缓冲）。
    ring: Arc<FrameRingWriter>,
    /// 子进程当前绑定的会话 ID（随标签切换更新）。
    session_id: String,
}

impl Drop for ActiveChild {
    fn drop(&mut self) {
        // 先杀进程（其 socket 句柄随之关闭 → 读线程退出），再关本端连接。
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 主进程侧的会话窗口桥：由 `GuiApp` 每帧调用 [`Self::tick`] 驱动，持有子进程生命周期。
pub struct WindowHost {
    /// 帧通道路由（帧工厂闭包与 `tick` 共用）。
    router: Arc<ShmSinkRouter>,
    /// 活跃子进程。
    active: Option<ActiveChild>,
    /// 正在等待接入的线程（accept + 发 Hello）。
    pending: Option<Receiver<Result<ActiveChild, String>>>,
    /// 共享内存区名字的进程内序号（同名冲突时换名重来）。
    counter: u32,
    /// 上次推送状态快照的时刻（节流）。
    last_push: Option<Instant>,
}

impl Default for WindowHost {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowHost {
    /// 新建（尚无子进程）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            router: Arc::new(ShmSinkRouter::default()),
            active: None,
            pending: None,
            counter: 0,
            last_push: None,
        }
    }

    /// 拆分模式下的帧通道工厂（交给 `SessionViews::install_external_factory`）：每个会话一个
    /// [`ShmFrameSink`]，帧是否写槽取决于当前路由目标。
    #[must_use]
    pub fn sink_factory(&self) -> Arc<dyn Fn(&str) -> Arc<dyn FrameSink> + Send + Sync> {
        let router = Arc::clone(&self.router);
        Arc::new(move |session_id: &str| {
            Arc::new(ShmFrameSink {
                router: Arc::clone(&router),
                session_id: session_id.to_owned(),
            }) as Arc<dyn FrameSink>
        })
    }

    /// 每帧推进：收消息、按需拉起/分离子进程、定频推状态。
    #[expect(
        clippy::too_many_lines,
        reason = "子进程生命周期（接入/收消息/关闭/退出/拉起/推状态）按时间顺序在一处才看得清"
    )]
    pub fn tick(
        &mut self,
        ctx: &egui::Context,
        sessions: &Arc<SessionViews>,
        state: &RemoteUiState,
        manager: &Arc<RemoteManager>,
    ) {
        // 1) 接入线程是否已有结果。
        if let Some(rx) = self.pending.as_ref() {
            match rx.try_recv() {
                Ok(Ok(child)) => {
                    tracing::info!(
                        session = %child.session_id,
                        "会话窗口子进程已接入（帧桥共享内存 + IPC）"
                    );
                    self.router.set_target(
                        child.session_id.clone(),
                        Arc::clone(&child.ring),
                        Arc::clone(&child.conn),
                    );
                    self.active = Some(child);
                    self.pending = None;
                    self.last_push = None;
                }
                Ok(Err(err)) => {
                    tracing::warn!(error = %err, "会话窗口子进程接入失败");
                    self.pending = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.pending = None,
            }
        }

        // 2) 处理子进程发来的消息；同时探测子进程是否已退出。
        let mut closed_by_user = false;
        let mut child_gone = false;
        if let Some(active) = self.active.as_mut() {
            match active.child.try_wait() {
                Ok(Some(status)) => {
                    tracing::info!(?status, "会话窗口子进程已退出");
                    child_gone = true;
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "探测会话窗口子进程状态失败");
                }
            }
            if !child_gone {
                loop {
                    match active.conn.try_recv() {
                        Ok(WindowToHost::HelloAck { protocol }) => {
                            let ack = WindowToHost::HelloAck { protocol };
                            if let Err(err) = accept_hello_ack(ack) {
                                tracing::warn!(error = %err, "会话窗口子进程握手应答非法");
                            }
                        }
                        Ok(WindowToHost::Input { session_id, event }) => {
                            dispatch_input(manager, &session_id, event);
                        }
                        Ok(WindowToHost::Command {
                            session_id,
                            command,
                        }) => {
                            dispatch_command(manager, &session_id, command);
                        }
                        Ok(WindowToHost::Closed) => {
                            closed_by_user = true;
                            break;
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            child_gone = true;
                            break;
                        }
                    }
                }
            }
        }
        if closed_by_user {
            // 会话窗点 ✕ = 隐藏窗口（会话继续）：与主窗口「隐藏窗口」同一入口，把各视图
            // `window_open` 置 false（下一帧 `displayed_window` 为空 → 分离子进程）。
            // 与主窗口「隐藏窗口」同一入口：所有控制器视图 window_open=false（下一帧
            // displayed_window 为空 → 分离子进程）。
            sessions.set_controller_windows_open(ctx, state, false);
        }
        if closed_by_user || child_gone {
            self.active = None;
            self.router.clear();
            self.last_push = None;
        }

        // 3) 有可显示的会话就确保子进程在跑；没有就分离。
        let wanted = sessions
            .displayed_window(state)
            .map(|(summary, _view, _handle)| (summary.session_id, summary.peer_name.clone()));
        match (wanted, self.active.is_some()) {
            (Some((session_id, peer_name)), false) => {
                if self.pending.is_none() {
                    self.spawn(&session_id, &peer_name);
                }
            }
            (Some((session_id, _)), true) => {
                if let Some(active) = self.active.as_mut() {
                    active.session_id.clone_from(&session_id);
                }
                self.router.retarget(&session_id);
            }
            (None, true) => {
                tracing::info!("会话窗口无显示会话，分离子进程");
                if let Some(active) = self.active.as_ref() {
                    let _ = active.conn.send(&HostToWindow::Detach {
                        reason: DetachReason::WindowHidden,
                    });
                }
                self.active = None;
                self.router.clear();
                self.last_push = None;
            }
            _ => {}
        }

        // 4) 定频推状态快照（含会话列表/读数/标签条数据）。
        if let Some(active) = self.active.as_ref() {
            let due = self
                .last_push
                .is_none_or(|at| at.elapsed() >= STATE_PUSH_INTERVAL);
            if due {
                if let Err(err) = active
                    .conn
                    .send(&HostToWindow::State(Box::new(state.clone())))
                {
                    tracing::debug!(error = %err, "推送会话窗口状态失败");
                }
                self.last_push = Some(Instant::now());
            }
        }
    }

    /// 拉起一个会话窗口子进程：建共享内存区 + 回环监听 + spawn 本 exe + 后台线程 accept/Hello。
    fn spawn(&mut self, session_id: &str, peer_name: &str) {
        self.counter = self.counter.wrapping_add(1);
        let shm_name = format!("Local\\RTWB-{}-{}", std::process::id(), self.counter);
        let ring = match FrameRingWriter::create(&shm_name) {
            Ok(ring) => Arc::new(ring),
            Err(err) => {
                tracing::warn!(error = %err, "创建会话窗口帧共享内存失败");
                return;
            }
        };
        let listener = match IpcListener::bind() {
            Ok(listener) => listener,
            Err(err) => {
                tracing::warn!(error = %err, "绑定会话窗口 IPC 回环端口失败");
                return;
            }
        };
        let port = listener.port();
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(err) => {
                tracing::warn!(error = %err, "取当前 exe 路径失败，无法拉起会话窗口子进程");
                return;
            }
        };
        let child = match Command::new(exe)
            .arg("--session-window")
            .arg(port.to_string())
            .arg("--session-shm")
            .arg(&shm_name)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                tracing::warn!(error = %err, "拉起会话窗口子进程失败");
                return;
            }
        };
        let title = format!("远程会话 · {peer_name}");
        let session_id = session_id.to_owned();
        let (tx, rx) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("session-window-accept".to_owned())
            .spawn(move || {
                let outcome = listener
                    .accept_timeout(ACCEPT_TIMEOUT)
                    .map_err(|err| format!("等待会话窗口子进程连接失败：{err}"))
                    .and_then(|conn| {
                        let conn = Arc::new(conn);
                        let hello = host_hello(
                            WireGeometry::from_layout(&ring.layout()),
                            &session_id,
                            &title,
                        );
                        conn.send(&hello)
                            .map_err(|err| format!("发送会话窗口 Hello 失败：{err}"))?;
                        Ok((conn, ring, session_id))
                    });
                let _ = tx.send(match outcome {
                    Ok((conn, ring, session_id)) => Ok(ActiveChild {
                        child,
                        conn,
                        ring,
                        session_id,
                    }),
                    Err(msg) => Err(msg),
                });
            });
        if let Err(err) = spawned {
            tracing::warn!(error = %err, "创建会话窗口接入线程失败");
            return;
        }
        self.pending = Some(rx);
    }
}

/// 把子进程发来的输入落到对应会话句柄。
fn dispatch_input(manager: &Arc<RemoteManager>, session_id: &str, event: InputEvent) {
    manager.session_handle(session_id).send_input(event);
}

/// 把子进程发来的命令落到对应会话句柄（与 `SessionBackend` 的命令一一对应）。
#[expect(
    clippy::too_many_lines,
    reason = "命令面与 SessionCommand 变体一一对应，拆开反而看不出覆盖全不全"
)]
fn dispatch_command(manager: &Arc<RemoteManager>, session_id: &str, command: SessionCommand) {
    let handle = manager.session_handle(session_id);
    match command {
        SessionCommand::Focus => SessionHandle::focus(&handle),
        SessionCommand::SelectDisplay(display) => SessionHandle::select_display(&handle, display),
        SessionCommand::SetQuality(preset) => SessionHandle::set_quality(&handle, preset),
        SessionCommand::SetFrameRate(fps) => SessionHandle::set_frame_rate(&handle, fps),
        SessionCommand::SendClipboard(text) => SessionHandle::send_clipboard(&handle, text),
        SessionCommand::RequestClipboard => SessionHandle::request_clipboard(&handle),
        SessionCommand::Ping => SessionHandle::ping(&handle),
        SessionCommand::ListRemoteDir(path) => SessionHandle::list_remote_dir(&handle, &path),
        SessionCommand::DownloadRemoteFile(path) => {
            SessionHandle::download_remote_file(&handle, &path);
        }
        SessionCommand::UploadLocalFile { local, remote } => {
            SessionHandle::upload_local_file(&handle, local, &remote);
        }
        SessionCommand::CancelTransfer(id) => SessionHandle::cancel_transfer(&handle, id),
        SessionCommand::LockScreen => SessionHandle::lock_screen(&handle),
        SessionCommand::SetAudioEnabled(enabled) => {
            SessionHandle::set_audio_enabled(&handle, enabled);
        }
        SessionCommand::SetAudioVolume(percent) => {
            SessionHandle::set_audio_volume(&handle, percent);
        }
        SessionCommand::TriggerMigration => SessionHandle::trigger_migration(&handle),
        SessionCommand::SetVideoPaused(paused) => {
            SessionHandle::set_video_paused(&handle, paused);
        }
        SessionCommand::Abort => SessionHandle::abort(&handle),
        SessionCommand::RequestConnect { target, mode } => {
            SessionHandle::request_connect(&handle, &target, mode);
        }
        SessionCommand::RequestReconnect { target, mode } => {
            SessionHandle::request_reconnect(&handle, &target, mode);
        }
        SessionCommand::FocusSession(target) => {
            manager.focus_session(&target);
        }
        SessionCommand::AbortSession(target) => manager.abort_session(&target),
    }
}

// ════════════════════════════════════════════════════════════════════
//  子进程侧：会话窗口宿主
// ════════════════════════════════════════════════════════════════════

/// 子进程入口：连接主进程 IPC、映射帧槽共享内存、起一个只有延迟视口的 eframe + wgpu 应用。
///
/// # Errors
/// 连接/握手/打开共享内存失败或 eframe 启动失败时返回错误（主进程会记录并回收）。
pub fn run_session_window(port: u16, shm_name: String) -> anyhow::Result<()> {
    // 子进程渲染器：默认 wgpu（透明顶栏走 DWM Acrylic / DComp 交换链，NV12 走 GPU 着色器，
    // 支持 CAS 锐化）；`RUST_TUNNEL_SESSION_RENDERER=glow` 换成 Glow——不加载 DX12/wgpu 驱动栈，
    // 整窗内存从 ~550 MB 私有提交降到 ~130 MB，代价是失去真亚克力（顶栏自绘极光底）、
    // CAS 锐化不可用、NV12 帧改走 CPU 转换 + 整帧 RGBA 纹理上传。
    let wgpu = std::env::var("RUST_TUNNEL_SESSION_RENDERER")
        .ok()
        .as_deref()
        != Some("glow");
    crate::backdrop::configure_for_renderer(wgpu);
    let viewport = egui::ViewportBuilder::default()
        .with_title("Rust Tunnel 会话")
        .with_visible(false)
        .with_inner_size([16.0, 16.0]);
    let options = eframe::NativeOptions {
        viewport,
        renderer: if wgpu {
            eframe::Renderer::Wgpu
        } else {
            eframe::Renderer::Glow
        },
        wgpu_options: egui_wgpu::WgpuConfiguration {
            desired_maximum_frame_latency: Some(1),
            wgpu_setup: crate::wgpu_setup(),
            ..Default::default()
        },
        ..Default::default()
    };
    eframe::run_native(
        "Rust Tunnel Session",
        options,
        Box::new(move |cc| {
            let app = SessionWindowApp::new(cc, port, shm_name).map_err(|err| {
                Box::new(io::Error::other(err)) as Box<dyn std::error::Error + Send + Sync>
            })?;
            Ok(Box::new(app))
        }),
    )
    .map_err(|err| anyhow::anyhow!("会话窗口子进程 eframe 启动失败：{err}"))
}

/// 子进程读到的状态快照缓存（IPC `State` 消息写入；窗口 UI 经 [`UiStateSource`] 读取）。
struct CachedState(Arc<Mutex<RemoteUiState>>);

impl UiStateSource for CachedState {
    fn snapshot(&self) -> RemoteUiState {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// 子进程侧的 [`SessionBackend`]：命令/输入经 IPC 发回主进程，快照读本地缓存。
struct IpcBackend {
    /// IPC 连接（写命令/输入）。
    conn: WindowConn,
    /// 主进程推来的最新全局状态（`snapshot()` 返回它）。
    state: Arc<Mutex<RemoteUiState>>,
    /// 本窗口绑定的主会话 ID。
    session_id: String,
}

impl IpcBackend {
    /// 发一条会话命令（失败只记日志：IPC 断开时主进程会很快分离本进程）。
    fn send_cmd(&self, command: SessionCommand) {
        if let Err(err) = self.conn.send(&WindowToHost::Command {
            session_id: self.session_id.clone(),
            command,
        }) {
            tracing::debug!(error = %err, "会话窗口命令发送失败");
        }
    }
}

impl SessionBackend for IpcBackend {
    fn id(&self) -> &str {
        &self.session_id
    }

    fn snapshot(&self) -> RemoteUiState {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn focus(&self) {
        self.send_cmd(SessionCommand::Focus);
    }

    fn set_video_paused(&self, paused: bool) {
        self.send_cmd(SessionCommand::SetVideoPaused(paused));
    }

    fn send_input(&self, event: InputEvent) {
        if let Err(err) = self.conn.send(&WindowToHost::Input {
            session_id: self.session_id.clone(),
            event,
        }) {
            tracing::debug!(error = %err, "会话窗口输入发送失败");
        }
    }

    fn select_display(&self, display: u32) {
        self.send_cmd(SessionCommand::SelectDisplay(display));
    }

    fn set_quality(&self, preset: QualityPreset) {
        self.send_cmd(SessionCommand::SetQuality(preset));
    }

    fn set_frame_rate(&self, fps: u8) {
        self.send_cmd(SessionCommand::SetFrameRate(fps));
    }

    fn send_clipboard(&self, text: String) {
        self.send_cmd(SessionCommand::SendClipboard(text));
    }

    fn request_clipboard(&self) {
        self.send_cmd(SessionCommand::RequestClipboard);
    }

    fn ping(&self) {
        self.send_cmd(SessionCommand::Ping);
    }

    fn list_remote_dir(&self, path: &str) {
        self.send_cmd(SessionCommand::ListRemoteDir(path.to_owned()));
    }

    fn download_remote_file(&self, path: &str) {
        self.send_cmd(SessionCommand::DownloadRemoteFile(path.to_owned()));
    }

    fn upload_local_file(&self, local: std::path::PathBuf, remote: &str) {
        self.send_cmd(SessionCommand::UploadLocalFile {
            local,
            remote: remote.to_owned(),
        });
    }

    fn cancel_transfer(&self, id: u64) {
        self.send_cmd(SessionCommand::CancelTransfer(id));
    }

    fn lock_screen(&self) {
        self.send_cmd(SessionCommand::LockScreen);
    }

    fn set_audio_enabled(&self, enabled: bool) {
        self.send_cmd(SessionCommand::SetAudioEnabled(enabled));
    }

    fn set_audio_volume(&self, percent: u32) {
        self.send_cmd(SessionCommand::SetAudioVolume(percent));
    }

    fn trigger_migration(&self) {
        self.send_cmd(SessionCommand::TriggerMigration);
    }

    fn abort(&self) {
        self.send_cmd(SessionCommand::Abort);
    }

    fn request_connect(&self, target_client: &str, mode: RemoteMode) {
        self.send_cmd(SessionCommand::RequestConnect {
            target: target_client.to_owned(),
            mode,
        });
    }

    fn request_reconnect(&self, target_client: &str, mode: RemoteMode) {
        self.send_cmd(SessionCommand::RequestReconnect {
            target: target_client.to_owned(),
            mode,
        });
    }

    fn share_dir(&self) -> Option<&Path> {
        // 子进程没有「本端共享目录」概念（上传目标目录由窗口里的 `state.remote_dir` 提供）。
        None
    }

    fn focus_session(&self, session_id: &str) -> bool {
        self.send_cmd(SessionCommand::FocusSession(session_id.to_owned()));
        true
    }

    fn abort_session(&self, session_id: &str) {
        self.send_cmd(SessionCommand::AbortSession(session_id.to_owned()));
    }
}

/// 会话窗口子进程的 eframe 应用：根窗口隐藏，只注册 `session_window::show` 那一扇延迟视口。
struct SessionWindowApp {
    /// IPC 前端（同时是槽位句柄与状态缓存持有者）。
    backend: Arc<IpcBackend>,
    /// 0..=1 倍状态来源（给 `session_window::show`）。
    source: Arc<dyn UiStateSource>,
    /// 本地会话容器（一个槽位，句柄是 [`IpcBackend`]）。
    sessions: Arc<SessionViews>,
    /// 本地视图（帧由共享内存喂进它的 `FrameState`，由 `GuiFrameSink` 组装）。
    view: Arc<Mutex<super::RemoteView>>,
    /// 帧接收端（共享内存槽消费者）。
    reader: FrameRingReader,
    /// 把收到的帧喂进本地视图的帧通道（与进程内路径同一套 `GuiFrameSink` 逻辑）。
    sink: GuiFrameSink,
    /// 是否曾经显示过（用于区分「用户刚关窗」与「首帧还没画」）。
    shown_once: bool,
    /// 已请求退出（避免重复发 Close）。
    exiting: bool,
}

impl SessionWindowApp {
    /// 连接主进程、握手、映射共享内存并装配窗口状态。
    ///
    /// # Errors
    /// 连接/握手/打开共享内存失败时返回错误文本（eframe 创建闭包转成 `Box<dyn Error>`）。
    fn new(cc: &eframe::CreationContext<'_>, port: u16, shm_name: String) -> Result<Self, String> {
        let conn = WindowConn::connect_waking(port, cc.egui_ctx.clone())
            .map_err(|err| format!("连接主进程 IPC 失败：{err}"))?;
        conn.send(&window_hello_ack())
            .map_err(|err| format!("发送 HelloAck 失败：{err}"))?;
        // 等 Hello（主进程的接受线程在 accept 后立刻发；10 s 足够覆盖慢启动）。
        let hello = conn
            .recv_timeout(ACCEPT_TIMEOUT)
            .map_err(|err| format!("等待主进程 Hello 失败：{err:?}"))?;
        let info = accept_hello(hello).map_err(|err| format!("Hello 校验失败：{err}"))?;
        let reader = FrameRingReader::open(&shm_name, info.geometry)
            .map_err(|err| format!("打开帧共享内存失败：{err}"))?;

        let prefs = crate::prefs::load();
        crate::fonts::setup_fonts(&cc.egui_ctx);
        crate::apply_theme(&cc.egui_ctx, prefs.theme, prefs.accent_source);
        let target_format = cc
            .wgpu_render_state
            .as_ref()
            .map(|state| state.target_format);
        let sessions = Arc::new(SessionViews::new(prefs, target_format));
        let state = Arc::new(Mutex::new(RemoteUiState::default()));
        let backend = Arc::new(IpcBackend {
            conn,
            state: Arc::clone(&state),
            session_id: info.session_id.clone(),
        });
        let view = sessions.install_remote_slot(
            &info.session_id,
            Arc::clone(&backend) as Arc<dyn SessionBackend>,
            "",
        );
        let (shared, wakeup) = {
            let guard = view.lock().unwrap_or_else(PoisonError::into_inner);
            (guard.shared_frames(), guard.window_visible_flag())
        };
        let sink = GuiFrameSink {
            shared,
            ctx: cc.egui_ctx.clone(),
            viewport: crate::ui::session_window::window_viewport_id(),
            wakeup,
        };
        let source: Arc<dyn UiStateSource> = Arc::new(CachedState(Arc::clone(&state)));
        Ok(Self {
            backend,
            source,
            sessions,
            view,
            reader,
            sink,
            shown_once: false,
            exiting: false,
        })
    }

    /// 把一帧共享内存数据喂进本地帧通道（复用 `GuiFrameSink` 的整帧/补丁/显示器逻辑）。
    fn apply_frame(&self, frame: ReceivedFrame) {
        use rust_tunnel_remote::FrameSink as _;
        let header = &frame.header;
        match header.kind {
            FrameKind::Nv12Full => {
                self.sink.on_frame(DecodedFrame {
                    display: header.display,
                    width: header.width,
                    height: header.height,
                    seq: header.seq,
                    rgba: Vec::new(),
                    nv12: Some(DecodedNv12 {
                        y: frame.plane0,
                        uv: frame.plane1,
                    }),
                    capture_ts_us: header.capture_ts_us,
                    surface_id: 0,
                });
            }
            FrameKind::Rgba8Full => {
                self.sink.on_frame(DecodedFrame {
                    display: header.display,
                    width: header.width,
                    height: header.height,
                    seq: header.seq,
                    rgba: frame.plane0,
                    nv12: None,
                    capture_ts_us: header.capture_ts_us,
                    surface_id: 0,
                });
            }
            FrameKind::Nv12Patch => {
                // 槽里是矩形的紧包 Y‖UV；`DecodedPatch` 的 `ScreenPatch.nv12` 是同一布局，
                // 拼回一整块交给它。
                let mut nv12 = frame.plane0;
                nv12.extend_from_slice(&frame.plane1);
                self.sink.on_patch(DecodedPatch {
                    display: header.display,
                    width: header.width,
                    height: header.height,
                    rects: vec![ScreenPatch {
                        x: header.rect_x,
                        y: header.rect_y,
                        width: header.rect_width,
                        height: header.rect_height,
                        nv12,
                    }],
                    capture_ts_us: header.capture_ts_us,
                });
            }
        }
    }

    /// 请求退出并把事件循环收尾（幂等）。
    fn request_exit(&mut self, ctx: &egui::Context) {
        if !self.exiting {
            self.exiting = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

impl eframe::App for SessionWindowApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // ① 收主进程消息。
        loop {
            match self.backend.conn.try_recv() {
                Ok(HostToWindow::State(state)) => {
                    *self
                        .backend
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = *state;
                }
                Ok(HostToWindow::Displays(displays)) => {
                    // 与进程内帧通道同一条路：借 `GuiFrameSink` 把显示器列表写进本地 FrameState。
                    self.sink.on_displays(displays);
                }
                Ok(HostToWindow::Cursor(shape)) => {
                    // 远端光标形状：写进本地 FrameState.cursor_shape（输入捕获时读它切指针）。
                    self.sink.on_cursor(shape);
                }
                Ok(HostToWindow::Clipboard(text)) => {
                    // 对端剪贴板文本：写进本地 FrameState.clipboard_in（窗口的粘贴/自动同步读它）。
                    self.sink.on_clipboard(text);
                }
                Ok(HostToWindow::FrameReady { .. }) => {}
                Ok(HostToWindow::Hello { .. }) => {}
                Ok(HostToWindow::Detach { .. }) => {
                    self.request_exit(ctx);
                    return;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    // 主进程退出/断开：跟着收尾。
                    self.request_exit(ctx);
                    return;
                }
            }
        }

        // ② 取共享内存里最新的帧（没有新帧就跳过）。
        match self.reader.take_newest() {
            Ok(Some(frame)) => self.apply_frame(frame),
            Ok(None) => {}
            Err(err) => tracing::warn!(error = %err, "会话窗口收到非法帧，丢弃"),
        }

        // ③ 用最新状态收敛本地视图；用户点 ✕ 关窗（`window_open` 变 false）则通知主进程并退出。
        let state = self.source.snapshot();
        let mut hidden_by_user = false;
        {
            let mut view = self.view.lock().unwrap_or_else(PoisonError::into_inner);
            view.reconcile(self.backend.as_ref(), &state);
            if view.window_open {
                self.shown_once = true;
            } else if self.shown_once {
                hidden_by_user = true;
            }
        }
        if hidden_by_user {
            let _ = self.backend.conn.send(&WindowToHost::Closed);
            self.request_exit(ctx);
            return;
        }

        // ④ 复用与进程内完全相同的会话窗口 UI（延迟视口：一扇原生窗口 + 标签条）。
        crate::ui::session_window::show(ctx, &self.sessions, &self.source);
    }
}
