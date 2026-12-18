//! Registry of currently-connected clients, keyed by name.
//!
//! See docs/superpowers/specs/2026-07-18-web-managed-client-routing-design.md §2.6

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::{mpsc, oneshot, Mutex, RwLock};
use tracing::{debug, warn};

use crate::agent::runner::{client_supports_cancel, client_supports_remote};
use crate::db::Database;
use rust_tunnel_common::ControlMessage;

/// OpenTunnel 建连等待超时：5s，客户端未响应即判超时。
const OPEN_TUNNEL_TIMEOUT: Duration = Duration::from_secs(5);

/// 控制通道发送端类型别名。
pub type ControlSender = mpsc::Sender<ControlMessage>;

/// `OpenTunnel` 拨号结果，经 oneshot 从控制循环投递给等待方。
#[derive(Debug)]
pub enum TunnelOpenOutcome {
    /// 客户端建连成功。
    Ok,
    /// 客户端建连失败，携带错误原因。
    Failed(String),
}

/// 服务端侧单条隧道连接状态，按 `connection_id` 索引。
///
/// `open_result` 在收到 `TunnelOpenResult` 时填充，调用方通过 `take()` 消费。
#[derive(Debug)]
pub struct ActiveTunnelConnection {
    /// Server main loop pushes inbound `Data` payloads here; the
    /// `ClientTunnelStream` consumes them via its `Receiver` half.
    pub inbound: mpsc::Sender<Vec<u8>>,
    /// Filled once when `TunnelOpenResult` arrives. `take()` before use.
    pub open_result: Option<oneshot::Sender<TunnelOpenOutcome>>,
}

/// 客户端注册失败原因。
#[derive(Debug)]
pub enum RegisterError {
    /// 鉴权失败（密码与存储的 token 不一致）。
    AuthFailed,
    /// 数据库错误。
    DbError(sqlx::Error),
}

impl std::fmt::Display for RegisterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AuthFailed => write!(f, "authentication failed"),
            Self::DbError(e) => write!(f, "database error: {e}"),
        }
    }
}

impl std::error::Error for RegisterError {}

/// 单个客户端的远程控制能力快照（由 `RemoteAnnounce` / 注册时能力下发维护）。
#[derive(Debug, Clone, Default)]
pub struct RemoteCaps {
    /// 是否允许被远程控制（客户端开关）。
    pub enabled: bool,
    /// 平台标识：`macos` / `windows` / `linux`。
    pub platform: String,
    /// 显示器数量。
    pub displays: u32,
}

/// 单个在线客户端的注册项。
#[derive(Debug)]
pub struct ClientEntry {
    /// 客户端名称（唯一键）。
    pub name: String,
    /// 客户端主机名。
    pub hostname: Option<String>,
    /// 客户端版本号。
    pub client_version: Option<String>,
    /// 控制通道发送端。
    pub control_sender: ControlSender,
    /// 连接建立时间。
    pub connected_at: DateTime<Utc>,
    /// 最后一次心跳时间戳（微秒），用于超时检测（当前 Task 未使用，Task 12 心跳循环会更新）
    pub last_ping_micros: AtomicU64,
    /// Active tunnels for this client (cid -> per-conn state). Populated by
    /// the connector code in a later task; guarded by a tokio mutex so it can
    /// be held across awaits during connection setup / teardown.
    pub active_connections: Mutex<HashMap<u64, ActiveTunnelConnection>>,
    /// Pending agent exec requests, keyed by request_id; resolved by
    /// `deliver_agent_response` when the client's AgentExecResponse arrives.
    pub agent_pending: Mutex<HashMap<String, oneshot::Sender<rust_tunnel_common::AgentResult>>>,
    /// 远程控制能力（被控开关/平台/显示器数/远程接入 ID）。临界区极短且无 await，
    /// 用 `std::sync::Mutex` 避免把读快照也染成 async。
    remote_caps: std::sync::Mutex<RemoteCaps>,
    /// 客户端自更新传输是否进行中。
    ///
    /// 同一客户端同一时刻只允许一个传输（两条传输会交叉写入客户端的同一个临时
    /// 文件），由 `control_plane::update::handle_update_request` 用
    /// `compare_exchange` 抢占、推送任务结束时释放。
    pub update_transfer_active: std::sync::atomic::AtomicBool,
    /// 「仅控制端」连接的真实客户端名；普通客户端为 `None`。
    ///
    /// 控制器连接（见 `ControlMessage::RegisterController`）不占用真实客户端身份，
    /// 在注册表里用一个内部路由名寻址；这里保存真实名，供两处使用：
    /// 可远程列表排除本机自身、以及接入请求里展示发起方。
    controller_display_name: Option<String>,
}

impl ClientEntry {
    /// 是否是以「仅控制端」身份接入的连接。
    #[must_use]
    pub fn is_controller(&self) -> bool {
        self.controller_display_name.is_some()
    }

    /// 接入请求里展示的发起方名称：控制器用它登记的真实客户端名，普通客户端就是自身名。
    #[must_use]
    pub fn display_name(&self) -> &str {
        self.controller_display_name
            .as_deref()
            .unwrap_or(&self.name)
    }

    /// 给该收件人构建可远程列表时要排除的客户端名（即它「自己」的名字）。
    ///
    /// 控制器连接用内部路由名注册，真正要排除的是它登记的真实客户端名（本机服务实例）。
    #[must_use]
    pub fn peer_list_exclude_name(&self) -> &str {
        self.display_name()
    }

