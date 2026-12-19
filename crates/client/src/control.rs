use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time;
use tracing::{debug, error, info, warn};

use crate::log_buffer::LogBuffer;
use crate::logs::{spawn_log_forwarder, ClientLogLayer};
use crate::status::ClientStatus;
use crate::{proxy, spawn::SpawnManager, ClientConfig};
use rust_tunnel_common::{
    connect_tls_insecure, init_logging_with_layer, protocol::MappingSummary, ClientLogEntry,
    ClientUpdateBridge, ControlMessage, MeshServiceDef, RemoteBridge, TunnelError, TunnelResult,
};

/// 控制通道心跳间隔：30s，兼顾 NAT 保活与服务端超时检测。
const HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
/// 隧道内命令默认等待超时：2 分钟，覆盖常规文件与 shell 执行。
const DEFAULT_AGENT_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(2);

/// 控制通道活性超时：连续这么久没有任何**入站**消息就判定链路已静默失效。
///
/// 服务端对每条 `Ping`（[`HEARTBEAT_INTERVAL`]，30s 一次）都会回 `Pong`，正常通道
/// 的入站间隔不会超过 30s；取 3 倍是为了容忍一次网络抖动/短暂拥塞。
///
/// 为什么必须有它：写任务一旦写失败就退出、心跳随之停摆，而读循环仍永远等在
/// `read_from_stream` 上——控制通道再也不会断，客户端就成了「僵尸在线」，既不
/// 会重连，服务端也看不出异常（Web 仍显示在线，发来的消息全进死通道）。
const LIVENESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// 单条控制消息写入（含 TLS flush）的超时。
///
/// 取 90s 而不是更短：控制通道同时承载反向代理隧道数据，单条 `Data` 最大 1MB，
/// 慢上行（家宽、4G）下一条消息写几秒是正常的。这里要抓的是「链路已经黑洞化、
/// 永远写不完」，不是「这次有点慢」——误杀会在慢链路上反复断线重连。
const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// 建立控制通道连接（DNS 解析 + TCP 三次握手 + TLS 握手）的总超时。
///
/// 不加超时时 `TcpStream::connect` 会跟着系统 SYN 重试拖到一两分钟（移动网络切网、
/// 后台休眠后旧路由不可达时很常见），重连循环整轮被卡住，用户看到的是「断线后十几秒
/// 都连不回去」。给一个上限让这次尝试尽快失败，交给上层按退避重试。
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// Stores the global log layer so it can be reused across reconnections.
/// On reconnect the inner sender is hot-swapped via [`ClientLogLayer::set_sender`].
static LOG_LAYER: std::sync::OnceLock<ClientLogLayer> = std::sync::OnceLock::new();

/// 返回进程级共享的日志捕获 layer（首次调用时创建）。
///
/// 调用方（CLI bin / GUI）应尽早把它注册进全局 subscriber
/// （[`init_logging_with_layer`]），`run_client_inner` 内部复用同一实例做
/// sender 热替换。若各调各的 `ClientLogLayer::new()`，先初始化的那个才会被
/// 注册，另一个永远收不到事件：日志不上报，且其 sender 挂在 static 上永不
/// 释放会让每次重连泄漏一个日志转发任务。
#[must_use]
pub fn shared_log_layer() -> ClientLogLayer {
    LOG_LAYER.get_or_init(ClientLogLayer::new).clone()
}

/// Type alias for the control message sender
pub type ControlSender = mpsc::Sender<ControlMessage>;

/// 等待本地拨号期间允许缓冲的最大字节数（超出即判定目标不可达并快速失败，
/// 避免黑洞目标 + 服务端持续推 Data 时客户端内存无界增长）。
const MAX_PENDING_BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// State of a local connection being established
enum LocalConnectionState {
    /// Waiting for local connection to be established; incoming data is buffered
    Pending(Vec<Vec<u8>>),
    /// Active connection with a writer to the local service
    Active(Arc<Mutex<Box<dyn AsyncWrite + Unpin + Send>>>),
}

/// Information about a local connection (pending or active)
struct ActiveLocalConnection {
    state: LocalConnectionState,
    /// Pending 状态下已缓冲的字节数（配合 `MAX_PENDING_BUFFER_BYTES` 限流）。
    pending_bytes: usize,
}

/// 多任务共享的客户端状态：连接表、取消句柄与 spawn 管理器等
#[derive(Clone)]
pub struct ClientState {
    /// 归一化后的客户端配置
    pub config: ClientConfig,
    /// 控制通道消息发送端（发往服务端的 `ControlMessage`）。
    pub control_sender: ControlSender,
    active_connections: Arc<Mutex<HashMap<u64, ActiveLocalConnection>>>,
    /// 每条隧道连接的 reader 任务句柄：控制通道断开或收到 Close 时统一 abort，
    /// 避免旧任务吊着本地 socket/sender 成为孤儿（长连接 + 频繁重连时持续累积）。
    conn_tasks: Arc<Mutex<HashMap<u64, tokio::task::AbortHandle>>>,
    /// 进行中的 agent exec 取消句柄：request_id → cancel 信号发送端。
    exec_cancels: Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>,
    /// 长生命周期 agent 进程的 spawn 管理器（AgentSpawn* 消息）。
    spawn_manager: SpawnManager,
    /// LLM 回环代理的 request_id → 响应接收端（AgentLlmProxy* 消息）。
    llm_proxy_pending: crate::llm_proxy::PendingMap,
    /// LLM 回环代理的 session_id → kill 信号发送端（AgentLlmProxyStop 触发，
    /// 释放回环监听端口）。重 spawn 时旧句柄先 send 再替换，自愈泄漏。
    llm_proxy_kills: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<()>>>>,
    /// 可选的状态广播通道（托盘/GUI 订阅）。
    status_tx: Option<Arc<tokio::sync::watch::Sender<ClientStatus>>>,
    /// 可选的本地环形日志缓冲（与 `ClientLogLayer` 双写）。
    log_buffer: Option<Arc<LogBuffer>>,
    /// 共享的可变状态（RTT/映射摘要/错误等），经 `watch` 广播。
    status_inner: Arc<Mutex<ClientStatus>>,
}

