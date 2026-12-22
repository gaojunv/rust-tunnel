//! 按需会话网络配置：仅在远程会话尝试建立 / 进行期间申请路由器端口映射
//! （UPnP IGD / NAT-PMP / PCP）并登记 TCP 打洞端点，最后一个会话结束时立即撤销，
//! 避免常驻占用 / 暴露路由器映射与固定 TCP 端点。
//!
//! # 生命周期
//!
//! - 会话尝试（`establish` / `migrate`、收到远端 `PunchHole`）调用 [`SessionNetwork::acquire`]
//!   取得 [`SessionLease`]；首个租约触发配置，端口映射申请按 [`MAP_PORT_TIMEOUT`] 预算完成
//!   后才回复，使随后生成的候选列表（`PunchHoleRequest` / `PunchHoleSent`）能带上映射地址；
//! - 租约随会话数据流存活（见 [`SessionStream`]）：会话流丢弃（断开 / 建立失败 / 临时打洞窗口
//!   结束）即归还；最后一个租约归还时撤销映射（`DeletePortMapping` / NAT-PMP/PCP lifetime=0）
//!   并停止 TCP 端点登记；
//! - 传输取消（身份切换、重建传输）或进程退出时同样清理（进程退出另由 `mapped` 的 `atexit`
//!   钩子同步兜底）；
//! - 申请失败后在 [`MAP_RETRY_BACKOFF`] 内不再重试，避免无 UPnP 网关的网络每次会话都白等
//!   满预算；测试环境（`cfg!(test)`）不发起真实 SSDP/HTTP 探测，只维护租约计数。

use super::udp::{tcp_endpoint_register_loop, CandidateState};
use super::MAP_PORT_TIMEOUT;
use crate::mapped::{self, MappedPort};
use crate::transport::BoxDuplex;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// 映射申请失败后的重试冷却：避免无 UPnP 网关 / 网关无响应时每次会话尝试都白等满预算。
const MAP_RETRY_BACKOFF: Duration = Duration::from_secs(300);

/// 会话网络管理命令。
pub(super) enum Command {
    /// 申请一份租约；配置就绪（或确认不可用）后经 oneshot 回复。
    Acquire(oneshot::Sender<()>),
    /// 归还一份租约。
    Release,
}

/// 按需会话网络配置句柄（克隆共享同一份状态）。
#[derive(Clone)]
pub(super) struct SessionNetwork {
    /// 发往管理任务的命令通道。
    tx: mpsc::UnboundedSender<Command>,
}

impl SessionNetwork {
    /// 创建句柄与命令接收端（交由 [`session_network_task`] 消费）。
    pub(super) fn channel() -> (Self, mpsc::UnboundedReceiver<Command>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }

    /// 申请一份会话网络租约；返回时端口映射已就绪（或本次不可用），可直接参与候选交换。
    ///
    /// 取消安全性：等待回复期间 future 被丢弃时，管理任务会发现回复端已关闭并回滚这次计数。
    pub(super) async fn acquire(&self) -> Option<SessionLease> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx.send(Command::Acquire(reply_tx)).ok()?;
        reply_rx.await.ok()?;
        Some(SessionLease {
            tx: self.tx.clone(),
        })
    }
}

/// 一次会话对网络配置的持有租约；丢弃即归还，最后一个租约归还时撤销配置。
pub(super) struct SessionLease {
    /// 与管理任务之间的命令通道。
    tx: mpsc::UnboundedSender<Command>,
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Release);
    }
}

/// 携带会话网络租约的数据流：流随会话结束被丢弃时归还租约，最后一个会话结束时撤销配置。
pub(super) struct SessionStream {
    /// 内层双向字节流。
    inner: BoxDuplex,
    /// 会话网络租约。
    _lease: SessionLease,
}

impl AsyncRead for SessionStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for SessionStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut *self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.get_mut().inner).poll_shutdown(cx)
    }
}

/// 若租约存在则把 `stream` 包装成 [`SessionStream`]（会话结束时自动归还租约）。
pub(super) fn bind_lease(lease: &mut Option<SessionLease>, stream: BoxDuplex) -> BoxDuplex {
    match lease.take() {
        Some(lease) => Box::new(SessionStream {
            inner: stream,
            _lease: lease,
        }),
        None => stream,
    }
}

