//! 会话编排：受理/确认/建立数据面、控制器与被控端会话任务、超时守卫与会话收尾。

use super::RemoteManager;
use super::control::rejection;
use super::io::pump_session_stats;
use super::state::{
    ActiveHandle, ActiveSessionInfo, PendingGrant, PendingRequest, ReleaseCaptureOnDrop,
    SessionRole, SessionState, COMMAND_CAPACITY, now_ms,
};
use crate::approval::{ApprovalPolicy, PendingApproval};
use crate::auth::PendingSession;
use crate::controlled::{
    run_controlled_inner, ControlledConfig, CAPTURE_WATCHDOG, UNCHANGED_RESEND_INTERVAL,
};
use crate::controller::{run_controller_inner, ControllerCommand, ControllerConfig};
use crate::error::{RemoteError, RemoteResult};
use crate::migrate::{MigrateRuntime, MigrateTiming};
use crate::screen::{InputSink, ScreenSource};
use crate::session::{plan_controller_handshake, SessionEnd};
use crate::stats::SessionStatsReporter;
use crate::transport::{EstablishRequest, EstablishedStream, Role, TransportPath};
use rust_tunnel_common::protocol::{ControlMessage, RemoteMode, RemoteParams};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

impl RemoteManager {
    /// 一键中断当前会话（UI 中断按钮，**不分角色**）。若正有接入请求待确认，也一并拒绝。
    pub fn abort_active(&self) {
        // 待确认的接入请求随之中止：不该在用户已关闭/中断后还留着弹窗等点击。
        self.reject_pending_request("被控端中止了接入");
        // 注意：先取 id 到块外，别在 `if let` 的 scrutinee 里持锁（临时 MutexGuard 会活到
        // 块尾，之后再次 `lock_inner()` 会死锁——std::sync::Mutex 不可重入）。
        let sid = {
            let inner = self.lock_inner();
            inner.active.as_ref().map(|a| a.session_id.clone())
        };
        if let Some(sid) = sid {
            // 被控端：控制器还没拨进来时挂起记录仍在表里，一并撤掉，不必等下一个 TTL 窗口。
            self.lock_inner().pending.remove(&sid);
            self.send(ControlMessage::RemoteSessionEnd {
                session_id: sid,
                reason: "用户中断".to_owned(),
            });
        }
        // 清 active / pending_grant / early_accept / cmd_tx：统一走收尾路径（见 `conclude_session`）。
        self.conclude_session(None, None);
    }

    /// 关闭「允许被远程控制」时的清理：拒绝待确认请求，并中断**本机作为被控端**的会话。
    ///
    /// 与 [`Self::abort_active`] 的关键区别是**分角色**：开关语义是「**允许被**远程控制」，
    /// 关掉它不该掐断一条「本机正在控制别人」（[`SessionRole::Controller`]）的出站会话，也不该
    /// 动它的 `pending_grant`（那会让一条正在协商的控制器会话莫名失败）。
    pub(super) fn abort_controlled_session(&self) {
        // 待确认的接入请求一律拒绝（既有行为）：用户已关开关，不该再留着弹窗等点击。
        self.reject_pending_request("被控端中止了接入");
        let sid = {
            let inner = self.lock_inner();
            inner
                .active
                .as_ref()
                .filter(|a| a.role == SessionRole::Controlled)
                .map(|a| a.session_id.clone())
        };
        let Some(sid) = sid else {
            return;
        };
        self.lock_inner().pending.remove(&sid);
        self.send(ControlMessage::RemoteSessionEnd {
            session_id: sid.clone(),
            reason: "用户关闭被控开关".to_owned(),
        });
        self.conclude_session(Some(&sid), None);
    }

    /// 批准当前待确认的接入请求；`remember` 为真时把该对端加入信任列表（此后免弹窗）。
    ///
    /// 由 UI 线程调用，**不在 Tokio 运行时内**，故派生会话任务走构造时捕获的运行时句柄。
    pub fn approve_pending(&self, remember: bool) {
        let Some(req) = self.lock_inner().pending_request.take() else {
            return;
        };
        if remember {
            self.trust_peer(req.from_name.clone());
        }
        self.update_ui(|s| s.pending_approval = None);
        // 理论上平台实现在 `handle_incoming` 里已校验过；若中途被卸下，只能拒绝。
        let Some((screen, input)) = self.platform_arc() else {
            self.send(ControlMessage::RemoteSessionResponse {
                session_id: req.session_id,
                accepted: false,
                reason: Some("被控端缺少屏幕/输入实现".to_owned()),
            });
            return;
        };
        self.accept_incoming(req, screen, input);
    }