impl ClientState {
    pub(crate) fn new(config: ClientConfig, control_sender: ControlSender) -> Self {
        let server = config.server.clone();
        let client_name = config.name.clone().unwrap_or_default();
        let version = env!("CARGO_PKG_VERSION").to_string();
        let initial = ClientStatus::new(server, client_name, version);
        Self {
            status_inner: Arc::new(Mutex::new(initial)),
            status_tx: None,
            log_buffer: None,
            config,
            control_sender,
            active_connections: Arc::new(Mutex::new(HashMap::new())),
            conn_tasks: Arc::new(Mutex::new(HashMap::new())),
            exec_cancels: Arc::new(Mutex::new(HashMap::new())),
            spawn_manager: SpawnManager::new(),
            llm_proxy_pending: crate::llm_proxy::new_pending_map(),
            llm_proxy_kills: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 注入状态广播通道（托盘/GUI 订阅）。
    #[must_use]
    pub fn with_status_channel(
        mut self,
        tx: Arc<tokio::sync::watch::Sender<ClientStatus>>,
    ) -> Self {
        self.status_tx = Some(tx);
        self
    }

    /// 注入本地环形日志缓冲。
    #[must_use]
    pub fn with_log_buffer(mut self, buffer: Arc<LogBuffer>) -> Self {
        self.log_buffer = Some(buffer);
        self
    }

    /// 快照当前状态。
    #[must_use]
    pub fn snapshot(&self) -> ClientStatus {
        // Try to read without blocking async context; fallback to default if contended
        self.status_inner.try_lock().map_or_default(|g| g.clone())
    }

    /// 更新 RTT 并广播。
    pub fn set_rtt(&self, rtt_ms: f64) {
        if let Ok(mut guard) = self.status_inner.try_lock() {
            guard.rtt_ms = Some(rtt_ms);
            let snap = guard.clone();
            drop(guard);
            if let Some(tx) = &self.status_tx {
                let _ = tx.send(snap);
            }
        }
    }

    /// 更新映射摘要并广播。
    pub fn set_mapping_summary(&self, summary: MappingSummary) {
        if let Ok(mut guard) = self.status_inner.try_lock() {
            guard.mapping_summary = Some(summary);
            let snap = guard.clone();
            drop(guard);
            if let Some(tx) = &self.status_tx {
                let _ = tx.send(snap);
            }
        }
    }

    /// 更新最近错误并广播。
    pub fn set_last_error(&self, err: Option<String>) {
        if let Ok(mut guard) = self.status_inner.try_lock() {
            guard.last_error = err;
            let snap = guard.clone();
            drop(guard);
            if let Some(tx) = &self.status_tx {
                let _ = tx.send(snap);
            }
        }
    }

    /// 标记已连接并广播。
    pub fn set_connected(&self, connected: bool) {
        if let Ok(mut guard) = self.status_inner.try_lock() {
            guard.connected = connected;
            if connected {
                if guard.connected_at.is_none() {
                    guard.connected_at = Some(std::time::SystemTime::now());
                }
            } else {
                // 断开即清空随连接而生的瞬态，避免离线时展示过期的
                // 在线时长/RTT/映射摘要/隧道计数。
                guard.connected_at = None;
                guard.rtt_ms = None;
                guard.mapping_summary = None;
                guard.active_tunnels = 0;
                guard.pending_tunnels = 0;
            }
            let snap = guard.clone();
            drop(guard);
            if let Some(tx) = &self.status_tx {
                let _ = tx.send(snap);
            }
        }
    }

    /// 从连接表重算 active/pending 计数并广播（连接增删后调用）。
    async fn refresh_tunnel_stats(&self) {
        let (mut active, mut pending) = (0usize, 0usize);
        {
            let conns = self.active_connections.lock().await;
            for conn in conns.values() {
                match conn.state {
                    LocalConnectionState::Active(_) => active += 1,
                    LocalConnectionState::Pending(_) => pending += 1,
                }
            }
        }
        if let Ok(mut guard) = self.status_inner.try_lock() {
            guard.active_tunnels = active;
            guard.pending_tunnels = pending;
            let snap = guard.clone();
            drop(guard);
            if let Some(tx) = &self.status_tx {
                let _ = tx.send(snap);
            }
        }
    }

    /// 记录一条最近隧道（最新在前，cap 20），供 GUI 状态页展示。
    fn note_recent_tunnel(&self, connection_id: u64, target_addr: &str) {
        if let Ok(mut guard) = self.status_inner.try_lock() {
            guard.recent_tunnels.insert(
                0,
                (
                    connection_id,
                    target_addr.to_string(),
                    std::time::SystemTime::now(),
                ),
            );
            guard.recent_tunnels.truncate(20);
        }
    }

    /// 登记一条隧道连接的 reader 任务句柄（供断开清理/Close 中止）。
    /// 任务若在登记前已结束（快速失败路径）则直接跳过，避免积累陈旧句柄。
    pub async fn register_conn_task(
        &self,
        connection_id: u64,
        handle: tokio::task::JoinHandle<()>,
    ) {
        if handle.is_finished() {
            return;
        }
        self.conn_tasks
            .lock()
            .await
            .insert(connection_id, handle.abort_handle());
    }

    /// 控制通道断开后的确定性清理：abort 全部隧道 reader 任务并清空连接表，
    /// 不再依赖 channel drop 的间接时序回收旧任务。
    pub async fn shutdown_connections(&self) {
        let mut tasks = self.conn_tasks.lock().await;
        for (_, handle) in tasks.drain() {
            handle.abort();
        }
        drop(tasks);
        self.active_connections.lock().await.clear();
    }

    /// 注册一条待建立的本地连接（数据先缓冲，待拨号成功后刷出）。
    pub async fn add_pending_connection(&self, connection_id: u64) {
        {
            let mut conns = self.active_connections.lock().await;
            conns.insert(
                connection_id,
                ActiveLocalConnection {
                    state: LocalConnectionState::Pending(Vec::new()),
                    pending_bytes: 0,
                },
            );
        }
        self.refresh_tunnel_stats().await;
    }

    /// Transition a pending connection to active, flushing any buffered data.
    /// Returns false if the connection was removed (e.g., Close received while connecting).
    pub async fn activate_connection(
        &self,
        connection_id: u64,
        stream: Box<dyn AsyncWrite + Unpin + Send>,
    ) -> bool {
        let activated = {
            let mut conns = self.active_connections.lock().await;
            if let Some(conn) = conns.get_mut(&connection_id) {
                match std::mem::replace(
                    &mut conn.state,
                    LocalConnectionState::Active(Arc::new(Mutex::new(stream))),
                ) {
                    LocalConnectionState::Pending(buffered) => {
                        if !buffered.is_empty() {
                            if let LocalConnectionState::Active(writer) = &conn.state {
                                let mut writer = writer.lock().await;
                                for data in buffered {
                                    let _ = writer.write_all(&data).await;
                                }
                                let _ = writer.flush().await;
                            }
                        }
                        true
                    }
                    LocalConnectionState::Active(_) => {
                        debug!(
                            "Connection {} already active, ignoring duplicate activation",
                            connection_id
                        );
                        false
                    }
                }
            } else {
                debug!(
                    "Connection {} not found during activation (may have been closed)",
                    connection_id
                );
                false
            }
        };
        if activated {
            self.refresh_tunnel_stats().await;
        }
        activated
    }

    /// 移除一条连接（无论 pending 还是 active），并中止其 reader 任务：
    /// 收到 Close 时立即停掉本地读循环，不再等本地 socket 自行关闭。
    pub async fn remove_connection(&self, connection_id: u64) {
        {
            let mut conns = self.active_connections.lock().await;
            conns.remove(&connection_id);
        }
        // abort 对已完成/自身任务是安全的（下一个 yield 点才生效，调用方随即返回）。
        if let Some(handle) = self.conn_tasks.lock().await.remove(&connection_id) {
            handle.abort();
        }
        self.refresh_tunnel_stats().await;
    }

    /// 向指定连接投递数据；pending 时缓冲（受 `MAX_PENDING_BUFFER_BYTES` 限制），
    /// active 时写入本地服务。
    ///
    /// 写入本地服务时不持有连接表锁（writer 为 Arc 克隆，锁内只取句柄），
    /// 避免一个慢消费者阻塞所有连接的数据投递与 Close 处理（队头阻塞）。
    ///
    /// # Errors
    ///
    /// 当底层 `write_all`/`flush` 发生 `I/O` 错误时返回 `Err`。
    pub async fn deliver_data(&self, connection_id: u64, data: Vec<u8>) -> TunnelResult<()> {
        enum Delivery {
            Write(Arc<Mutex<Box<dyn AsyncWrite + Unpin + Send>>>, Vec<u8>),
            Buffered,
            PendingOverflow,
            Missing,
        }
        let action = {
            let mut conns = self.active_connections.lock().await;
            match conns.get_mut(&connection_id) {
                Some(conn) => match &mut conn.state {
                    LocalConnectionState::Pending(buffer) => {
                        conn.pending_bytes += data.len();
                        if conn.pending_bytes > MAX_PENDING_BUFFER_BYTES {
                            conns.remove(&connection_id);
                            Delivery::PendingOverflow
                        } else {
                            buffer.push(data);
                            Delivery::Buffered
                        }
                    }
                    LocalConnectionState::Active(writer) => Delivery::Write(writer.clone(), data),
                },
                None => Delivery::Missing,
            }
        };
        match action {
            Delivery::Write(writer, data) => {
                let mut writer = writer.lock().await;
                writer.write_all(&data).await?;
                writer.flush().await?;
                Ok(())
            }
            Delivery::PendingOverflow => {
                warn!(
                    "Connection {} pending buffer exceeded {} bytes while connecting; failing open",
                    connection_id, MAX_PENDING_BUFFER_BYTES
                );
                // 中止仍在进行的拨号任务，并快速失败服务端等待的 open 结果
                // （若成功结果已抢先送达，服务端 open_result.take 语义会忽略本条）。
                if let Some(handle) = self.conn_tasks.lock().await.remove(&connection_id) {
                    handle.abort();
                }
                let _ = self
                    .control_sender
                    .send(ControlMessage::TunnelOpenResult {
                        connection_id,
                        success: false,
                        error: Some("pending buffer overflow while connecting".into()),
                    })
                    .await;
                self.refresh_tunnel_stats().await;
                Ok(())
            }
            Delivery::Missing => {
                debug!("No active local connection found for id {}", connection_id);
                Ok(())
            }
            Delivery::Buffered => Ok(()),
        }
    }

    /// 关闭指定连接并从表中移除。
    pub async fn close_connection(&self, connection_id: u64) {
        self.remove_connection(connection_id).await;
    }

    /// 注册一次 exec 的取消句柄；`handle_exec_request` 结束后由调用方注销。
    pub async fn register_exec_cancel(&self, request_id: &str, tx: oneshot::Sender<()>) {
        self.exec_cancels
            .lock()
            .await
            .insert(request_id.to_string(), tx);
    }

    /// 收到 `AgentExecCancel`：触发对应 exec 取消。返回 false 表示无此执行
    /// （命令已结束/超时），调用方静默忽略。
    pub async fn cancel_exec(&self, request_id: &str) -> bool {
        let removed = self.exec_cancels.lock().await.remove(request_id);
        if let Some(tx) = removed {
            let _ = tx.send(());
            true
        } else {
            false
        }
    }

    /// 注销一个 exec 的取消句柄（执行正常结束后）。
    pub async fn deregister_exec_cancel(&self, request_id: &str) {
        self.exec_cancels.lock().await.remove(request_id);
    }
}

/// Start the heartbeat task that sends periodic ping to keep connection alive
async fn start_heartbeat(sender: ControlSender) {
    let mut interval = time::interval(HEARTBEAT_INTERVAL);
    let mut seq = 0u32;
    loop {
        // Skip first tick - send ping immediately on connection
        if seq > 0 {
            interval.tick().await;
        }
        let timestamp_micros = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_micros()),
        )
        .unwrap_or(u64::MAX);
        seq = seq.wrapping_add(1);
        if let Err(e) = sender
            .send(ControlMessage::Ping {
                seq,
                timestamp_micros,
            })
            .await
        {
            warn!("Failed to send ping: {}", e);
            break;
        }
        debug!("Sent heartbeat ping seq={}", seq);
    }
}