    /// 返回活跃隧道数快照（只读，供映射摘要等展示用途）。
    pub async fn active_tunnel_count(&self) -> usize {
        self.active_connections.lock().await.len()
    }

    /// 覆盖被控开关/平台/显示器数。由 `RemoteAnnounce` 调用。
    pub fn set_remote_caps(&self, enabled: bool, platform: String, displays: u32) {
        let mut caps = self.lock_caps();
        caps.enabled = enabled;
        caps.platform = platform;
        caps.displays = displays;
    }

    /// 返回远程控制能力快照（只读克隆）。
    #[must_use]
    pub fn remote_caps(&self) -> RemoteCaps {
        self.lock_caps().clone()
    }

    /// 取远程能力锁，忽略中毒（数据是纯值类型，中毒不破坏不变量）。
    fn lock_caps(&self) -> std::sync::MutexGuard<'_, RemoteCaps> {
        self.remote_caps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// 在线客户端全局注册表，按名称索引。`Clone` 后内部状态 `Arc` 共享。
#[derive(Clone)]
pub struct ClientRegistry {
    entries: Arc<RwLock<HashMap<String, Arc<ClientEntry>>>>,
    db: Database,
    /// 统一统计采集器（None = 不记录，测试默认）
    stats_collector: Option<crate::stats::StatsCollector>,
    /// session_id -> oneshot 等待协商响应（AgentSpawnResponse / AgentLlmProxyReady）。
    /// 全局表：session_id 服务端唯一生成，跨客户端不会碰撞。
    spawn_pending: Arc<Mutex<HashMap<String, oneshot::Sender<ControlMessage>>>>,
}

impl ClientRegistry {
    /// 创建空注册表。
    #[must_use]
    pub fn new(db: Database) -> Self {
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
            db,
            stats_collector: None,
            spawn_pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 挂上统一统计采集器；之后的 open_tunnel 会按 client_name 记录
    /// 连接数与流量。
    pub fn set_stats_collector(&mut self, collector: crate::stats::StatsCollector) {
        self.stats_collector = Some(collector);
    }

    /// Register a client. On success returns the entry; if a same-name entry
    /// is already online it is kicked with `Disconnect{"replaced"}`.
    ///
    /// # Errors
    /// - `RegisterError::AuthFailed` — password does not match the stored token.
    /// - `RegisterError::DbError` — underlying sqlx failure while loading/persisting.
    pub async fn register(
        &self,
        name: &str,
        hostname: Option<String>,
        client_version: Option<String>,
        password: &str,
        sender: ControlSender,
    ) -> Result<Arc<ClientEntry>, RegisterError> {
        // 1. Auth
        let stored = self
            .db
            .load_server_auth()
            .await
            .map_err(RegisterError::DbError)?;
        match stored {
            Some(token) if token == password => {}
            _ => return Err(RegisterError::AuthFailed),
        }

        // 2. Kick old same-name entry (best-effort: send Disconnect + drop entry).
        {
            let mut entries = self.entries.write().await;
            if let Some(old) = entries.remove(name) {
                let old_sender = old.control_sender.clone();
                tokio::spawn(async move {
                    let _ = old_sender
                        .send(ControlMessage::Disconnect {
                            reason: "replaced".into(),
                        })
                        .await;
                });
            }
        }

        // 3. Persist row (UPSERT).
        self.db
            .upsert_client(name, hostname.as_deref())
            .await
            .map_err(RegisterError::DbError)?;

        // 4. Insert new entry.
        let entry = Arc::new(ClientEntry {
            name: name.to_string(),
            hostname,
            client_version,
            control_sender: sender,
            connected_at: Utc::now(),
            last_ping_micros: AtomicU64::new(0),
            active_connections: Mutex::new(HashMap::new()),
            agent_pending: Mutex::new(HashMap::new()),
            remote_caps: std::sync::Mutex::new(RemoteCaps::default()),
            update_transfer_active: std::sync::atomic::AtomicBool::new(false),
            controller_display_name: None,
        });
        self.entries
            .write()
            .await
            .insert(name.to_string(), entry.clone());
        debug!("client '{}' registered", name);
        Ok(entry)
    }

    /// 注册一条「仅控制端」连接（见 `ControlMessage::RegisterController`）。
    ///
    /// 鉴权口径与 [`Self::register`] 完全相同，但**不写入数据库、不占用客户端名、
    /// 不踢任何同名连接**：内部路由名带随机后缀，连接断开即从注册表消失。它不出现在
    /// [`Self::list_online`] 与可远程列表里，只参与远程控制信令的往来。
    ///
    /// # Errors
    /// - `RegisterError::AuthFailed` — 密码与服务端 token 不符。
    /// - `RegisterError::DbError` — 读取鉴权配置失败。
    pub async fn register_controller(
        &self,
        display_name: &str,
        client_version: Option<String>,
        password: &str,
        sender: ControlSender,
    ) -> Result<Arc<ClientEntry>, RegisterError> {
        let stored = self
            .db
            .load_server_auth()
            .await
            .map_err(RegisterError::DbError)?;
        match stored {
            Some(token) if token == password => {}
            _ => return Err(RegisterError::AuthFailed),
        }

        let mut entries = self.entries.write().await;
        // 内部路由名只需在在线表里唯一；用随机后缀避免同机多开/重连撞名。
        let name = loop {
            let candidate = format!(
                "{}#controller#{}",
                display_name,
                &uuid::Uuid::new_v4().to_string()[..8]
            );
            if !entries.contains_key(&candidate) {
                break candidate;
            }
        };
        let entry = Arc::new(ClientEntry {
            name: name.clone(),
            hostname: None,
            client_version,
            control_sender: sender,
            connected_at: Utc::now(),
            last_ping_micros: AtomicU64::new(0),
            active_connections: Mutex::new(HashMap::new()),
            agent_pending: Mutex::new(HashMap::new()),
            remote_caps: std::sync::Mutex::new(RemoteCaps::default()),
            update_transfer_active: std::sync::atomic::AtomicBool::new(false),
            controller_display_name: Some(display_name.to_string()),
        });
        entries.insert(name.clone(), entry.clone());
        debug!(display = display_name, route = %name, "controller registered");
        Ok(entry)
    }

    /// 按名称查询在线客户端。
    #[must_use]
    pub async fn get(&self, name: &str) -> Option<Arc<ClientEntry>> {
        self.entries.read().await.get(name).cloned()
    }

    /// 列出所有在线客户端（不含「仅控制端」连接）。
    #[must_use]
    pub async fn list_online(&self) -> Vec<Arc<ClientEntry>> {
        self.entries
            .read()
            .await
            .values()
            .filter(|entry| !entry.is_controller())
            .cloned()
            .collect()
    }

    /// 列出所有在线连接（含「仅控制端」连接），供可远程列表广播使用。
    #[must_use]
    pub async fn list_all_online(&self) -> Vec<Arc<ClientEntry>> {
        self.entries.read().await.values().cloned().collect()
    }

    /// 列出「可被远程控制」的在线客户端：已开启被控且版本支持远程控制。
    #[must_use]
    pub async fn list_remote_peers(&self) -> Vec<Arc<ClientEntry>> {
        self.entries
            .read()
            .await
            .values()
            .filter(|entry| {
                !entry.is_controller()
                    && client_supports_remote(entry.client_version.as_deref())
                    && entry.remote_caps().enabled
            })
            .cloned()
            .collect()
    }

    /// 返回指定客户端的远程控制能力快照；客户端离线返回 `None`。
    #[must_use]
    pub async fn remote_caps_of(&self, name: &str) -> Option<RemoteCaps> {
        self.get(name).await.map(|entry| entry.remote_caps())
    }

    /// Drop a client entry from the registry and send `Disconnect { reason }`
    /// on its control channel. Best-effort: if the channel is already closed
    /// the send silently fails.
    pub async fn disconnect(&self, name: &str, reason: &str) {
        let removed = self.entries.write().await.remove(name);
        if let Some(entry) = removed {
            let reason = reason.to_string();
            let sender = entry.control_sender.clone();
            let _ = sender.send(ControlMessage::Disconnect { reason }).await;
            debug!("client '{}' disconnected", name);
        } else {
            warn!("disconnect() called for unknown client '{}'", name);
        }
    }

    /// 注册表里当前的条目是否**就是** `entry`（同一份 `Arc`）。
    ///
    /// 用于连接收尾的所有权守卫：同名重连会替换注册表条目，旧连接晚到的清理
    /// 必须先确认自己仍是当前条目，否则会把新连接误伤。
    #[must_use]
    pub async fn is_current(&self, entry: &Arc<ClientEntry>) -> bool {
        self.entries
            .read()
            .await
            .get(&entry.name)
            .is_some_and(|cur| Arc::ptr_eq(cur, entry))
    }

    /// 仅当注册表里仍是 `entry` 时才摘除并下发 `Disconnect { reason }`；已被同名
    /// 新连接替换时**不动**新条目，返回 `false`。
    ///
    /// 写锁与发送分成两段：先摘除、释放写锁，再 `await` 发送，避免持锁等待一个
    /// 容量未知的控制通道。
    pub async fn disconnect_entry(&self, entry: &Arc<ClientEntry>, reason: &str) -> bool {
        let removed = {
            let mut entries = self.entries.write().await;
            let is_current = entries
                .get(&entry.name)
                .is_some_and(|cur| Arc::ptr_eq(cur, entry));
            if is_current {
                entries.remove(&entry.name);
            }
            is_current
        };
        if !removed {
            return false;
        }
        let _ = entry
            .control_sender
            .send(ControlMessage::Disconnect {
                reason: reason.to_string(),
            })
            .await;
        debug!("client '{}' disconnected", entry.name);
        true
    }

    /// 返回底层数据库句柄。
    #[must_use]
    pub fn db(&self) -> &Database {
        &self.db
    }

    /// Initiate a tunneled dial from a specific client to `target_addr`.
    /// Returns a duplex stream ready for the reverse-proxy handler to read/write.
    /// Fails if the client is offline or the client's dial fails within 5 s.
    ///
    /// # Errors
    /// - `NotConnected` — client is not online
    /// - `BrokenPipe` — control channel closed while sending OpenTunnel
    /// - `TimedOut` — client did not respond within 5 seconds
    /// - `ConnectionRefused` — client's dial to target_addr failed
    pub async fn open_tunnel(
        &self,
        client_name: &str,
        target_addr: &str,
    ) -> std::io::Result<crate::control_plane::tunnel_stream::ClientTunnelStream> {
        use std::io::{Error, ErrorKind};

        let entry = self.get(client_name).await.ok_or_else(|| {
            Error::new(
                ErrorKind::NotConnected,
                format!("client '{client_name}' offline"),
            )
        })?;

        // Random cid; collision is astronomically unlikely for u64.
        let cid: u64 = rand::random();

        let (inbound_tx, inbound_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
        let (open_tx, open_rx) = tokio::sync::oneshot::channel();
        {
            let mut conns = entry.active_connections.lock().await;
            conns.insert(
                cid,
                ActiveTunnelConnection {
                    inbound: inbound_tx,
                    open_result: Some(open_tx),
                },
            );
        }

        // Send OpenTunnel
        entry
            .control_sender
            .send(ControlMessage::OpenTunnel {
                connection_id: cid,
                target_addr: target_addr.to_string(),
            })
            .await
            .map_err(|_| Error::new(ErrorKind::BrokenPipe, "control channel closed"))?;

        // Await result with 5s timeout
        let outcome = tokio::time::timeout(OPEN_TUNNEL_TIMEOUT, open_rx).await;

        // Handle timeout separately (needs async cleanup)
        let outcome = match outcome {
            Ok(inner) => inner,
            Err(_elapsed) => {
                // Clean up connection entry on timeout
                let mut conns = entry.active_connections.lock().await;
                conns.remove(&cid);
                return Err(Error::new(
                    ErrorKind::TimedOut,
                    "OpenTunnel timed out after 5s",
                ));
            }
        };

        // Handle oneshot cancellation
        let Ok(outcome) = outcome else {
            return Err(Error::new(
                ErrorKind::BrokenPipe,
                "open_result channel dropped",
            ));
        };

        match outcome {
            TunnelOpenOutcome::Ok => {
                let stream = crate::control_plane::tunnel_stream::ClientTunnelStream::new(
                    cid,
                    entry.control_sender.clone(),
                    inbound_rx,
                );
                // 挂上统计：tunnel 打开计数 + 后续双向流量按 client_name 累计
                let stream = match &self.stats_collector {
                    Some(collector) => stream.with_stats(collector.clone(), client_name),
                    None => stream,
                };
                Ok(stream)
            }
            TunnelOpenOutcome::Failed(err) => {
                // Clean up connection entry on failure
                let mut conns = entry.active_connections.lock().await;
                conns.remove(&cid);
                Err(Error::new(
                    ErrorKind::ConnectionRefused,
                    format!("client dial failed: {err}"),
                ))
            }
        }
    }

    /// Execute an agent command on a client over the control channel.
    ///
    /// `request_id` 由调用方（`AgentState::inflight_begin`）预生成，供 WS cancel
    /// 分支经 `send_agent_cancel` 下发真取消；本方法不再内部生成。
    ///
    /// # Errors
    /// - `NotConnected` — client offline
    /// - `BrokenPipe` — control channel closed while sending
    /// - `TimedOut` — no response within `timeout`
    // 显式 request_id + 7 个字段：每个参数语义单一，拆 struct 反而绕（brief 指定签名）。
    #[allow(clippy::too_many_arguments)]
    pub async fn agent_exec(
        &self,
        client_name: &str,
        request_id: &str,
        session_id: &str,
        root_path: &str,
        docker_container: Option<&str>,
        command: rust_tunnel_common::AgentCommand,
        timeout: std::time::Duration,
    ) -> std::io::Result<rust_tunnel_common::AgentResult> {
        use std::io::{Error, ErrorKind};

        let entry = self.get(client_name).await.ok_or_else(|| {
            Error::new(
                ErrorKind::NotConnected,
                format!("client '{client_name}' offline"),
            )
        })?;

        let request_id = request_id.to_string();
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = entry.agent_pending.lock().await;
            pending.insert(request_id.clone(), tx);
        }

        let send_result = entry
            .control_sender
            .send(ControlMessage::AgentExecRequest {
                session_id: session_id.to_string(),
                request_id: request_id.clone(),
                root_path: root_path.to_string(),
                docker_container: docker_container.map(str::to_string),
                command,
            })
            .await;
        if send_result.is_err() {
            entry.agent_pending.lock().await.remove(&request_id);
            return Err(Error::new(ErrorKind::BrokenPipe, "control channel closed"));
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(_)) => {
                // rx 被 drop（调用方取消/断连）：清理 pending 防泄漏，结果不可达。
                entry.agent_pending.lock().await.remove(&request_id);
                Err(Error::new(
                    ErrorKind::BrokenPipe,
                    "response channel dropped",
                ))
            }
            Err(_) => {
                entry.agent_pending.lock().await.remove(&request_id);
                // 尽力取消：客户端仍在跑的命令经 AgentExecCancel 真杀（shell/search），
                // 防超时后内网侧遗留孤儿进程。仅对支持 cancel 的客户端（≥0.4.0）
                // 下发——老客户端收到未知 bincode 变体会反序列化失败断开控制连接
                // （见 runner::client_supports_cancel）。客户端离线时返回 false 无害。
                if client_supports_cancel(entry.client_version.as_deref()) {
                    self.send_agent_cancel(client_name, &request_id).await;
                }
                Err(Error::new(ErrorKind::TimedOut, "agent exec timed out"))
            }
        }
    }