/// TCP 打洞端点登记目标（仅会话期间登记并保持连接，使路由器上的 TCP 映射只在会话期间存在）。
#[derive(Clone)]
pub(super) struct TcpEndpointTarget {
    /// 会合服务地址。
    pub(super) signal_server: SocketAddr,
    /// 本端客户端名。
    pub(super) self_name: String,
    /// 固定本地 TCP 端口。
    pub(super) local_port: u16,
}

/// 会话网络管理任务配置。
pub(super) struct SessionNetConfig {
    /// 被映射的本机 UDP 端口（主套接字）。
    pub(super) local_udp_port: u16,
    /// 候选状态（映射申请成功后写入 `mapped`，撤销时清空）。
    pub(super) candidate_state: Arc<CandidateState>,
    /// 是否真的发起路由器配置（测试置 `false`）。
    pub(super) enabled: bool,
    /// TCP 端点登记参数（未启用 TCP P2P 时为 `None`）。
    pub(super) tcp: Option<TcpEndpointTarget>,
    /// 传输生命周期取消令牌。
    pub(super) cancel: CancellationToken,
}

/// 会话期间运行的 TCP 端点登记任务。
struct TcpRegistration {
    /// 登记保活任务句柄。
    handle: JoinHandle<()>,
    /// 停止信号。
    cancel: CancellationToken,
}

/// 会话网络管理任务：串行处理租约增减。
///
/// 持有计数从 0→1 时启动 TCP 端点登记并在需要时申请路由器映射；最后一个租约归还（1→0）
/// 或传输取消时撤销映射、停止 TCP 登记。
pub(super) async fn session_network_task(
    cfg: SessionNetConfig,
    mut rx: mpsc::UnboundedReceiver<Command>,
) {
    let mut holders: usize = 0;
    let mut mapped: Option<MappedPort> = None;
    let mut last_fail: Option<Instant> = None;
    let mut tcp: Option<TcpRegistration> = None;
    loop {
        let cmd = tokio::select! {
            biased;
            () = cfg.cancel.cancelled() => break,
            cmd = rx.recv() => cmd,
        };
        match cmd {
            Some(Command::Acquire(reply)) => {
                holders += 1;
                if holders == 1 {
                    tcp = spawn_tcp_registration(&cfg);
                }
                if mapped.is_none() && should_attempt_mapping(&cfg, last_fail) {
                    let attempt = tokio::select! {
                        biased;
                        () = cfg.cancel.cancelled() => break,
                        mapped = mapped::map_udp_port(cfg.local_udp_port, MAP_PORT_TIMEOUT) => mapped,
                    };
                    if let Some(port) = attempt {
                        if let Ok(mut guard) = cfg.candidate_state.mapped.lock() {
                            *guard = Some(port.external);
                        }
                        debug!(
                            external = %port.external,
                            local_port = port.local_port,
                            "会话开始：路由器端口映射已按需建立"
                        );
                        mapped = Some(port);
                    } else {
                        last_fail = Some(Instant::now());
                        debug!("会话开始：路由器端口映射不可用，本次不加入映射候选");
                    }
                }
                if reply.send(()).is_err() {
                    // 等待方在配置就绪前已取消：回滚这份持有计数，必要时撤销刚建立的配置。
                    holders = holders.saturating_sub(1);
                    if holders == 0 {
                        release_mapping(&cfg.candidate_state, &mut mapped).await;
                        stop_tcp(&mut tcp);
                    }
                }
            }
            Some(Command::Release) => {
                holders = holders.saturating_sub(1);
                if holders == 0 {
                    release_mapping(&cfg.candidate_state, &mut mapped).await;
                    stop_tcp(&mut tcp);
                }
            }
            None => break,
        }
    }
    // 传输取消 / 通道关闭：撤销尚未清理的配置。
    release_mapping(&cfg.candidate_state, &mut mapped).await;
    stop_tcp(&mut tcp);
}

/// 当前是否值得发起一次映射申请（启用且不在失败冷却内）。
fn should_attempt_mapping(cfg: &SessionNetConfig, last_fail: Option<Instant>) -> bool {
    cfg.enabled && last_fail.is_none_or(|at| at.elapsed() >= MAP_RETRY_BACKOFF)
}