/// 处理控制通道消息分发（心跳、隧道、agent 等）；EOF 时正常结束，Disconnect 时返回错误。
///
/// `write_dead` 是写任务的死亡信号（`None` = 单测路径，永不触发）；一旦写侧中断，
/// 读循环必须主动退出，否则会永远等在一个再也不会到来的读事件上。
///
/// # Errors
///
/// 当收到 `Disconnect`、底层 `read_from_stream` 出错、写任务已死亡，或
/// [`LIVENESS_TIMEOUT`] 内没有任何入站消息时返回 `Err`。
async fn process_control_messages<R: AsyncRead + Unpin>(
    reader: &mut R,
    state: ClientState,
    remote_bridge: Option<std::sync::Arc<dyn RemoteBridge>>,
    update_bridge: Option<std::sync::Arc<dyn ClientUpdateBridge>>,
    write_dead: Option<watch::Receiver<bool>>,
) -> TunnelResult<()> {
    process_control_messages_with(
        reader,
        state,
        remote_bridge,
        update_bridge,
        write_dead,
        LIVENESS_TIMEOUT,
    )
    .await
}

/// [`process_control_messages`] 的可注入活性超时版本（单测用它验证真超时路径）。
#[allow(
    clippy::too_many_lines,
    reason = "对控制通道全部消息变体的扁平派发，共享状态与分支多，拆分无益"
)]
async fn process_control_messages_with<R: AsyncRead + Unpin>(
    reader: &mut R,
    state: ClientState,
    remote_bridge: Option<std::sync::Arc<dyn RemoteBridge>>,
    update_bridge: Option<std::sync::Arc<dyn ClientUpdateBridge>>,
    mut write_dead: Option<watch::Receiver<bool>>,
    liveness: std::time::Duration,
) -> TunnelResult<()> {
    loop {
        let read = tokio::time::timeout(liveness, ControlMessage::read_from_stream(reader));
        let read_result = tokio::select! {
            () = wait_write_dead(&mut write_dead) => {
                return Err(TunnelError::ControlChannel(
                    "控制通道写入已中断，主动结束读循环以触发重连".into(),
                ));
            }
            result = read => result,
        };
        match read_result {
            Err(_elapsed) => {
                return Err(TunnelError::ControlChannel(format!(
                    "控制通道 {} 秒没有任何入站消息，判定链路已静默失效",
                    liveness.as_secs()
                )));
            }
            Ok(Ok(Some(msg))) => {
                match msg {
                    ControlMessage::Pong {
                        seq,
                        ping_timestamp_micros,
                        pong_timestamp_micros,
                    } => {
                        let client_rtt_micros = u64::try_from(
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map_or(0, |d| d.as_micros()),
                        )
                        .unwrap_or(u64::MAX)
                        .wrapping_sub(ping_timestamp_micros);
                        let server_processing_time =
                            pong_timestamp_micros.wrapping_sub(ping_timestamp_micros);
                        #[allow(
                            clippy::cast_precision_loss,
                            reason = "RTT micros fits in f64 mantissa for realistic values"
                        )]
                        let rtt_ms = client_rtt_micros as f64 / 1000.0;
                        state.set_rtt(rtt_ms);
                        debug!(
                            "Received heartbeat pong seq={} rtt={}us server_processing={}us",
                            seq, client_rtt_micros, server_processing_time
                        );
                    }
                    ControlMessage::OpenTunnel {
                        connection_id,
                        target_addr,
                    } => {
                        info!(
                            "OpenTunnel request id {} for target {}",
                            connection_id, target_addr
                        );
                        // Pre-register as pending so Data messages are buffered instead of dropped
                        state.add_pending_connection(connection_id).await;
                        state.note_recent_tunnel(connection_id, &target_addr);
                        let state_clone = state.clone();
                        let handle = tokio::spawn(async move {
                            if let Err(e) =
                                proxy::handle_open_tunnel(state_clone, connection_id, target_addr)
                                    .await
                            {
                                warn!("Failed to handle OpenTunnel {}: {}", connection_id, e);
                            }
                        });
                        // 登记 reader 任务句柄：Close/断开时由 remove_connection /
                        // shutdown_connections 统一中止，不再残留孤儿任务。
                        state.register_conn_task(connection_id, handle).await;
                    }
                    ControlMessage::Data {
                        connection_id,
                        data,
                    } => {
                        if let Err(e) = state.deliver_data(connection_id, data).await {
                            warn!(
                                "Failed to deliver data to connection {}: {}",
                                connection_id, e
                            );
                        }
                    }
                    ControlMessage::Close { connection_id } => {
                        info!("Connection {} closed by server", connection_id);
                        state.close_connection(connection_id).await;
                    }
                    ControlMessage::AgentExecRequest {
                        session_id,
                        request_id,
                        root_path,
                        docker_container,
                        command,
                    } => {
                        let sender = state.control_sender.clone();
                        if !state.config.enable_agent {
                            tokio::spawn(async move {
                                let _ = sender
                                    .send(ControlMessage::AgentExecResponse {
                                        session_id,
                                        request_id,
                                        result: rust_tunnel_common::AgentResult::Error {
                                            message: "agent not enabled on this client".into(),
                                        },
                                    })
                                    .await;
                            });
                            continue;
                        }
                        // Sandbox root comes from the server-side workspace config
                        // delivered in the request (in docker mode it is the
                        // container-side root; commands are wrapped in `docker exec`).
                        let root = std::path::PathBuf::from(root_path);
                        let state2 = state.clone();
                        let (cancel_tx, mut cancel_rx) = oneshot::channel();
                        state.register_exec_cancel(&request_id, cancel_tx).await;
                        tokio::spawn(async move {
                            let timeout = match &command {
                                rust_tunnel_common::AgentCommand::ShellWithTimeout {
                                    timeout_secs,
                                    ..
                                } => std::time::Duration::from_secs((*timeout_secs).clamp(1, 3600)),
                                _ => DEFAULT_AGENT_TIMEOUT,
                            };
                            let result = crate::agent::handle_exec_request(
                                &command,
                                &root,
                                timeout,
                                docker_container.as_deref(),
                                Some(&mut cancel_rx),
                            )
                            .await;
                            state2.deregister_exec_cancel(&request_id).await;
                            let _ = sender
                                .send(ControlMessage::AgentExecResponse {
                                    session_id,
                                    request_id,
                                    result,
                                })
                                .await;
                        });
                    }
                    ControlMessage::AgentExecCancel { request_id } => {
                        if !state.cancel_exec(&request_id).await {
                            debug!("cancel for unknown exec request_id {}", request_id);
                        }
                        // spawn 进程的 session_id 与 exec 的 request_id 共用取消通道
                        if !state.spawn_manager.kill(&request_id).await {
                            debug!("no spawned process for request_id {}", request_id);
                        }
                    }
                    ControlMessage::AgentSpawnRequest {
                        session_id,
                        command,
                        args,
                        env,
                        cwd,
                    } => {
                        if state.config.enable_agent {
                            let mgr = state.spawn_manager.clone();
                            let tx = state.control_sender.clone();
                            tokio::spawn(async move {
                                mgr.handle_spawn(session_id, command, args, env, cwd, tx)
                                    .await;
                            });
                        } else {
                            let sender = state.control_sender.clone();
                            tokio::spawn(async move {
                                let _ = sender
                                    .send(ControlMessage::AgentSpawnResponse {
                                        session_id,
                                        success: false,
                                        error: Some("agent not enabled".into()),
                                    })
                                    .await;
                            });
                        }
                    }
                    ControlMessage::AgentSpawnData {
                        session_id,
                        data,
                        stdin: true,
                    } => {
                        if let Err(e) = state.spawn_manager.write_stdin(&session_id, data).await {
                            warn!("spawn stdin write failed: {e}");
                        }
                    }
                    ControlMessage::AgentSpawnData { stdin: false, .. } => {
                        warn!("client received unexpected server-stdout spawn data");
                    }
                    ControlMessage::AgentLlmProxyStart { session_id } => {
                        let tx = state.control_sender.clone();
                        let (port, kill_tx) = if state.config.enable_agent {
                            match crate::llm_proxy::serve(
                                session_id.clone(),
                                tx.clone(),
                                state.llm_proxy_pending.clone(),
                            )
                            .await
                            {
                                Ok((port, kill_tx)) => (port, Some(kill_tx)),
                                Err(e) => {
                                    warn!("LLM loop proxy bind failed: {}", e);
                                    (0, None)
                                }
                            }
                        } else {
                            (0, None)
                        };
                        if let Some(kill_tx) = kill_tx {
                            // 重 spawn 自愈：同一 session 的旧监听（若仍存活）先关掉
                            // 再存新句柄，避免每次 spawn 泄漏一个回环监听端口。
                            let old = state
                                .llm_proxy_kills
                                .lock()
                                .await
                                .insert(session_id.clone(), kill_tx);
                            if let Some(old) = old {
                                let _ = old.send(());
                            }
                        }
                        let _ = tx
                            .send(ControlMessage::AgentLlmProxyReady { session_id, port })
                            .await;
                    }
                    ControlMessage::AgentLlmProxyStop { session_id } => {
                        // 释放 LLM 回环代理监听端口（kill/失败清理用）；无此 session 静默忽略。
                        let kill_tx = state.llm_proxy_kills.lock().await.remove(&session_id);
                        if let Some(kill_tx) = kill_tx {
                            let _ = kill_tx.send(());
                        } else {
                            debug!("AgentLlmProxyStop for unknown session {}", session_id);
                        }
                    }
                    ControlMessage::AgentLlmProxyChunk { .. } => {
                        crate::llm_proxy::route_chunk(&state.llm_proxy_pending, &msg).await;
                    }
                    ControlMessage::Disconnect { reason } => {
                        info!("Server requested disconnect: {}", reason);
                        return Err(TunnelError::Protocol(format!(
                            "Server requested disconnect: {reason}"
                        )));
                    }
                    ControlMessage::MeshMemberList { mesh_id, members } => {
                        debug!(
                            "Mesh '{}' member list updated: {} member(s)",
                            mesh_id,
                            members.len()
                        );
                    }
                    ControlMessage::MeshConnect {
                        target_client: _,
                        service_name,
                    } => {
                        info!(
                            "Mesh connect request for service '{}' (not yet implemented)",
                            service_name
                        );
                    }
                    ControlMessage::P2PResponse {
                        target_client: _,
                        remote_addr,
                    } => {
                        debug!("P2P response with remote addr: {}", remote_addr);
                    }
                    ControlMessage::MeshRelay {
                        target_client: _,
                        data: _,
                    } => {
                        debug!("Received mesh relay data");
                    }
                    ControlMessage::ClientMappingSummary { summary } => {
                        debug!("received mapping summary: {} rules", summary.rules.len());
                        state.set_mapping_summary(summary);
                    }
                    // 远程控制变体只在装配了桥接的 GUI 客户端上才有归属。CLI 客户端
                    // （无桥接）照样会收到服务端主动下发的 `RemoteCapability`——服务端
                    // 无法区分两种客户端，这是**设计内的正常情形**，不能按「意外消息」
                    // 告警刷屏（否则每个升级到 0.10.0 的 CLI 用户每次连接都会看到 WARN）。
                    remote @ (ControlMessage::RemoteCapability { .. }
                    | ControlMessage::RemotePeerList { .. }
                    | ControlMessage::RemoteConnectGrant { .. }
                    | ControlMessage::RemoteSessionIncoming { .. }
                    | ControlMessage::RemoteSessionResponse { .. }
                    | ControlMessage::RemoteSessionEnd { .. }) => {
                        let handled = remote_bridge
                            .as_ref()
                            .is_some_and(|bridge| bridge.handle_control_message(remote.clone()));
                        if !handled {
                            debug!("收到远程控制消息但本客户端未装配远程桥接（CLI），已忽略: {remote:?}");
                        }
                    }
                    // 客户端自更新：与远程控制同理，CLI 也会收到（服务端无法区分
                    // CLI/GUI），没有桥接时按 debug 忽略而不是告警。
                    update @ (ControlMessage::ClientUpdateAvailable { .. }
                    | ControlMessage::ClientUpdateUpToDate { .. }
                    | ControlMessage::ClientUpdateChunk { .. }
                    | ControlMessage::ClientUpdateFailed { .. }) => {
                        // 分片可能 256 KiB，直接 move 进桥接，避免为日志再克隆一份。
                        let handled = update_bridge
                            .as_ref()
                            .is_some_and(|bridge| bridge.handle_control_message(update));
                        if !handled {
                            debug!("收到更新消息但本客户端未装配更新桥接（CLI），已忽略");
                        }
                    }
                    other => {
                        warn!("Unexpected message from server: {:?}", other);
                    }
                }
            }
            Ok(Ok(None)) => {
                info!("Server closed control connection");
                break;
            }
            Ok(Err(e)) => {
                error!("Error reading from control connection: {}", e);
                break;
            }
        }
    }
    Ok(())
}