    /// 将客户端回传的 `AgentExecResponse` 路由给等待方。
    pub async fn deliver_agent_response(
        &self,
        client_name: &str,
        request_id: &str,
        result: rust_tunnel_common::AgentResult,
    ) {
        if let Some(entry) = self.get(client_name).await {
            let tx = entry.agent_pending.lock().await.remove(request_id);
            if let Some(tx) = tx {
                let _ = tx.send(result);
            } else {
                debug!("agent response for unknown request_id {}", request_id);
            }
        }
    }

    /// 向客户端下发 `AgentExecCancel`。**调用方必须先用 `client_supports_cancel`
    /// 判定版本**；本方法只负责发送，客户端离线时静默返回 false。
    pub async fn send_agent_cancel(&self, client_name: &str, request_id: &str) -> bool {
        self.send_control(
            client_name,
            ControlMessage::AgentExecCancel {
                request_id: request_id.to_string(),
            },
        )
        .await
    }

    /// 向客户端下发任意控制消息（best-effort）。客户端离线返回 false，
    /// send 失败（控制通道关闭）返回 false。
    pub async fn send_control(&self, client_name: &str, msg: ControlMessage) -> bool {
        let Some(entry) = self.get(client_name).await else {
            return false;
        };
        entry.control_sender.send(msg).await.is_ok()
    }