    /// 拒绝当前待确认的接入请求；`reason` 为空时用「用户拒绝」。
    pub fn reject_pending(&self, reason: Option<String>) {
        let reason = reason.unwrap_or_else(|| "用户拒绝".to_owned());
        self.reject_pending_request(&reason);
    }

    /// 建立数据面：对取消敏感 + 整体超时兜底（见 [`ESTABLISH_TIMEOUT`]）。
    ///
    /// **取消是主要退出路径**：用户点「中断」时 `cancel` 立即生效，不必等超时。超时只是最后
    /// 一道保险，避免 DNS 慢 / 连接挂住 / 信令卡住时 UI 永久停在「连接中」、会话任务与
    /// `pending_grant`/`active` 一起泄漏。无论走哪条退出路径，错误都由调用方的
    /// `finish_session` 收尾（清 `active`、清 `cmd_tx`），不留悬挂状态。
    async fn establish_guarded(
        &self,
        request: EstablishRequest,
        role: Role,
        cancel: &CancellationToken,
    ) -> RemoteResult<EstablishedStream> {
        let deadline = self.lock_inner().establish_timeout;
        let attempt = self.cfg.establisher.establish(request, role);
        tokio::select! {
            // 取消分支放前面：用户中断必须立刻生效，不能被超时拖住。
            () = cancel.cancelled() => Err(RemoteError::Cancelled),
            result = tokio::time::timeout(deadline, attempt) => match result {
                Ok(r) => r,
                Err(_) => Err(RemoteError::Signaling("建立数据面超时".to_owned())),
            },
        }
    }

    /// 记录当前会话句柄。
    pub(super) fn set_active(&self, handle: ActiveHandle) {
        self.lock_inner().active = Some(handle);
    }

    /// 取出并清空当前会话句柄。
    pub(super) fn take_active(&self) -> Option<ActiveHandle> {
        self.lock_inner().active.take()
    }

    /// 当前是否有会话。
    fn has_active(&self) -> bool {
        self.lock_inner().active.is_some()
    }

    /// 把某会话标为 `Active`（若仍是当前会话），并记下数据面实际走的路径。
    ///
    /// 这是「数据面已建立」的唯一判定点：内部句柄的 `established` 与 UI 快照的
    /// [`SessionState::Active`] 一并置位。
    ///
    /// 路径与 `Active` 同一次写入、同一个 `session_id` 守卫：`establish` 可能跑满
    /// `establish_timeout`，期间会话完全可能已经被换掉（中断后自动重连就会），此时若无守卫地写
    /// `transport`，会把**上一条**会话的路径留在 UI 上。两者绑在一起，「路径只在有会话时存在」
    /// 就成了结构性的，而不是靠各处记得清零。
    fn mark_active(&self, session_id: &str, path: TransportPath) {
        {
            let mut inner = self.lock_inner();
            if let Some(active) = inner.active.as_mut() {
                if active.session_id == session_id {
                    active.established = true;
                }
            }
        }
        self.update_ui(|s| {
            if let Some(active) = s.active.as_mut() {
                if active.session_id == session_id {
                    active.state = SessionState::Active;
                    s.transport = Some(path);
                }
            }
        });
    }

    /// 会话收尾：仅当仍是当前会话时清理并通知对端。
    pub(super) fn finish_session(&self, session_id: &str, result: RemoteResult<SessionEnd>) {
        let is_current = self
            .lock_inner()
            .active
            .as_ref()
            .is_some_and(|a| a.session_id == session_id);
        if !is_current {
            return;
        }
        self.take_active();
        self.lock_cmd().take();
        // 清掉残留输入：上一场没来得及发出的按键/移动不能带到下一场对端。
        self.input.clear();
        // `Err` 一律视为「连接是断的/失败的」（`deliberate: false`），这是断线自动重连的唯一判据；
        // `Ok(SessionEnd)` 的 `deliberate` 由会话循环按结束原因给出。
        let (reason, failed, deliberate) = match result {
            Ok(end) => (end.reason, false, end.deliberate),
            Err(err) => (err.to_string(), true, false),
        };
        self.send(ControlMessage::RemoteSessionEnd {
            session_id: session_id.to_owned(),
            reason: reason.clone(),
        });
        let sid = session_id.to_owned();
        let end = SessionEnd {
            reason: reason.clone(),
            deliberate,
        };
        self.update_ui(move |s| {
            s.active = None;
            // 会话结束：会话级读数随即失效，清掉免得 UI 显示上一次会话的残留。
            s.clear_session_readings();
            s.session_end = Some((sid, end));
            if failed {
                s.last_error = Some(reason);
            }
        });
    }