/// 等写任务的死亡信号；`None`（单测路径）时永不 resolve。
///
/// `changed()` 返回 `Err` 表示发送端已丢弃（写任务已结束），同样按「写已中断」处理。
async fn wait_write_dead(rx: &mut Option<watch::Receiver<bool>>) {
    match rx {
        Some(rx) => {
            let _ = rx.changed().await;
        }
        None => std::future::pending().await,
    }
}

/// 客户端主入口：建立控制通道、完成注册与消息循环。
///
/// # Errors
///
/// 带可注入 `watch` 广播与日志缓冲的客户端入口，供 GUI 复用。
///
/// `status_tx` 为托盘/GUI 的 `watch` 广播端；`shared_log_buffer` 为 GUI 拉取的环形缓冲。
/// 传 `None` 时回落到默认行为（与 [`run_client`] 一致）。
///
/// # Errors
/// 当 TLS/TCP 连接失败、注册被拒绝或控制通道读写出错时返回 `Err`。
#[allow(
    clippy::too_many_lines,
    reason = "客户端启动全流程：TLS/注册/mesh/通道/日志/心跳，顺序编排难以拆分"
)]
pub async fn run_client_with_status(
    config: ClientConfig,
    status_tx: Option<std::sync::Arc<tokio::sync::watch::Sender<ClientStatus>>>,
    shared_log_buffer: Option<std::sync::Arc<LogBuffer>>,
    remote_bridge: Option<std::sync::Arc<dyn RemoteBridge>>,
    update_bridge: Option<std::sync::Arc<dyn ClientUpdateBridge>>,
) -> TunnelResult<()> {
    run_client_inner(
        config,
        status_tx,
        shared_log_buffer,
        remote_bridge,
        update_bridge,
        None,
        Registration::Client,
    )
    .await
}