    /// 发送控制消息并等待以 session_id 匹配的响应（AgentSpawnResponse/AgentLlmProxyReady）。
    ///
    /// # Errors
    /// - `NotConnected` — client offline
    /// - `BrokenPipe` — control channel closed while sending / responder dropped
    /// - `TimedOut` — no response within `timeout`
    pub async fn spawn_negotiate(
        &self,
        client_name: &str,
        session_id: &str,
        request: ControlMessage,
        timeout: Duration,
    ) -> std::io::Result<ControlMessage> {
        use std::io::{Error, ErrorKind};

        let entry = self.get(client_name).await.ok_or_else(|| {
            Error::new(
                ErrorKind::NotConnected,
                format!("client '{client_name}' offline"),
            )
        })?;
        let (tx, rx) = oneshot::channel();
        self.spawn_pending
            .lock()
            .await
            .insert(session_id.to_string(), tx);
        // send 同样受 timeout 约束：控制通道消费端（TLS 写出）卡住时 mpsc
        // 会满，无超时的 send 会无限挂起，绕过协商护栏让 spawn 流水线停滞
        // （wait_ready 侧只能看到泛化的「spawn 仍在进行」）。
        let send_result = tokio::time::timeout(timeout, entry.control_sender.send(request)).await;
        match send_result {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                self.spawn_pending.lock().await.remove(session_id);
                return Err(Error::new(ErrorKind::BrokenPipe, "control channel closed"));
            }
            Err(_) => {
                self.spawn_pending.lock().await.remove(session_id);
                return Err(Error::new(ErrorKind::TimedOut, "control channel congested"));
            }
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(msg)) => Ok(msg),
            Ok(Err(_)) => {
                // rx 被 drop（调用方取消/断连）：清理 pending 防泄漏，结果不可达。
                self.spawn_pending.lock().await.remove(session_id);
                Err(Error::new(ErrorKind::BrokenPipe, "responder dropped"))
            }
            Err(_) => {
                self.spawn_pending.lock().await.remove(session_id);
                Err(Error::new(ErrorKind::TimedOut, "spawn negotiate timeout"))
            }
        }
    }

    /// 控制面收到 AgentSpawnResponse/AgentLlmProxyReady 时调用，完成配对。
    /// 返回是否找到挂起的等待者（未知 session_id = 已超时/取消，静默忽略）。
    pub async fn resolve_spawn_pending(&self, session_id: &str, msg: ControlMessage) -> bool {
        if let Some(tx) = self.spawn_pending.lock().await.remove(session_id) {
            let _ = tx.send(msg);
            true
        } else {
            false
        }
    }
}