    /// 会话收尾的**唯一**清理路径：中断匹配的会话、清掉与之绑定的 `pending_grant` /
    /// `early_accept` / `cmd_tx`，把 `active` 置空，并按需记录错误。返回是否清掉了 `active`。
    ///
    /// `session_id`：`Some(sid)` 只作用于该会话；`None` 作用于**当前任意**会话（开关关闭、空
    /// `session_id` 拒绝等不针对具体 id 的场景）。
    ///
    /// # 为什么要收敛到一处
    ///
    /// `active` 一旦残留而没有定时器兜底（例如某条早退分支清了 `pending_grant` 却直接 `return`），
    /// UI 就会永久停在 `Negotiating`/`Connecting`——用户看到的是「卡住」。让所有结束分支都走这里，
    /// 就不可能出现「清了授权却漏了 active」的组合。
    pub(super) fn conclude_session(&self, session_id: Option<&str>, error: Option<String>) -> bool {
        let matched = {
            let mut inner = self.lock_inner();
            // 只清与目标会话绑定的授权/乱序暂存；`None` 表示清掉任意当前会话的授权。
            let grant_matches = match session_id {
                Some(sid) => inner
                    .pending_grant
                    .as_ref()
                    .is_some_and(|g| g.session_id == sid),
                None => inner.pending_grant.is_some(),
            };
            if grant_matches {
                inner.pending_grant = None;
            }
            let early_matches = match session_id {
                Some(sid) => inner.early_accept.as_deref() == Some(sid),
                None => inner.early_accept.is_some(),
            };
            if early_matches {
                inner.early_accept = None;
            }
            match session_id {
                Some(sid) => inner.active.as_ref().is_some_and(|a| a.session_id == sid),
                None => inner.active.is_some(),
            }
        };
        if !matched {
            return false;
        }
        if let Some(active) = self.take_active() {
            active.cancel.cancel();
        }
        self.lock_cmd().take();
        // 清掉残留输入：上一场没来得及发出的按键/移动不能带到下一场对端。
        self.input.clear();
        self.update_ui(move |s| {
            s.active = None;
            // 会话已收尾：会话级读数失效，清掉免得 UI 显示残留。
            s.clear_session_readings();
            if let Some(err) = error {
                s.last_error = Some(err);
            }
        });
        true
    }

    /// 处理**未签发会话**的拒绝（`RemoteSessionResponse{accepted:false}` 且 `session_id` 为空）。
    ///
    /// 服务端在会话签发之前就会拒绝（目标离线 / 未开启被控，见
    /// `crates/server/src/control_plane/remote.rs::deny_connect`），此时响应里没有 id 可对号。
    ///
    /// 为什么不能直接用 [`Self::conclude_session(None, _)`]：它的 `None` 语义是「当前任意会话」，
    /// 会连**已建立**的会话一起中断。而本机完全可能在同一时刻已经跑着一条会话（例如用户正被
    /// 远程控制着，又去点了一个离线对端），那条空 `session_id` 的拒绝与它毫无关系，却会把它掐断、
    /// 并把「对端离线」写成它的失败原因——用户看到的是「好好的会话被人点没了」。
    ///
    /// 因此这里只清**在途协商的占位**：`pending_grant` / `early_accept` 存在，或 `active` 尚未建立
    /// （`Negotiating`/`Connecting` 占位）。已建立（`Active`）的会话原样保留，只记错误。
    ///
    /// 返回是否清掉了当前会话。
    pub(super) fn deny_unissued_request(&self, error: String) -> bool {
        let placeholder = {
            let inner = self.lock_inner();
            inner.pending_grant.is_some()
                || inner.early_accept.is_some()
                || inner.active.as_ref().is_some_and(|a| !a.established)
        };
        if !placeholder {
            // 没有待决协商可清（本机若已有会话，那是**已建立**的一条）：只报错，不动会话。
            self.update_ui(move |s| s.last_error = Some(error));
            return false;
        }
        self.conclude_session(None, Some(error))
    }