/// 启动会话期间的 TCP 端点登记任务（未启用 TCP P2P 时返回 `None`）。
fn spawn_tcp_registration(cfg: &SessionNetConfig) -> Option<TcpRegistration> {
    let target = cfg.tcp.as_ref()?;
    let cancel = cfg.cancel.child_token();
    let handle = tokio::spawn(tcp_endpoint_register_loop(
        target.signal_server,
        target.self_name.clone(),
        target.local_port,
        cancel.clone(),
    ));
    Some(TcpRegistration { handle, cancel })
}

/// 停止会话期间的 TCP 端点登记（关闭连接，路由器上的 TCP 映射随之失效）。
fn stop_tcp(tcp: &mut Option<TcpRegistration>) {
    if let Some(registration) = tcp.take() {
        registration.cancel.cancel();
        registration.handle.abort();
    }
}

/// 撤销路由器端口映射并清空候选状态里的映射地址。
async fn release_mapping(state: &CandidateState, mapped: &mut Option<MappedPort>) {
    let Some(port) = mapped.take() else {
        return;
    };
    if let Ok(mut guard) = state.mapped.lock() {
        *guard = None;
    }
    debug!(external = %port.external, local_port = port.local_port, "会话结束：撤销路由器端口映射");
    port.release().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn test_config(cancel: CancellationToken) -> SessionNetConfig {
        let candidate_state = Arc::new(CandidateState {
            host_v4: Vec::new(),
            v4_local_ports: Vec::new(),
            v4_public_ports: Vec::new(),
            v4_public_addrs: std::sync::Mutex::new(Vec::new()),
            v6_globals: Vec::new(),
            v6_udp_port: None,
            mapped: std::sync::Mutex::new(None),
        });
        SessionNetConfig {
            local_udp_port: 40000,
            candidate_state,
            enabled: false,
            tcp: None,
            cancel,
        }
    }

    fn spawn_net(cancel: CancellationToken) -> (SessionNetwork, tokio::task::JoinHandle<()>) {
        let (net, rx) = SessionNetwork::channel();
        let handle = tokio::spawn(session_network_task(test_config(cancel), rx));
        (net, handle)
    }

    #[tokio::test]
    async fn leases_are_shared_and_actor_survives_release() {
        let cancel = CancellationToken::new();
        let (net, _handle) = spawn_net(cancel);
        let first = net.acquire().await.expect("首个租约应成功");
        let second = net.acquire().await.expect("后续租约应复用配置");
        drop(first);
        drop(second);
        // 归还后仍可再次申请（管理任务没有因计数归零而退出）。
        let again = net.acquire().await.expect("租约归还后应可再次申请");
        drop(again);
    }

    #[tokio::test]
    async fn acquire_returns_none_after_transport_cancel() {
        let cancel = CancellationToken::new();
        let (net, handle) = spawn_net(cancel.clone());
        let lease = net.acquire().await.expect("取消前租约应成功");
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if net.acquire().await.is_none() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("传输取消后管理任务应退出并使申请返回 None");
        drop(lease);
        handle.await.expect("管理任务不应 panic");
    }

    #[tokio::test]
    async fn bind_lease_wraps_stream_and_delegates_io() {
        let cancel = CancellationToken::new();
        let (net, _handle) = spawn_net(cancel);
        let mut lease = net.acquire().await;
        let (client, mut peer) = tokio::io::duplex(64);
        let stream: BoxDuplex = Box::new(client);
        let mut wrapped = bind_lease(&mut lease, stream);
        assert!(lease.is_none(), "租约应已转交给数据流");
        wrapped.write_all(b"ping").await.expect("写入经包装流");
        let mut buf = [0u8; 4];
        peer.read_exact(&mut buf).await.expect("对端可读");
        assert_eq!(&buf, b"ping");
        drop(wrapped);
    }

    #[test]
    fn mapping_retry_respects_backoff_and_switch() {
        let cancel = CancellationToken::new();
        let mut cfg = test_config(cancel);
        assert!(!should_attempt_mapping(&cfg, None), "测试配置禁用映射");
        cfg.enabled = true;
        assert!(should_attempt_mapping(&cfg, None));
        assert!(!should_attempt_mapping(&cfg, Some(Instant::now())));
        let expired = Instant::now()
            .checked_sub(MAP_RETRY_BACKOFF + Duration::from_millis(1))
            .expect("系统运行时间应足以回拨冷却窗口");
        assert!(should_attempt_mapping(&cfg, Some(expired)));
    }
}