/// agent crate 的依赖倒置接缝：`AgentState`/`AgentSpawner` 消费
/// `Arc<dyn TunnelExecutor>`，此处用 `ClientRegistry` 适配实现。
#[async_trait::async_trait]
impl crate::agent::TunnelExecutor for ClientRegistry {
    async fn client_handle(&self, client_id: &str) -> Option<crate::agent::ClientHandle> {
        self.get(client_id)
            .await
            .map(|entry| crate::agent::ClientHandle {
                client_version: entry.client_version.clone(),
                control_sender: entry.control_sender.clone(),
            })
    }

    async fn spawn_negotiate(
        &self,
        client_id: &str,
        session_id: &str,
        request: ControlMessage,
        timeout: Duration,
    ) -> std::io::Result<ControlMessage> {
        Self::spawn_negotiate(self, client_id, session_id, request, timeout).await
    }

    async fn agent_exec(
        &self,
        client_id: &str,
        request_id: &str,
        session_id: &str,
        root_path: &str,
        docker_container: Option<&str>,
        command: rust_tunnel_common::AgentCommand,
        timeout: Duration,
    ) -> std::io::Result<rust_tunnel_common::AgentResult> {
        Self::agent_exec(
            self,
            client_id,
            request_id,
            session_id,
            root_path,
            docker_container,
            command,
            timeout,
        )
        .await
    }

    async fn send_agent_cancel(&self, client_id: &str, request_id: &str) -> bool {
        Self::send_agent_cancel(self, client_id, request_id).await
    }

    async fn send_control(&self, client_id: &str, msg: ControlMessage) -> bool {
        Self::send_control(self, client_id, msg).await
    }

    async fn open_tunnel(
        &self,
        client_id: &str,
        target_addr: &str,
    ) -> std::io::Result<crate::agent::TunnelByteStream> {
        let stream = Self::open_tunnel(self, client_id, target_addr).await?;
        Ok(Box::pin(stream))
    }
}