    /// 受理一次控制器会话（`RemoteConnectGrant`）。
    ///
    /// 这里**不建立数据面**：先记录授权、置 `Negotiating`，等被控端回 `accepted:true`
    /// （见 [`Self::begin_controller_session`]）后才 `establish`。若被控端确认先于授权到达
    /// （乱序），立刻建立。
    pub(super) fn start_controller(
        &self,
        session_id: &str,
        token: String,
        target_client: String,
        target_platform: &str,
        params: RemoteParams,
    ) {
        // 本请求的乱序暂存要先摘出来再放回：`abort_active` 走的 `conclude_session(None, _)` 语义是
        // 「清掉任意当前会话的暂存」，会连**本次**的 `early_accept` 一起抹掉——而被控端确认先于
        // 授权到达时，那条标记正是这次会话要用的，抹掉后 `already_accepted` 判定失败，会话退化成
        // 空等 `approval_wait_timeout`。放回前按 id 校验，不把上一条会话的残留带进来。
        let early_for_me = {
            let inner = self.lock_inner();
            inner
                .early_accept
                .as_ref()
                .filter(|sid| sid.as_str() == session_id)
                .cloned()
        };
        // 新请求取代旧会话（沿用既有语义）。
        self.abort_active();
        if let Some(sid) = early_for_me {
            self.lock_inner().early_accept = Some(sid);
        }

        let mut filled = params;
        if filled.rendezvous_host.is_empty() {
            filled.rendezvous_host.clone_from(&self.cfg.server_host);
        }
        let mode = self
            .lock_inner()
            .last_requested_mode
            .unwrap_or(RemoteMode::Control);
        let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CAPACITY);
        *self.lock_cmd() = Some(cmd_tx);
        let cancel = CancellationToken::new();
        self.set_active(ActiveHandle {
            session_id: session_id.to_owned(),
            role: SessionRole::Controller,
            cancel: cancel.clone(),
            established: false,
        });
        // `RemoteConnectGrant` 按客户端名寻址：回查可远程列表把展示名补上。
        let peer_name = {
            let ui = self.ui_tx.borrow();
            ui.peers
                .iter()
                .find(|p| p.client_name == target_client)
                .map_or_else(|| target_client.clone(), |p| p.display_name.clone())
        };
        debug!(target_platform = %target_platform, peer = %peer_name, "受理控制器会话，等待对端确认");
        let info = ActiveSessionInfo {
            session_id: session_id.to_owned(),
            role: SessionRole::Controller,
            peer_name,
            // 控制器侧已知对端的平台（来自授权消息/目标选择）。
            peer_platform: target_platform.to_owned(),
            mode,
            state: SessionState::Negotiating,
            started_at_ms: now_ms(),
        };
        self.update_ui(move |s| {
            s.active = Some(info);
            s.last_error = None;
            // 新会话开始：清掉上一次会话的结束信息与遗留读数（路径由 establish 成功后写入）。
            s.session_end = None;
            s.clear_session_readings();
        });