/// 以「仅控制端」身份接入控制通道（见 `ControlMessage::RegisterController`）。
///
/// 无人值守服务实例占用本机客户端身份（`client_name`）时，桌面 GUI 用这条连接继续
/// 在线：能拿在线列表、发起/接收远控信令，但**不占用客户端名、不写入服务端客户端表、
/// 也不会出现在别人的可远程列表里**。`config.name` 只作为展示名（接入请求里的发起方）。
///
/// # Errors
/// 当 TLS/TCP 连接失败、注册被拒绝或控制通道读写出错时返回 `Err`。
pub async fn run_controller_with_status(
    config: ClientConfig,
    status_tx: Option<std::sync::Arc<tokio::sync::watch::Sender<ClientStatus>>>,
    shared_log_buffer: Option<std::sync::Arc<LogBuffer>>,
    remote_bridge: Option<std::sync::Arc<dyn RemoteBridge>>,
    update_bridge: Option<std::sync::Arc<dyn ClientUpdateBridge>>,
) -> TunnelResult<()> {
    run_client_inner(
        config,
        status_tx,
        shared_log_buffer,
        remote_bridge,
        update_bridge,
        None,
        Registration::Controller,
    )
    .await
}

/// 与 [`run_client_with_status`] 相同，但可经 `shutdown` 优雅中断。
///
/// `shutdown` 变为 `true` 时（连接建立阶段或消息循环中）本函数按「通道正常关闭」
/// 走完整收尾：停心跳/写任务、清隧道表、通知远程桥接断开、把状态置为离线。
/// 无头控制器（`crates/controller-core`）用它实现 `stop()`。
///
/// # Errors
/// 当 TLS/TCP 连接失败、注册被拒绝或控制通道读写出错时返回 `Err`。
pub async fn run_client_with_status_shutdown(
    config: ClientConfig,
    status_tx: Option<std::sync::Arc<tokio::sync::watch::Sender<ClientStatus>>>,
    shared_log_buffer: Option<std::sync::Arc<LogBuffer>>,
    remote_bridge: Option<std::sync::Arc<dyn RemoteBridge>>,
    update_bridge: Option<std::sync::Arc<dyn ClientUpdateBridge>>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> TunnelResult<()> {
    run_client_inner(
        config,
        status_tx,
        shared_log_buffer,
        remote_bridge,
        update_bridge,
        Some(shutdown),
        Registration::Client,
    )
    .await
}

/// 客户端主入口（无注入，默认行为）。
///
/// 建立控制通道、完成注册与消息循环。
///
/// # Errors
/// 当 TLS/TCP 连接失败、注册被拒绝或控制通道读写出错时返回 `Err`。
pub async fn run_client(config: ClientConfig) -> TunnelResult<()> {
    run_client_inner(config, None, None, None, None, None, Registration::Client).await
}

/// 控制通道注册身份：普通客户端，或以「仅控制端」身份接入（见 [`run_controller_with_status`]）。
#[derive(Clone, Copy)]
enum Registration {
    /// 普通客户端：占用 `client_name` 身份、参与 mesh 等。
    Client,
    /// 仅控制端：不占用客户端身份、不加入 mesh。
    Controller,
}

/// 建立控制通道的底层字节流（TLS 或明文 TCP）。
///
/// 抽成独立函数是为了让调用方能把「连接」与「停止信号」一起 `select!`：
/// 连接阶段还没有派生任务，放弃 future 是安全的。整段（DNS + TCP + TLS）受
/// [`CONNECT_TIMEOUT`] 约束，避免黑洞路由下连接尝试拖到系统 SYN 重试耗尽。
///
/// # Errors
/// TLS/TCP 连接失败或超时时返回错误。
async fn connect_control_transport(
    config: &ClientConfig,
) -> TunnelResult<(
    Box<dyn AsyncRead + Unpin + Send>,
    Box<dyn AsyncWrite + Unpin + Send>,
)> {
    tokio::time::timeout(CONNECT_TIMEOUT, connect_control_transport_inner(config))
        .await
        .map_err(|_elapsed| {
            TunnelError::ControlChannel(format!(
                "连接服务器超时（{} 秒未完成握手）",
                CONNECT_TIMEOUT.as_secs()
            ))
        })?
}

/// [`connect_control_transport`] 的实际连接逻辑（不带总超时）。
async fn connect_control_transport_inner(
    config: &ClientConfig,
) -> TunnelResult<(
    Box<dyn AsyncRead + Unpin + Send>,
    Box<dyn AsyncWrite + Unpin + Send>,
)> {
    if config.tls {
        info!(
            "Connecting to server {} with TLS (insecure mode - accepting self-signed certs)",
            config.server
        );

        // Extract hostname for TLS SNI
        let tls_server_name = config
            .tls_server_name
            .as_ref()
            .unwrap_or(&config.server)
            .split(':')
            .next()
            .unwrap_or("localhost");

        let tls_stream = connect_tls_insecure(&config.server, tls_server_name).await?;
        // 控制通道多为小消息（心跳/会话信令），关掉 Nagle 降低往返延迟。
        let _ = tls_stream.get_ref().0.set_nodelay(true);
        info!("TLS connection established successfully");
        let (r, w) = tokio::io::split(tls_stream);
        Ok((Box::new(r), Box::new(w)))
    } else {
        info!("Connecting to server {} without TLS", config.server);
        let stream = TcpStream::connect(&config.server).await?;
        let _ = stream.set_nodelay(true);
        info!("TCP connection established");
        let (r, w) = tokio::io::split(stream);
        Ok((Box::new(r), Box::new(w)))
    }
}

/// 等待停止信号变为 `true`；发送端被丢弃时永不 resolve（把「监督方没了」与
/// 「要求停止」区分开，避免一次通道关闭被误判成停止请求）。
async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "客户端启动全流程：TLS/注册/mesh/通道/日志/心跳，顺序编排难以拆分"
)]
async fn run_client_inner(
    config: ClientConfig,
    status_tx: Option<std::sync::Arc<tokio::sync::watch::Sender<ClientStatus>>>,
    shared_log_buffer: Option<std::sync::Arc<LogBuffer>>,
    remote_bridge: Option<std::sync::Arc<dyn RemoteBridge>>,
    update_bridge: Option<std::sync::Arc<dyn ClientUpdateBridge>>,
    mut shutdown: Option<watch::Receiver<bool>>,
    registration: Registration,
) -> TunnelResult<()> {
    // Connect to server with or without TLS. 连接阶段也响应停止信号：此时尚未派生任何
    // 任务，直接放弃 future 不会泄漏（消息循环阶段必须走下面的 select! 收尾）。
    let (mut reader, mut writer): (
        Box<dyn AsyncRead + Unpin + Send>,
        Box<dyn AsyncWrite + Unpin + Send>,
    ) = if let Some(rx) = shutdown.as_mut() {
        tokio::select! {
            r = connect_control_transport(&config) => r?,
            () = wait_shutdown(rx) => return Ok(()),
        }
    } else {
        connect_control_transport(&config).await?
    };

    // Get hostname for client name
    let hostname = gethostname::gethostname().into_string().ok();
    let client_name = config
        .name
        .clone()
        .or_else(|| hostname.clone())
        .unwrap_or_else(|| "unnamed-client".to_string());

    // Register with v2 protocol (single Register, no per-forward loop)
    let client_version = if config.enable_agent {
        format!("{}+agent", env!("CARGO_PKG_VERSION"))
    } else {
        env!("CARGO_PKG_VERSION").to_string()
    };
    let (register, register_log) = match registration {
        Registration::Client => (
            ControlMessage::Register {
                protocol_version: 2,
                client_name: client_name.clone(),
                password: config.password.clone(),
                client_version,
            },
            format!("Sent Register to server (name='{client_name}')"),
        ),
        Registration::Controller => (
            ControlMessage::RegisterController {
                protocol_version: 2,
                password: config.password.clone(),
                client_version,
                display_name: client_name.clone(),
            },
            format!("Sent RegisterController to server (display_name='{client_name}')"),
        ),
    };
    register.write_to_stream(&mut writer).await?;
    info!("{register_log}");

    // 创建 writer channel 需在注册成功后与生命周期解耦：成功后显式构建
    // ControlState 才能把 connected 同步到 GUI watch
    match ControlMessage::read_from_stream(&mut reader).await {
        Ok(Some(ControlMessage::RegisterResponse { success: true, .. })) => {
            if matches!(registration, Registration::Controller) {
                info!("registered as controller-only (display='{client_name}')");
            } else {
                info!("registered as '{client_name}'");
            }
        }
        Ok(Some(ControlMessage::RegisterResponse {
            success: false,
            message,
        })) => {
            return Err(TunnelError::ControlChannel(format!(
                "register failed: {message}"
            )));
        }
        Ok(Some(other)) => {
            return Err(TunnelError::Protocol(format!(
                "expected RegisterResponse, got {other:?}"
            )));
        }
        Ok(None) => {
            return Err(TunnelError::Protocol("closed during register".into()));
        }
        Err(e) => return Err(e),
    }

    // Mesh network registration（仅普通客户端；控制端连接不加入 mesh）
    if matches!(registration, Registration::Client) {
        if let Some(ref mesh_id) = config.mesh {
            let mesh_name = config
                .mesh_name
                .clone()
                .unwrap_or_else(|| hostname.unwrap_or_else(|| "unknown".into()));

            ControlMessage::MeshJoin {
                mesh_id: mesh_id.clone(),
                client_name: mesh_name,
            }
            .write_to_stream(&mut writer)
            .await?;

            info!("Joined mesh network: {}", mesh_id);

            // Register mesh services
            let services: Vec<MeshServiceDef> = config
                .mesh_services
                .iter()
                .filter_map(|s| {
                    let mut parts = s.splitn(3, ':');
                    Some(MeshServiceDef {
                        name: parts.next()?.to_string(),
                        protocol: parts.next()?.to_string(),
                        local_addr: parts.next()?.to_string(),
                    })
                })
                .collect();

            if !services.is_empty() {
                ControlMessage::MeshRegisterServices {
                    mesh_id: mesh_id.clone(),
                    services,
                }
                .write_to_stream(&mut writer)
                .await?;

                info!("Registered {} mesh service(s)", config.mesh_services.len());
            }
        }
    }

    // Create message channel for sending messages to server
    let (sender, mut receiver) = mpsc::channel::<ControlMessage>(32);

    // Spawn writer task
    // `write_dead` 把「写侧已死」这件事显式告诉读循环：只有写任务自己知道
    // socket 已经写不动了，读者不能靠读事件察觉（黑洞化链路读侧只会永远静默）。
    let (write_dead_tx, write_dead_rx) = watch::channel(false);
    let writer_task = tokio::spawn(async move {
        while let Some(msg) = receiver.recv().await {
            match tokio::time::timeout(WRITE_TIMEOUT, msg.write_to_stream(&mut writer)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    warn!("Failed to write control message, ending writer task: {}", e);
                    let _ = write_dead_tx.send(true);
                    break;
                }
                Err(_elapsed) => {
                    warn!(
                        "Control message write exceeded {}s, treating link as black-holed",
                        WRITE_TIMEOUT.as_secs()
                    );
                    let _ = write_dead_tx.send(true);
                    break;
                }
            }
        }
    });

    // --- Client log capture setup ---
    let log_ctrl_sender = sender.clone();
    let (log_tx, log_rx) = mpsc::unbounded_channel::<ClientLogEntry>();

    // 复用进程级共享 layer：无论全局 subscriber 由 CLI bin、GUI 还是首次
    // run_client_inner 注册，拿到的都是同一个实例，sender 热替换才会作用到
    // 真正注册的那个 layer 上；旧 sender 随替换释放，旧 forwarder 收到
    // None 自行退出，重连不再累积泄漏任务。
    let stored = shared_log_layer();
    init_logging_with_layer(&config.log, stored.clone());

    // 本地环形缓冲（托盘/GUI 拉取），与远端上报双写
    let log_buffer = shared_log_buffer
        .unwrap_or_else(|| std::sync::Arc::new(crate::log_buffer::LogBuffer::default()));
    stored.set_sender(log_tx);
    stored.set_log_buffer(log_buffer.clone());
    spawn_log_forwarder(log_rx, log_ctrl_sender);
    // --- End log capture setup ---

    let mut state = ClientState::new(config, sender.clone()).with_log_buffer(log_buffer);
    if let Some(tx) = status_tx {
        state = state.with_status_channel(tx);
    }
    state.set_connected(true);
    state.set_last_error(None);

    // 远程控制桥接：注入上行发送端（重连时热替换）。必须在读循环之前完成，
    // 否则服务端注册后立刻下发的 RemoteCapability 会落进无人认领的兜底分支。
    if let Some(bridge) = &remote_bridge {
        bridge.attach(sender.clone());
    }
    // 自更新桥接同理：服务端注册后可能立刻下发 `ClientUpdateAvailable`。
    if let Some(bridge) = &update_bridge {
        bridge.attach(sender.clone());
    }

    // Start heartbeat task
    let heartbeat_task = tokio::spawn(start_heartbeat(sender));

    let result = if let Some(rx) = shutdown.as_mut() {
        tokio::select! {
            r = process_control_messages(
                &mut reader,
                state.clone(),
                remote_bridge.clone(),
                update_bridge.clone(),
                Some(write_dead_rx),
            ) => r,
            // 停止信号：按「通道正常关闭」收尾（下面的清理逻辑照常执行）。
            () = wait_shutdown(rx) => Ok(()),
        }
    } else {
        process_control_messages(
            &mut reader,
            state.clone(),
            remote_bridge.clone(),
            update_bridge.clone(),
            Some(write_dead_rx),
        )
        .await
    };
    // 确定性清理：立即停掉心跳与写任务（不再等 channel drop 的间接时序），
    // 并中止全部隧道 reader 任务、清空连接表，避免重连后旧任务/旧 socket 累积。
    heartbeat_task.abort();
    writer_task.abort();
    state.shutdown_connections().await;
    state.set_connected(false);
    // 控制通道已断：远程会话的 P2P 数据面此刻已无对端可续，就地清理。
    if let Some(bridge) = &remote_bridge {
        bridge.on_disconnected();
    }
    // 自更新：丢弃已失效的上行发送端，避免 GUI 拿着旧通道发请求。
    if let Some(bridge) = &update_bridge {
        bridge.on_disconnected();
    }
    if let Err(ref e) = result {
        state.set_last_error(Some(e.to_string()));
    }
    if result.is_ok() {
        warn!("Control connection terminated");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_tunnel_common::ControlMessage;

    fn create_test_state() -> ClientState {
        let config = ClientConfig {
            server: "localhost:8080".to_string(),
            name: None,
            password: "pw".to_string(),
            tls: false,
            tls_server_name: None,
            tls_insecure: true,
            mesh: None,
            mesh_name: None,
            mesh_services: vec![],
            enable_agent: false,
            agent_pty_port: rust_tunnel_common::DEFAULT_PTY_PORT,
            log: "info".to_string(),
        };
        let (sender, _) = mpsc::channel(32);
        ClientState::new(config, sender)
    }

    #[tokio::test]
    async fn test_client_state_add_and_remove_connection() {
        let state = create_test_state();

        state.add_pending_connection(42).await;
        let mock_writer: Box<dyn AsyncWrite + Unpin + Send> = Box::new(Vec::new());
        assert!(state.activate_connection(42, mock_writer).await);

        // Connection should exist - verify by trying to deliver data
        let result = state.deliver_data(42, vec![1, 2, 3]).await;
        assert!(result.is_ok());

        state.remove_connection(42).await;

        // After removal, deliver_data should still return Ok (just no-op)
        let result = state.deliver_data(42, vec![1, 2, 3]).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_client_state_deliver_data_nonexistent() {
        let state = create_test_state();

        // Delivering to a non-existent connection should return Ok (no-op)
        let result = state.deliver_data(9999, vec![1, 2, 3]).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_client_state_close_connection() {
        let state = create_test_state();

        state.add_pending_connection(42).await;
        let mock_writer: Box<dyn AsyncWrite + Unpin + Send> = Box::new(Vec::new());
        assert!(state.activate_connection(42, mock_writer).await);

        state.close_connection(42).await;

        // After close, deliver_data should return Ok (no-op)
        let result = state.deliver_data(42, vec![1, 2, 3]).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_client_state_close_nonexistent_connection() {
        let state = create_test_state();
        // Should not panic
        state.close_connection(9999).await;
    }

    #[tokio::test]
    async fn test_client_state_clone() {
        let state = create_test_state();
        let cloned = state.clone();

        cloned.add_pending_connection(100).await;
        let mock_writer: Box<dyn AsyncWrite + Unpin + Send> = Box::new(Vec::new());
        assert!(cloned.activate_connection(100, mock_writer).await);

        // Should be visible from original (shared state)
        let result = state.deliver_data(100, vec![1, 2, 3]).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_client_state_multiple_connections() {
        let state = create_test_state();

        for i in 0..5 {
            state.add_pending_connection(i).await;
            let mock_writer: Box<dyn AsyncWrite + Unpin + Send> = Box::new(Vec::new());
            assert!(state.activate_connection(i, mock_writer).await);
        }

        // All should be deliverable
        for i in 0..5 {
            let result = state.deliver_data(i, vec![1]).await;
            assert!(result.is_ok());
        }

        // Remove one
        state.remove_connection(2).await;
        let result = state.deliver_data(2, vec![1]).await;
        assert!(result.is_ok()); // Returns Ok but no-op
    }

    #[tokio::test]
    async fn test_pending_connection_buffers_data() {
        let state = create_test_state();

        // Add pending connection
        state.add_pending_connection(42).await;

        // Deliver data while pending - should buffer, not error
        let result = state.deliver_data(42, vec![1, 2, 3]).await;
        assert!(result.is_ok());
        let result = state.deliver_data(42, vec![4, 5, 6]).await;
        assert!(result.is_ok());

        // Activate - buffered data should be flushed
        let mock_writer: Box<dyn AsyncWrite + Unpin + Send> = Box::new(Vec::new());
        assert!(state.activate_connection(42, mock_writer).await);

        // Now data should go directly to writer
        let result = state.deliver_data(42, vec![7, 8, 9]).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_activate_removed_connection() {
        let state = create_test_state();

        state.add_pending_connection(42).await;
        state.remove_connection(42).await;

        let mock_writer: Box<dyn AsyncWrite + Unpin + Send> = Box::new(Vec::new());
        assert!(!state.activate_connection(42, mock_writer).await);
    }

    #[tokio::test]
    async fn test_process_control_messages_close() {
        let state = create_test_state();

        // Simulate server sending Close message
        let mut buffer = Vec::new();
        ControlMessage::Close { connection_id: 42 }
            .write_to_stream(&mut buffer)
            .await
            .unwrap();

        // Add connection first so close has something to close
        state.add_pending_connection(42).await;
        let mock_writer: Box<dyn AsyncWrite + Unpin + Send> = Box::new(Vec::new());
        assert!(state.activate_connection(42, mock_writer).await);

        let mut reader = &buffer[..];
        let result = process_control_messages(&mut reader, state.clone(), None, None, None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_process_control_messages_disconnect() {
        let state = create_test_state();

        let mut buffer = Vec::new();
        ControlMessage::Disconnect {
            reason: "testing".into(),
        }
        .write_to_stream(&mut buffer)
        .await
        .unwrap();

        let mut reader = &buffer[..];
        let result = process_control_messages(&mut reader, state, None, None, None).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            TunnelError::Protocol(msg) => assert!(msg.contains("disconnect")),
            _ => panic!("Expected Protocol error"),
        }
    }

    #[tokio::test]
    async fn test_process_control_messages_eof() {
        let state = create_test_state();
        let mut reader = &[] as &[u8];
        let result = process_control_messages(&mut reader, state, None, None, None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_process_control_messages_pong() {
        let state = create_test_state();

        let mut buffer = Vec::new();
        ControlMessage::Pong {
            seq: 1,
            ping_timestamp_micros: 1000,
            pong_timestamp_micros: 2000,
        }
        .write_to_stream(&mut buffer)
        .await
        .unwrap();

        let mut reader = &buffer[..];
        let result = process_control_messages(&mut reader, state, None, None, None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_process_control_messages_agent_exec_disabled() {
        // enable_agent=false 时收到 AgentExecRequest → 回 AgentExecResponse::Error("agent not enabled")
        let state = create_test_state();
        let (tx, mut rx) = mpsc::channel(32);
        let state = ClientState {
            control_sender: tx,
            ..state
        };

        let mut buffer = Vec::new();
        ControlMessage::AgentExecRequest {
            session_id: "s".into(),
            request_id: "r1".into(),
            root_path: ".".into(),
            docker_container: None,
            command: rust_tunnel_common::AgentCommand::Shell {
                cmd: "echo hi".into(),
                cwd: None,
            },
        }
        .write_to_stream(&mut buffer)
        .await
        .unwrap();

        let mut reader = &buffer[..];
        let result = process_control_messages(&mut reader, state, None, None, None).await;
        assert!(result.is_ok());

        let msg = tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv())
            .await
            .expect("timeout")
            .expect("channel closed");
        match msg {
            ControlMessage::AgentExecResponse {
                request_id, result, ..
            } => {
                assert_eq!(request_id, "r1");
                match result {
                    rust_tunnel_common::AgentResult::Error { message } => {
                        assert!(message.contains("not enabled"));
                    }
                    other => panic!("expected Error, got {other:?}"),
                }
            }
            other => panic!("expected AgentExecResponse, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_process_control_messages_agent_exec_shell() {
        // enable_agent=true 时执行 shell 并回结果
        let config = ClientConfig {
            enable_agent: true,
            ..create_test_state().config
        };
        let (tx, mut rx) = mpsc::channel(32);
        let state = ClientState::new(config, tx);

        let mut buffer = Vec::new();
        ControlMessage::AgentExecRequest {
            session_id: "s".into(),
            request_id: "r2".into(),
            root_path: ".".into(),
            docker_container: None,
            command: rust_tunnel_common::AgentCommand::Shell {
                cmd: "echo hello-agent".into(),
                cwd: None,
            },
        }
        .write_to_stream(&mut buffer)
        .await
        .unwrap();

        let mut reader = &buffer[..];
        let result = process_control_messages(&mut reader, state, None, None, None).await;
        assert!(result.is_ok());

        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("timeout")
            .expect("channel closed");
        match msg {
            ControlMessage::AgentExecResponse {
                request_id, result, ..
            } => {
                assert_eq!(request_id, "r2");
                match result {
                    rust_tunnel_common::AgentResult::Shell {
                        stdout, exit_code, ..
                    } => {
                        assert_eq!(exit_code, 0);
                        assert!(stdout.contains("hello-agent"));
                    }
                    other => panic!("expected Shell, got {other:?}"),
                }
            }
            other => panic!("expected AgentExecResponse, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_process_control_messages_llm_proxy_start_disabled() {
        // enable_agent=false 时收到 AgentLlmProxyStart → 回 AgentLlmProxyReady { port: 0 }
        let state = create_test_state();
        let (tx, mut rx) = mpsc::channel(32);
        let state = ClientState {
            control_sender: tx,
            ..state
        };

        let mut buffer = Vec::new();
        ControlMessage::AgentLlmProxyStart {
            session_id: "s1".into(),
        }
        .write_to_stream(&mut buffer)
        .await
        .unwrap();

        let mut reader = &buffer[..];
        let result = process_control_messages(&mut reader, state, None, None, None).await;
        assert!(result.is_ok());

        let msg = tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv())
            .await
            .expect("timeout")
            .expect("channel closed");
        match msg {
            ControlMessage::AgentLlmProxyReady { session_id, port } => {
                assert_eq!(session_id, "s1");
                assert_eq!(port, 0);
            }
            other => panic!("expected AgentLlmProxyReady, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_process_control_messages_llm_proxy_start_enabled() {
        // enable_agent=true 时启动回环代理并回真实端口（>0）
        let config = ClientConfig {
            enable_agent: true,
            ..create_test_state().config
        };
        let (tx, mut rx) = mpsc::channel(32);
        let state = ClientState::new(config, tx);

        let mut buffer = Vec::new();
        ControlMessage::AgentLlmProxyStart {
            session_id: "s2".into(),
        }
        .write_to_stream(&mut buffer)
        .await
        .unwrap();

        let mut reader = &buffer[..];
        let result = process_control_messages(&mut reader, state, None, None, None).await;
        assert!(result.is_ok());

        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("timeout")
            .expect("channel closed");
        match msg {
            ControlMessage::AgentLlmProxyReady { session_id, port } => {
                assert_eq!(session_id, "s2");
                assert!(port > 0);
            }
            other => panic!("expected AgentLlmProxyReady, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_process_control_messages_llm_proxy_stop_frees_listener() {
        // Start 后 Stop：kill_tx 被触发，回环监听端口释放（防泄漏）。
        let config = ClientConfig {
            enable_agent: true,
            ..create_test_state().config
        };
        let (tx, mut rx) = mpsc::channel(32);
        let state = ClientState::new(config, tx);

        let mut buffer = Vec::new();
        ControlMessage::AgentLlmProxyStart {
            session_id: "s2".into(),
        }
        .write_to_stream(&mut buffer)
        .await
        .unwrap();
        ControlMessage::AgentLlmProxyStop {
            session_id: "s2".into(),
        }
        .write_to_stream(&mut buffer)
        .await
        .unwrap();

        let mut reader = &buffer[..];
        let result = process_control_messages(&mut reader, state.clone(), None, None, None).await;
        assert!(result.is_ok());

        // 先拿 Ready 里的端口，确认代理确实启动了
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("timeout")
            .expect("channel closed");
        let port = match msg {
            ControlMessage::AgentLlmProxyReady { session_id, port } => {
                assert_eq!(session_id, "s2");
                assert!(port > 0);
                port
            }
            other => panic!("expected AgentLlmProxyReady, got {other:?}"),
        };
        // Stop 已处理：kill 句柄被移除，kill 信号已触发 → 端口释放
        assert!(state.llm_proxy_kills.lock().await.is_empty());
        let mut port_closed = false;
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err()
            {
                port_closed = true;
                break;
            }
        }
        assert!(port_closed, "listener should be released after stop");
    }

    #[tokio::test]
    async fn test_agent_exec_cancel_roundtrip_on_control_channel() {
        // 最小化验证：AgentExecCancel 经 ControlMessage 可序列化/反序列化并触发 cancel_exec
        let msg = ControlMessage::AgentExecCancel {
            request_id: "req-x".into(),
        };
        let bytes = msg.serialize().unwrap();
        // serialize 输出为 4 字节长度前缀 + bincode 载荷；deserialize 仅解析载荷
        let decoded: ControlMessage = bincode::deserialize(&bytes[4..]).unwrap();
        assert!(matches!(
            decoded,
            ControlMessage::AgentExecCancel { request_id } if request_id == "req-x"
        ));
    }

    #[tokio::test]
    async fn test_deliver_data_pending_overflow_fails_open() {
        // pending 缓冲超过上限：移除连接、中止 reader 任务、回 TunnelOpenResult 失败
        let (tx, mut rx) = mpsc::channel(32);
        let state = ClientState {
            control_sender: tx,
            ..create_test_state()
        };
        state.add_pending_connection(7).await;
        // 登记一个永不结束的任务充当 reader
        let handle = tokio::spawn(async move {
            std::future::pending::<()>().await;
        });
        state.register_conn_task(7, handle).await;

        // 逐块写入直至超过 4MiB 上限
        let chunk = vec![0u8; 1024 * 1024];
        for _ in 0..4 {
            state.deliver_data(7, chunk.clone()).await.unwrap();
        }
        assert!(state.active_connections.lock().await.contains_key(&7));
        state.deliver_data(7, chunk).await.unwrap();

        // 连接已移除，任务已中止，且服务端收到失败结果
        assert!(!state.active_connections.lock().await.contains_key(&7));
        assert!(state.conn_tasks.lock().await.is_empty());
        let msg = tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv())
            .await
            .expect("timeout")
            .expect("channel closed");
        match msg {
            ControlMessage::TunnelOpenResult {
                connection_id,
                success,
                error,
            } => {
                assert_eq!(connection_id, 7);
                assert!(!success);
                assert!(error.unwrap().contains("overflow"));
            }
            other => panic!("expected TunnelOpenResult, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_remove_connection_aborts_reader_task() {
        // Close/移除连接应中止其 reader 任务（不再等本地 socket 自行关闭）
        let state = create_test_state();
        state.add_pending_connection(9).await;
        let handle = tokio::spawn(async move {
            std::future::pending::<()>().await;
        });
        let abort_handle = handle.abort_handle();
        state.register_conn_task(9, handle).await;

        state.remove_connection(9).await;
        assert!(state.conn_tasks.lock().await.is_empty());
        // abort 在下一个 yield 生效，让出一次调度后任务应已结束
        tokio::task::yield_now().await;
        assert!(abort_handle.is_finished());
    }

    #[tokio::test]
    async fn test_shutdown_connections_clears_all() {
        // 控制通道断开：全部 reader 任务中止 + 连接表清空
        let state = create_test_state();
        for id in 1..=3u64 {
            state.add_pending_connection(id).await;
            let handle = tokio::spawn(async move {
                std::future::pending::<()>().await;
            });
            state.register_conn_task(id, handle).await;
        }
        state.shutdown_connections().await;
        assert!(state.active_connections.lock().await.is_empty());
        assert!(state.conn_tasks.lock().await.is_empty());
    }

    #[tokio::test]
    async fn test_tunnel_stats_refresh_and_recent() {
        // 状态页计数：pending→active→removed 各阶段正确，最近隧道 cap 20 最新在前
        let state = create_test_state();
        state.add_pending_connection(1).await;
        state.note_recent_tunnel(1, "127.0.0.1:80");
        {
            let snap = state.status_inner.lock().await;
            assert_eq!(snap.pending_tunnels, 1);
            assert_eq!(snap.active_tunnels, 0);
            assert_eq!(snap.recent_tunnels[0].0, 1);
            assert_eq!(snap.recent_tunnels[0].1, "127.0.0.1:80");
        }
        let mock_writer: Box<dyn AsyncWrite + Unpin + Send> = Box::new(Vec::new());
        assert!(state.activate_connection(1, mock_writer).await);
        {
            let snap = state.status_inner.lock().await;
            assert_eq!(snap.pending_tunnels, 0);
            assert_eq!(snap.active_tunnels, 1);
        }
        state.remove_connection(1).await;
        let snap = state.status_inner.lock().await;
        assert_eq!(snap.pending_tunnels, 0);
        assert_eq!(snap.active_tunnels, 0);
    }

    #[tokio::test]
    async fn test_set_connected_false_clears_transient() {
        // 断开连接：清空 RTT/映射摘要/在线时间/隧道计数，避免离线展示过期数据
        let state = create_test_state();
        state.set_connected(true);
        state.set_rtt(12.0);
        state.set_mapping_summary(rust_tunnel_common::protocol::MappingSummary {
            connected_at: None,
            active_tunnels: 0,
            rtt_ms: None,
            rules: vec![],
            truncated: false,
        });
        state.set_connected(false);
        let snap = state.status_inner.lock().await;
        assert!(!snap.connected);
        assert!(snap.connected_at.is_none());
        assert!(snap.rtt_ms.is_none());
        assert!(snap.mapping_summary.is_none());
        assert_eq!(snap.active_tunnels, 0);
    }

    #[tokio::test]
    async fn a_dead_writer_tears_down_the_control_channel() {
        let state = create_test_state();
        // 对端必须保持存活：若它先关闭，读侧会先拿到 EOF 走正常退出，
        // 就测不到 `write_dead` 这条路径了。
        let (mut client, _server) = tokio::io::duplex(64);
        let (write_dead_tx, write_dead_rx) = watch::channel(false);

        let reader = tokio::spawn(async move {
            process_control_messages(&mut client, state, None, None, Some(write_dead_rx)).await
        });

        let _ = write_dead_tx.send(true);

        let result = tokio::time::timeout(std::time::Duration::from_secs(5), reader)
            .await
            .expect("dead writer signal should end the read loop")
            .expect("reader task should not panic");
        assert!(matches!(result, Err(TunnelError::ControlChannel(_))));
    }

    #[tokio::test]
    async fn a_silent_channel_times_out() {
        let state = create_test_state();
        // 对端持有连接但一个字节都不写：模拟写侧还活着、链路却已静默失效。
        let (mut client, _server) = tokio::io::duplex(64);
        let started = std::time::Instant::now();
        let result = process_control_messages_with(
            &mut client,
            state,
            None,
            None,
            None,
            std::time::Duration::from_millis(80),
        )
        .await;
        let elapsed = started.elapsed();

        let message = match result {
            Err(TunnelError::ControlChannel(message)) => message,
            other => panic!("expected ControlChannel error, got {other:?}"),
        };
        assert!(
            message.contains("没有任何入站消息"),
            "unexpected message: {message}"
        );
        assert!(
            elapsed >= std::time::Duration::from_millis(70),
            "timed out too early: {elapsed:?}"
        );
    }
}