#[async_trait::async_trait]
impl rust_tunnel_protocols::TunnelOpener for ClientRegistry {
    async fn open_tunnel(
        &self,
        client_name: &str,
        target_addr: &str,
    ) -> std::io::Result<rust_tunnel_protocols::reverse_proxy::connector::BoxedStream> {
        let stream = ClientRegistry::open_tunnel(self, client_name, target_addr).await?;
        Ok(Box::new(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_tunnel_common::ControlMessage;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn test_register_first_time_success() {
        let db = Database::new(":memory:").await.unwrap();
        db.save_server_auth("secret").await.unwrap();
        let registry = ClientRegistry::new(db);

        let (tx, _rx) = mpsc::channel(32);
        let entry = registry
            .register(
                "home-nas",
                Some("nas.local".into()),
                Some("0.4.0".into()),
                "secret",
                tx,
            )
            .await
            .expect("register should succeed");
        assert_eq!(entry.name, "home-nas");
        assert_eq!(entry.hostname.as_deref(), Some("nas.local"));
        assert_eq!(entry.client_version.as_deref(), Some("0.4.0"));

        let online = registry.list_online().await;
        assert_eq!(online.len(), 1);
    }

    #[tokio::test]
    async fn test_register_wrong_password() {
        let db = Database::new(":memory:").await.unwrap();
        db.save_server_auth("secret").await.unwrap();
        let registry = ClientRegistry::new(db);

        let (tx, _rx) = mpsc::channel(32);
        let err = registry
            .register("home-nas", None, None, "wrong", tx)
            .await
            .expect_err("wrong password should fail");
        assert!(matches!(err, RegisterError::AuthFailed));
    }

    #[tokio::test]
    async fn test_register_no_stored_token_rejects() {
        // server_auth row absent → AuthFailed regardless of what client sends
        let db = Database::new(":memory:").await.unwrap();
        let registry = ClientRegistry::new(db);
        let (tx, _rx) = mpsc::channel(32);
        let err = registry
            .register("x", None, None, "anything", tx)
            .await
            .expect_err("no token → AuthFailed");
        assert!(matches!(err, RegisterError::AuthFailed));
    }

    #[tokio::test]
    async fn test_register_duplicate_kicks_old() {
        let db = Database::new(":memory:").await.unwrap();
        db.save_server_auth("secret").await.unwrap();
        let registry = ClientRegistry::new(db);

        let (tx1, mut rx1) = mpsc::channel(32);
        registry
            .register("home-nas", None, None, "secret", tx1)
            .await
            .unwrap();

        let (tx2, _rx2) = mpsc::channel(32);
        registry
            .register("home-nas", None, None, "secret", tx2)
            .await
            .unwrap();

        let received = tokio::time::timeout(std::time::Duration::from_millis(500), rx1.recv())
            .await
            .expect("timed out waiting for Disconnect on old sender")
            .expect("channel closed");
        match received {
            ControlMessage::Disconnect { reason } => assert_eq!(reason, "replaced"),
            other => panic!("expected Disconnect, got {other:?}"),
        }

        assert_eq!(registry.list_online().await.len(), 1);
    }

    #[tokio::test]
    async fn test_disconnect_removes_entry() {
        let db = Database::new(":memory:").await.unwrap();
        db.save_server_auth("secret").await.unwrap();
        let registry = ClientRegistry::new(db);

        let (tx, mut rx) = mpsc::channel(32);
        registry
            .register("home-nas", None, None, "secret", tx)
            .await
            .unwrap();
        registry.disconnect("home-nas", "kicked").await;

        let received = tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv())
            .await
            .expect("timed out")
            .expect("channel closed");
        match received {
            ControlMessage::Disconnect { reason } => assert_eq!(reason, "kicked"),
            _ => panic!("wrong message"),
        }
        assert!(registry.get("home-nas").await.is_none());
    }

    #[tokio::test]
    async fn test_disconnect_entry_does_not_touch_replaced_connection() {
        let db = Database::new(":memory:").await.unwrap();
        db.save_server_auth("secret").await.unwrap();
        let registry = ClientRegistry::new(db);

        let (tx1, _rx1) = mpsc::channel(32);
        let old = registry
            .register("home-nas", None, None, "secret", tx1)
            .await
            .unwrap();

        // 同名重连：注册表里换成新条目，旧连接此刻已经过期。
        let (tx2, mut rx2) = mpsc::channel(32);
        let new = registry
            .register("home-nas", None, None, "secret", tx2)
            .await
            .unwrap();

        assert!(!registry.is_current(&old).await);
        assert!(registry.is_current(&new).await);

        // 旧连接晚到的收尾：既不能摘掉新条目，也不能踢掉新连接。
        assert!(!registry.disconnect_entry(&old, "connection closed").await);
        assert!(registry.is_current(&new).await);
        assert_eq!(registry.list_online().await.len(), 1);
        assert!(matches!(
            rx2.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        // 新连接自己的收尾照常生效。
        assert!(registry.disconnect_entry(&new, "connection closed").await);
        assert!(!registry.is_current(&new).await);
        assert!(registry.list_online().await.is_empty());
        let received = tokio::time::timeout(std::time::Duration::from_millis(500), rx2.recv())
            .await
            .expect("timed out waiting for Disconnect on new sender")
            .expect("channel closed");
        match received {
            ControlMessage::Disconnect { reason } => assert_eq!(reason, "connection closed"),
            other => panic!("expected Disconnect, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_disconnect_unknown_client_is_noop() {
        let db = Database::new(":memory:").await.unwrap();
        let registry = ClientRegistry::new(db);
        // should not panic
        registry.disconnect("ghost", "kicked").await;
        assert!(registry.get("ghost").await.is_none());
    }

    #[tokio::test]
    async fn test_agent_exec_offline_client() {
        let db = Database::new(":memory:").await.unwrap();
        let registry = ClientRegistry::new(db);
        let result = registry
            .agent_exec(
                "ghost",
                "req-x",
                "sess",
                "/workspace",
                None,
                rust_tunnel_common::AgentCommand::GitStatus,
                std::time::Duration::from_secs(1),
            )
            .await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::NotConnected);
    }

    #[tokio::test]
    async fn test_agent_exec_roundtrip() {
        let db = Database::new(":memory:").await.unwrap();
        db.save_server_auth("secret").await.unwrap();
        let registry = ClientRegistry::new(db);

        let (tx, mut rx) = mpsc::channel(32);
        registry
            .register("nas", None, None, "secret", tx)
            .await
            .unwrap();

        // 模拟客户端：收到 AgentExecRequest 后回 Response
        let registry2 = registry.clone();
        tokio::spawn(async move {
            let msg = rx.recv().await.unwrap();
            match msg {
                ControlMessage::AgentExecRequest {
                    session_id,
                    request_id,
                    root_path,
                    docker_container,
                    ..
                } => {
                    assert_eq!(root_path, "/workspace");
                    assert_eq!(docker_container.as_deref(), Some("dev-ctr"));
                    // request_id 由调用方预生成并显式传入，模拟客户端应原样收到
                    assert_eq!(request_id, "req-test-1");
                    registry2
                        .deliver_agent_response(
                            "nas",
                            &request_id,
                            rust_tunnel_common::AgentResult::Success,
                        )
                        .await;
                    let _ = session_id;
                }
                other => panic!("expected AgentExecRequest, got {other:?}"),
            }
        });

        let result = registry
            .agent_exec(
                "nas",
                "req-test-1",
                "sess",
                "/workspace",
                Some("dev-ctr"),
                rust_tunnel_common::AgentCommand::GitPush,
                std::time::Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert!(matches!(result, rust_tunnel_common::AgentResult::Success));
    }

    #[tokio::test]
    async fn test_agent_exec_timeout() {
        let db = Database::new(":memory:").await.unwrap();
        db.save_server_auth("secret").await.unwrap();
        let registry = ClientRegistry::new(db);

        let (tx, _rx) = mpsc::channel(32); // 无人消费 → 永远等不到响应
        registry
            .register("nas", None, None, "secret", tx)
            .await
            .unwrap();

        let result = registry
            .agent_exec(
                "nas",
                "req-x",
                "sess",
                "/workspace",
                None,
                rust_tunnel_common::AgentCommand::GitPush,
                std::time::Duration::from_millis(100),
            )
            .await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn test_agent_exec_timeout_sends_cancel() {
        // 超时后必须下发 AgentExecCancel（尽力取消，防内网孤儿进程）：
        // 模拟在线但永不回 AgentExecResponse 的客户端。
        let db = Database::new(":memory:").await.unwrap();
        db.save_server_auth("secret").await.unwrap();
        let registry = ClientRegistry::new(db);

        let (tx, mut rx) = mpsc::channel(32);
        registry
            .register("nas", None, Some("0.4.0".into()), "secret", tx)
            .await
            .unwrap();

        // 客户端侧消费线程：收到 AgentExecRequest 后不回响应，直到收到 cancel。
        let client = tokio::spawn(async move {
            let mut seen_request = None;
            let mut seen_cancel = None;
            while let Some(msg) = rx.recv().await {
                match msg {
                    ControlMessage::AgentExecRequest { request_id, .. } => {
                        seen_request = Some(request_id);
                    }
                    ControlMessage::AgentExecCancel { request_id } => {
                        seen_cancel = Some(request_id);
                        break;
                    }
                    other => panic!("unexpected message: {other:?}"),
                }
            }
            (seen_request, seen_cancel)
        });

        let result = registry
            .agent_exec(
                "nas",
                "req-cancel-x",
                "sess",
                "/workspace",
                None,
                rust_tunnel_common::AgentCommand::GitPush,
                std::time::Duration::from_millis(100),
            )
            .await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);

        let (seen_request, seen_cancel) =
            tokio::time::timeout(std::time::Duration::from_secs(2), client)
                .await
                .expect("client task timed out")
                .expect("client task panicked");
        assert_eq!(seen_request.as_deref(), Some("req-cancel-x"));
        assert_eq!(seen_cancel.as_deref(), Some("req-cancel-x"));
    }

    #[tokio::test]
    async fn test_agent_exec_timeout_skips_cancel_for_old_client() {
        // 老客户端（<0.4.0）不支持 AgentExecCancel：超时只返回 TimedOut，
        // 不下发 cancel（避免老客户端收到未知 bincode 变体断开控制连接）。
        let db = Database::new(":memory:").await.unwrap();
        db.save_server_auth("secret").await.unwrap();
        let registry = ClientRegistry::new(db);

        let (tx, mut rx) = mpsc::channel(32);
        registry
            .register("nas", None, Some("0.3.9".into()), "secret", tx)
            .await
            .unwrap();

        // 客户端侧消费线程：收到 AgentExecRequest 后不回响应，收集 200ms 内的
        // 全部消息（应只有 request，无 cancel）。
        let client = tokio::spawn(async move {
            let mut seen_request = None;
            let mut got_cancel = false;
            tokio::time::timeout(std::time::Duration::from_millis(200), async {
                while let Some(msg) = rx.recv().await {
                    match msg {
                        ControlMessage::AgentExecRequest { request_id, .. } => {
                            seen_request = Some(request_id);
                        }
                        ControlMessage::AgentExecCancel { .. } => {
                            got_cancel = true;
                            break;
                        }
                        other => panic!("unexpected message: {other:?}"),
                    }
                }
            })
            .await
            .ok(); // 无更多消息即超时返回，属预期
            (seen_request, got_cancel)
        });

        let result = registry
            .agent_exec(
                "nas",
                "req-old",
                "sess",
                "/workspace",
                None,
                rust_tunnel_common::AgentCommand::GitPush,
                std::time::Duration::from_millis(100),
            )
            .await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);

        let (seen_request, got_cancel) =
            tokio::time::timeout(std::time::Duration::from_secs(2), client)
                .await
                .expect("client task timed out")
                .expect("client task panicked");
        assert_eq!(seen_request.as_deref(), Some("req-old"));
        assert!(!got_cancel, "old client must not receive AgentExecCancel");
    }

    #[tokio::test]
    async fn test_spawn_negotiate_offline_client() {
        let db = Database::new(":memory:").await.unwrap();
        let registry = ClientRegistry::new(db);
        let result = registry
            .spawn_negotiate(
                "ghost",
                "sess-1",
                ControlMessage::AgentLlmProxyStart {
                    session_id: "sess-1".into(),
                },
                std::time::Duration::from_secs(1),
            )
            .await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::NotConnected);
    }

    #[tokio::test]
    async fn test_spawn_negotiate_roundtrip() {
        let db = Database::new(":memory:").await.unwrap();
        db.save_server_auth("secret").await.unwrap();
        let registry = ClientRegistry::new(db);

        let (tx, mut rx) = mpsc::channel(32);
        registry
            .register("nas", None, None, "secret", tx)
            .await
            .unwrap();

        // 模拟客户端：收到 AgentSpawnRequest 后回 AgentSpawnResponse
        let registry2 = registry.clone();
        tokio::spawn(async move {
            let msg = rx.recv().await.unwrap();
            match msg {
                ControlMessage::AgentSpawnRequest {
                    session_id,
                    command,
                    ..
                } => {
                    assert_eq!(session_id, "sess-1");
                    assert_eq!(command, "gemini");
                    let sid = session_id.clone();
                    registry2
                        .resolve_spawn_pending(
                            &sid,
                            ControlMessage::AgentSpawnResponse {
                                session_id,
                                success: true,
                                error: None,
                            },
                        )
                        .await;
                }
                other => panic!("expected AgentSpawnRequest, got {other:?}"),
            }
        });

        let resp = registry
            .spawn_negotiate(
                "nas",
                "sess-1",
                ControlMessage::AgentSpawnRequest {
                    session_id: "sess-1".into(),
                    command: "gemini".into(),
                    args: vec!["--experimental-acp".into()],
                    env: vec![("OPENAI_BASE_URL".into(), "http://127.0.0.1:1/v1".into())],
                    cwd: Some("/workspace".into()),
                },
                std::time::Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert!(matches!(
            resp,
            ControlMessage::AgentSpawnResponse { success: true, .. }
        ));
    }

    #[tokio::test]
    async fn test_spawn_negotiate_timeout() {
        let db = Database::new(":memory:").await.unwrap();
        db.save_server_auth("secret").await.unwrap();
        let registry = ClientRegistry::new(db);

        let (tx, _rx) = mpsc::channel(32); // 无人消费 → 永远等不到响应
        registry
            .register("nas", None, None, "secret", tx)
            .await
            .unwrap();

        let result = registry
            .spawn_negotiate(
                "nas",
                "sess-1",
                ControlMessage::AgentLlmProxyStart {
                    session_id: "sess-1".into(),
                },
                std::time::Duration::from_millis(100),
            )
            .await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    }

    /// 「仅控制端」注册：不占用客户端名、不进在线客户端表、不踢同名真客户端，
    /// 但能被按内部路由名寻址，且给列表用的排除名是它登记的真实客户端名。
    #[tokio::test]
    async fn controller_registration_is_ephemeral_and_does_not_steal_identity() {
        let db = Database::new(":memory:").await.unwrap();
        db.save_server_auth("secret").await.unwrap();
        let registry = ClientRegistry::new(db);

        let (real_tx, _real_rx) = mpsc::channel(32);
        let real = registry
            .register(
                "nas",
                None,
                Some("0.32.2".into()),
                "secret",
                real_tx.clone(),
            )
            .await
            .unwrap();

        let (ctl_tx, _ctl_rx) = mpsc::channel(32);
        let ctl = registry
            .register_controller("nas", Some("0.32.2".into()), "secret", ctl_tx)
            .await
            .expect("controller register should succeed");
        assert!(ctl.is_controller());
        assert_eq!(ctl.display_name(), "nas");
        assert_eq!(ctl.peer_list_exclude_name(), "nas");
        assert_ne!(ctl.name, "nas", "内部路由名不能占用真实客户端名");

        // 真客户端仍在在线表里；控制端不在在线客户端表里，但在广播目标列表里。
        let online = registry.list_online().await;
        assert_eq!(online.len(), 1);
        assert_eq!(online[0].name, "nas");
        assert_eq!(registry.list_all_online().await.len(), 2);
        // 原客户端条目未被踢掉替换。
        assert!(registry.is_current(&real).await);

        // 鉴权失败同样拒绝。
        let (bad_tx, _bad_rx) = mpsc::channel(32);
        let err = registry
            .register_controller("nas", None, "wrong", bad_tx)
            .await
            .expect_err("wrong password should fail");
        assert!(matches!(err, RegisterError::AuthFailed));
    }
}