        let grant = PendingGrant {
            session_id: session_id.to_owned(),
            token,
            target_client,
            target_platform: target_platform.to_owned(),
            params: filled,
            mode,
            cancel,
            cmd_rx,
        };
        let already_accepted = {
            let mut inner = self.lock_inner();
            inner.pending_grant = Some(grant);
            let early = inner.early_accept.take();
            early.as_deref() == Some(session_id)
        };
        if already_accepted {
            self.begin_controller_session();
        } else {
            self.arm_wait_timeout(session_id);
        }
    }

    /// 被控端确认后真正启动控制器会话：`Negotiating` → `Connecting`，派生 `controller_task`。
    pub(super) fn begin_controller_session(&self) {
        let Some(grant) = self.lock_inner().pending_grant.take() else {
            return;
        };
        let Some(me) = self.self_weak.upgrade() else {
            warn!("管理器已释放，忽略连接确认");
            return;
        };
        debug!(target_platform = %grant.target_platform, "对端已确认，开始建立数据面");
        // 状态推进：`Negotiating` → `Connecting`；`mark_active` 会在 `establish` 返回后升到 `Active`。
        self.update_ui(|s| {
            if let Some(active) = s.active.as_mut() {
                if active.session_id == grant.session_id {
                    active.state = SessionState::Connecting;
                }
            }
        });
        let sid = grant.session_id.clone();
        let cancel = grant.cancel.clone();
        let task = async move {
            let result = me
                .controller_task(
                    sid.clone(),
                    grant.token,
                    grant.target_client,
                    grant.params,
                    grant.mode,
                    grant.cmd_rx,
                    cancel,
                )
                .await;
            me.finish_session(&sid, result);
        };
        self.spawn_detached(task);
    }

    /// 控制器会话任务体。
    #[expect(
        clippy::too_many_arguments,
        reason = "会话任务需要完整上下文；再包一层结构体反而增加无谓样板"
    )]
    async fn controller_task(
        self: &Arc<Self>,
        session_id: String,
        token: String,
        target_client: String,
        params: RemoteParams,
        mode: RemoteMode,
        cmd_rx: mpsc::Receiver<ControllerCommand>,
        cancel: CancellationToken,
    ) -> RemoteResult<SessionEnd> {
        let local_name = self.local_name();
        let handshake = plan_controller_handshake(&session_id, &token, &local_name)?;
        // 迁移运行时需要这些；`request` 会把它们 move 走。
        let migrate_params = params.clone();
        let migrate_peer = target_client.clone();
        let request = EstablishRequest {
            session_id: session_id.clone(),
            local_name: local_name.clone(),
            peer_name: target_client,
            params,
            prefer_direct: true,
            early: handshake.hello_frame.clone(),
            // 打洞会话标识由一次性 token 派生：两端各自算出同一个值，signal_server 的明文会合流量里
            // 看不到它（见 `crate::punch`）。`token` 就在手边。
            punch_cookie: crate::punch::conn_id_from_token(&token).to_be_bytes(),
        };
        let established = self
            .establish_guarded(request, Role::Controller, &cancel)
            .await?;
        // 记录实际路径（打洞 / 直连 / 中继），供 UI 展示。迁移运行时也按它决定是否构造。
        let path = established.path;
        self.mark_active(&session_id, path);
        // 可靠层指标句柄（仅打洞路径）：会话循环每秒与上一份快照求差，上报重传/乱序增量。
        let reliable = established.reliable;
        let duplex = established.stream;
        // 会话内迁移：只有中继会话才值得尝试。控制器侧 token **预置好**（迁移 `conn_id` 由它
        // 派生）；统计上报端与会话循环共用同一个句柄。
        let stats = self.build_stats_reporter(cancel.clone());
        let migration = self.build_migration_runtime(
            Role::Controller,
            &session_id,
            path,
            migrate_params,
            migrate_peer,
            stats.clone(),
            cancel.clone(),
        );
        if let Some(rt) = migration.as_ref() {
            rt.set_token(&token);
        }
        // 落地目录可能还不存在（首次使用）；建不出来就让下载直接失败，别让它到 99% 才炸。
        if let Err(err) = tokio::fs::create_dir_all(&self.cfg.download_dir).await {
            warn!(error = %err, dir = %self.cfg.download_dir.display(), "创建下载目录失败");
        }
        let config = ControllerConfig {
            session_id,
            // token 同时用于 KDF 认证，必须与被控端 `RemoteSessionIncoming` 收到的那个一致。
            token,
            local_name,
            mode,
            stats,
            h264_decoder_factory: self.cfg.h264_decoder_factory.clone(),
            h265_decoder_factory: self.cfg.h265_decoder_factory.clone(),
            prefer_h265: self.prefer_h265.load(Ordering::Relaxed),
            audio: self.cfg.audio_sink.clone(),
            audio_enabled: self.audio_enabled_pref.load(Ordering::Relaxed),
            reliable,
        };
        // 控制器不提供文件服务（`service: None`），只负责发起与落地。
        let transfer = self.build_transfer_hub(None, self.cfg.download_dir.clone(), cancel.clone());
        // 输入走独立的缓冲（合并移动、抬起不丢）；`cmd_rx` 仍承载其它命令。管理器与会话循环
        // 共享同一个 `Arc`，`send_input` 直接 `push` + 唤醒，不再经过容量 256 的 `try_send`。
        let input = Arc::clone(&self.input);
        run_controller_inner(
            duplex,
            config,
            handshake,
            cmd_rx,
            input,
            transfer,
            self.frame_sink_arc(),
            cancel,
            migration,
        )
        .await
    }

    /// 造一个统计上报句柄，并把事件泵进 UI 状态。
    ///
    /// 与 [`Self::build_transfer_hub`] 同一套路：会话循环通过通道上报，泵任务（持弱指针，管理器
    /// 释放即退出）把事件写进 [`RemoteUiState`]。`cancel` 随会话结束触发，泵随之退出，不留悬挂任务。
    fn build_stats_reporter(self: &Arc<Self>, cancel: CancellationToken) -> SessionStatsReporter {
        let (tx, rx) = mpsc::unbounded_channel();
        if let Some(me) = self.self_weak.upgrade() {
            tokio::spawn(async move {
                pump_session_stats(me, rx, cancel).await;
            });
        }
        SessionStatsReporter::new(tx)
    }

    /// 按数据面建立结果构造会话内迁移运行时。
    ///
    /// 只有三个条件同时成立才构造（否则返回 `None`，会话循环的迁移路径零开销）：
    /// ① 实际路径是**中继**（打洞/直连没有可迁移的目标）；② 用户开关打开；
    /// ③ 本端建立器声明支持迁移（`always_use_relay`/对称 NAT 下不白付预算）。
    #[expect(
        clippy::too_many_arguments,
        reason = "这些参数一一对应会话上下文（角色/会话/token/参数/统计/取消），打包无收益"
    )]
    fn build_migration_runtime(
        &self,
        role: Role,
        session_id: &str,
        path: TransportPath,
        params: RemoteParams,
        peer_name: String,
        stats: SessionStatsReporter,
        cancel: CancellationToken,
    ) -> Option<Arc<MigrateRuntime>> {
        if path != TransportPath::Relay
            || !self.punch_migration.load(Ordering::Relaxed)
            || params.always_use_relay
            || !self.cfg.establisher.migration_supported()
        {
            return None;
        }
        Some(Arc::new(MigrateRuntime {
            role,
            establisher: Arc::clone(&self.cfg.establisher),
            params,
            session_id: session_id.to_owned(),
            local_name: self.local_name(),
            peer_name,
            // 控制器在构造后立刻 `set_token`；被控端的 token 只有 `authorize` 之后才有，
            // 由 `run_controlled_inner` 填写。
            token: std::sync::OnceLock::new(),
            initial_path: path,
            stats,
            cancel,
            timing: MigrateTiming::default(),
        }))
    }

    /// 处理 `RemoteSessionIncoming`（被控端）。
    ///
    /// 确认门控：`Auto` 或已信任对端直接接受；`Confirm` 且未信任则**不回响应、不登记 token、
    /// 不派生任务**，只挂起等用户（见 [`Self::approve_pending`] / [`Self::reject_pending`]），
    /// 并在 [`APPROVAL_TIMEOUT`] 后自动拒绝。
    pub(super) fn handle_incoming(
        &self,
        session_id: String,
        token: String,
        from_name: String,
        mode: RemoteMode,
    ) {
        if !self.ui_tx.borrow().enabled {
            self.send(rejection(session_id, "被控端未开启远程控制"));
            return;
        }
        if self.lock_inner().read_only && mode != RemoteMode::ViewOnly {
            self.send(rejection(
                session_id,
                "被控端处于只读模式（登录窗口），只接受「仅观看」",
            ));
            return;
        }
        let Some((screen, input)) = self.platform_arc() else {
            self.send(rejection(session_id, "被控端缺少屏幕/输入实现"));
            return;
        };
        // 同一时刻只允许一个待确认请求，避免弹窗叠罗汉与「批准了哪一条」的歧义。
        if self.lock_inner().pending_request.is_some() {
            self.send(rejection(session_id, "被控端有待确认的接入请求"));
            return;
        }
        if self.has_active() {
            self.send(rejection(session_id, "被控端已有进行中的会话"));
            return;
        }

        let (policy, trusted) = {
            let ui = self.ui_tx.borrow();
            (
                ui.approval_policy,
                ui.trusted_peers.iter().any(|n| n == &from_name),
            )
        };
        let req = PendingRequest {
            session_id: session_id.clone(),
            token,
            from_name,
            mode,
        };
        if policy == ApprovalPolicy::Auto || trusted {
            self.accept_incoming(req, screen, input);
            return;
        }

        // `Confirm` + 未信任：挂起等用户拍板。
        let timeout = self.lock_inner().approval_timeout;
        let deadline_ms =
            now_ms().saturating_add(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX));
        let pending_ui = PendingApproval {
            session_id: session_id.clone(),
            from_name: req.from_name.clone(),
            mode,
            deadline_ms,
        };
        self.lock_inner().pending_request = Some(req);
        self.update_ui(move |s| s.pending_approval = Some(pending_ui));
        self.arm_approval_timeout(&session_id);
    }

    /// 真正接受一次接入请求：登记一次性 token → 回 `accepted:true` → 置 active → 派生被控任务。
    fn accept_incoming(
        &self,
        req: PendingRequest,
        screen: Arc<dyn ScreenSource>,
        input: Arc<dyn InputSink>,
    ) {
        // **在 `req.token` 被 move 进 `PendingSession` 之前**算出打洞会话标识，作为参数传给
        // `controlled_task`（`PendingSession::new` 会 move 掉 `req.token`，顺序不能反）。
        let punch_cookie = crate::punch::conn_id_from_token(&req.token).to_be_bytes();
        // 登记一次性 token（握手时消费），再回 accepted。
        self.lock_inner().pending.insert(PendingSession::new(
            req.session_id.clone(),
            req.token,
            req.from_name.clone(),
            req.mode,
        ));
        self.send(ControlMessage::RemoteSessionResponse {
            session_id: req.session_id.clone(),
            accepted: true,
            reason: None,
        });
        let cancel = CancellationToken::new();
        self.set_active(ActiveHandle {
            session_id: req.session_id.clone(),
            role: SessionRole::Controlled,
            cancel: cancel.clone(),
            established: false,
        });
        let info = ActiveSessionInfo {
            session_id: req.session_id.clone(),
            role: SessionRole::Controlled,
            peer_name: req.from_name,
            // 被控端拿不到对端平台：`RemoteSessionIncoming` 只带 `from_name`。
            peer_platform: String::new(),
            mode: req.mode,
            state: SessionState::Connecting,
            started_at_ms: now_ms(),
        };
        self.update_ui(move |s| {
            s.active = Some(info);
            // 新会话开始：清掉上一次会话的结束信息与遗留读数（路径由 establish 成功后写入）。
            s.session_end = None;
            s.clear_session_readings();
        });

        let Some(me) = self.self_weak.upgrade() else {
            return;
        };
        let sid = req.session_id;
        let mode = req.mode;
        let release = ReleaseCaptureOnDrop(Arc::clone(&screen));
        let task = async move {
            let _release = release;
            let result = me
                .controlled_task(sid.clone(), mode, punch_cookie, screen, input, cancel)
                .await;
            me.finish_session(&sid, result);
        };
        self.spawn_detached(task);
    }

    /// 被控端会话任务体。
    #[expect(
        clippy::too_many_lines,
        reason = "握手 + 建立 + 会话循环 + 收尾是一段不可分割的控制流，拆开会丢掉时序全貌"
    )]
    async fn controlled_task(
        self: &Arc<Self>,
        session_id: String,
        mode: RemoteMode,
        punch_cookie: [u8; 8],
        screen: Arc<dyn ScreenSource>,
        input: Arc<dyn InputSink>,
        cancel: CancellationToken,
    ) -> RemoteResult<SessionEnd> {
        let pending = Arc::clone(&self.lock_inner().pending);
        // 迁移运行时需要一份 params；`request` 会把它 move 走。
        let params = self.current_params()?;
        let request = EstablishRequest {
            session_id: session_id.clone(),
            local_name: self.local_name(),
            peer_name: String::new(),
            params: params.clone(),
            prefer_direct: true,
            early: Vec::new(),
            // 与被控端 token 同源的打洞会话标识（在 `accept_incoming` 里、token 被 move 前算出）。
            punch_cookie,
        };
        let established = self
            .establish_guarded(request, Role::Controlled, &cancel)
            .await?;
        // 记录实际路径（打洞 / 直连 / 中继），供 UI 展示。
        let path = established.path;
        info!(?path, "被控端数据面已建立");
        // 诊断：每秒打印可靠层自己的状态（**debug**；默认 info 下静默）。与
        // `controlled.rs` 的 `QoS 调整` 日志（应用层心跳 RTT）对照，可区分
        // 「网络传输层慢」与「应用层排队/单帧过大」。
        let reliable_logger = established.reliable.as_ref().map(|metrics| {
            let metrics = Arc::clone(metrics);
            let cancel = cancel.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(1));
                tick.tick().await;
                let mut prev = metrics.snapshot();
                loop {
                    tokio::select! {
                        () = cancel.cancelled() => break,
                        _ = tick.tick() => {
                            let now = metrics.snapshot();
                            debug!(
                                srtt_ms = now.srtt_us / 1000,
                                rto_ms = now.rto_us / 1000,
                                cwnd_kb = now.cwnd_bytes / 1024,
                                inflight_kb = now.inflight_bytes / 1024,
                                peer_window = now.peer_window_segments,
                                rto_timeouts = now.rto_timeouts.saturating_sub(prev.rto_timeouts),
                                fast_retransmits =
                                    now.fast_retransmits.saturating_sub(prev.fast_retransmits),
                                out_of_order =
                                    now.out_of_order_segments.saturating_sub(prev.out_of_order_segments),
                                duplicate = now.duplicate_segments.saturating_sub(prev.duplicate_segments),
                                "可靠层状态"
                            );
                            prev = now;
                        }
                    }
                }
            })
        });
        self.mark_active(&session_id, path);
        let duplex = established.stream;
        // 会话内迁移：只有中继会话才值得尝试。被控端的 token 只有 `authorize` 之后才有，
        // 由 `run_controlled_inner` 填入运行时；统计上报端与会话循环共用同一个句柄。
        let stats = self.build_stats_reporter(cancel.clone());
        let migration = self.build_migration_runtime(
            Role::Controlled,
            &session_id,
            path,
            params,
            String::new(),
            stats.clone(),
            cancel.clone(),
        );
        let config = ControlledConfig {
            session_id,
            local_name: self.local_name(),
            mode,
            pending,
            encode: self.cfg.encode,
            native_resolution: self.native_resolution.load(Ordering::Relaxed),
            capture_watchdog: CAPTURE_WATCHDOG,
            unchanged_resend: UNCHANGED_RESEND_INTERVAL,
            stats,
            h264_encoder_factory: self.cfg.h264_encoder_factory.clone(),
            h265_encoder_factory: self.cfg.h265_encoder_factory.clone(),
            prefer_h265: self.prefer_h265.load(Ordering::Relaxed),
            prefer_444: self.prefer_444.load(Ordering::Relaxed),
            lock_on_disconnect: Arc::clone(&self.auto_lock_on_disconnect),
            audio: self.cfg.audio_source.clone(),
            audio_allowed: Arc::clone(&self.cfg.audio_allowed),
        };
        let clipboard = self
            .clipboard
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // 被控端只**应答**文件请求：共享目录未配置时传 `None`，一切请求都会被拒。
        //
        // 「仅观看」模式同样不给文件服务——这是权限边界，不只是 UI 偏好：否则控制器能在只读
        // 会话里下载被控端的文件（或写入）。真正的强制点在这里（被控端拒绝），控制器的 UI
        // 隐藏只是顺带的。
        let service = self
            .share
            .as_ref()
            .filter(|_| mode != RemoteMode::ViewOnly)
            .map(|s| Arc::clone(&s.service));
        let local_root = self
            .share
            .as_ref()
            .map_or_else(|| self.cfg.download_dir.clone(), |s| s.path.clone());
        let transfer = self.build_transfer_hub(service, local_root, cancel.clone());
        let result = run_controlled_inner(
            duplex, config, screen, input, clipboard, transfer, cancel, migration,
        )
        .await;
        if let Some(handle) = reliable_logger {
            handle.abort();
        }
        result
    }

    /// 取平台实现（若已安装）。
    fn platform_arc(&self) -> Option<(Arc<dyn ScreenSource>, Arc<dyn InputSink>)> {
        self.read_platform()
            .as_ref()
            .map(|p| (Arc::clone(&p.screen), Arc::clone(&p.input)))
    }

    /// 派生一个后台任务；优先用构造时捕获的运行时句柄（同步方法可能不在运行时内调用）。
    fn spawn_detached<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Some(rt) = self.rt.clone() {
            rt.spawn(fut);
        } else {
            warn!("无 Tokio 运行时句柄，无法派生远程会话任务");
        }
    }

    /// 取出并拒绝当前待确认的接入请求（无则返回 `false`）。**不登记 token**。
    fn reject_pending_request(&self, reason: &str) -> bool {
        let Some(req) = self.lock_inner().pending_request.take() else {
            return false;
        };
        self.update_ui(|s| s.pending_approval = None);
        self.send(ControlMessage::RemoteSessionResponse {
            session_id: req.session_id,
            accepted: false,
            reason: Some(reason.to_owned()),
        });
        true
    }

    /// 武装被控端确认超时：到点若**仍是同一条**请求，自动拒绝。
    fn arm_approval_timeout(&self, session_id: &str) {
        let Some(rt) = self.rt.clone() else {
            debug!("无 Tokio 运行时句柄，跳过确认超时计时");
            return;
        };
        let timeout = self.lock_inner().approval_timeout;
        let Some(me) = self.self_weak.upgrade() else {
            return;
        };
        let sid = session_id.to_owned();
        rt.spawn(async move {
            tokio::time::sleep(timeout).await;
            me.on_approval_timeout(&sid);
        });
    }

    /// 确认超时到点：仅当同一条请求仍在挂起时拒绝。
    fn on_approval_timeout(&self, session_id: &str) {
        let mut inner = self.lock_inner();
        let is_pending = inner
            .pending_request
            .as_ref()
            .is_some_and(|r| r.session_id == session_id);
        if !is_pending {
            return;
        }
        inner.pending_request = None;
        drop(inner);
        self.update_ui(|s| s.pending_approval = None);
        self.send(ControlMessage::RemoteSessionResponse {
            session_id: session_id.to_owned(),
            accepted: false,
            reason: Some("等待确认超时".to_owned()),
        });
    }

    /// 武装控制器等待确认超时：到点若授权仍未获确认，清理并报错。
    fn arm_wait_timeout(&self, session_id: &str) {
        let Some(rt) = self.rt.clone() else {
            debug!("无 Tokio 运行时句柄，跳过确认等待计时");
            return;
        };
        let timeout = self.lock_inner().approval_wait_timeout;
        let Some(me) = self.self_weak.upgrade() else {
            return;
        };
        let sid = session_id.to_owned();
        rt.spawn(async move {
            tokio::time::sleep(timeout).await;
            me.on_wait_timeout(&sid);
        });
    }

    /// 控制器等待确认超时：清掉授权与 active，记错误。
    fn on_wait_timeout(&self, session_id: &str) {
        let is_pending = self
            .lock_inner()
            .pending_grant
            .as_ref()
            .is_some_and(|g| g.session_id == session_id);
        if !is_pending {
            return;
        }
        // 授权与 active 的 `session_id` 恒等（`start_controller` 一起写入），故按「当前会话」
        // 清理（`None`）即可，避免只清掉授权却把 active 落在 `Negotiating`。
        self.conclude_session(None, Some("等待对端确认超时".to_owned()));
    }
}
