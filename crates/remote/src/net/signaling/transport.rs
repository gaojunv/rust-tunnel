//! 客户端远程接入传输建立器：套接字/NAT 装配、直连与打洞竞速、会话内路径迁移。

use super::hello::exchange_migration_hello;
use super::session_net::{
    bind_lease, session_network_task, SessionLease, SessionNetConfig, SessionNetwork,
    TcpEndpointTarget,
};
use super::udp::{
    accept_task, bind_ipv6_endpoints, decode_candidates, discover_host_v4, network_fingerprint,
    probe_v4_sockets, tcp_p2p_enabled, udp_demux_task, udp_demux_v6_task,
    udp_sibling_demux_task, Candidate, CandidateState, PunchCandidates, PunchSignal, SocketPool,
};
use super::{
    encode_message, read_message, resolve, SignalingConfig, CLIENT_VERSION, DIRECT_CONNECT_TIMEOUT,
    DIRECT_SIGNAL_TIMEOUT, RELAY_DIRECT_GRACE, RELAY_HEAD_START, RELAY_WAIT, TCP_PUNCH_BUDGET,
    UDP_SOCKET_COUNT, V6_HEAD_START,
};
use crate::candidate::{self, add_predicted_targets, CandidateKind, CandidateProto, V6_SOCKET};
use crate::error::{RemoteError, RemoteResult};
use crate::nat::{NatCache, NatClass, NatProfile};
use crate::punch::PUNCH_BUDGET;
use crate::reliable::{self, DatagramRx, DatagramSender, ReliableStream};
use crate::tcp_punch::TcpPuncher;
use crate::transport::{
    EstablishRequest, EstablishedStream, MigrateRequest, Role, TransportEstablisher, TransportPath,
};
use async_trait::async_trait;
use futures_util::stream::{FuturesUnordered, StreamExt};
use rust_tunnel_remote_access::addr;
use rust_tunnel_remote_access::proto::punch_hole_response;
use rust_tunnel_remote_access::proto::rendezvous_message::Union;
use rust_tunnel_remote_access::proto::{PunchHoleRequest, RendezvousMessage, RequestRelay};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tokio::time::{timeout, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

/// 远程接入 客户端传输建立器。
pub struct RemoteAccessTransport {
    /// 配置。
    cfg: SignalingConfig,
    /// signal_server 主端口地址（TCP 信令 + UDP 心跳）。
    signal_server: SocketAddr,
    /// relay_server 中继地址。
    relay_addr: SocketAddr,
    /// 本端直连监听地址（IPv4，同内网优化用）。
    direct_addr: SocketAddr,
    /// 本端直连监听的 IPv6 地址（系统支持 IPv6 且找到可用本机地址时才有）。
    direct_addr_v6: Option<SocketAddr>,
    /// 多套接字 UDP 池（IPv4 主 + 兄弟套接字、可选 IPv6 套接字，各自带打洞路由表）。
    pool: Arc<SocketPool>,
    /// 本端 UDP 套接字的**本地**端口（主套接字；NAT 探测失败时兜底填进 `PunchHoleRequest.udp_port`）。
    local_udp_port: u16,
    /// 对外宣告的 IPv6 P2P 候选（全局单播 IPv6 + v6 UDP 本地端口）。
    ///
    /// 中继服务端只有 IPv4 公网，观测不到本端的 IPv6 源地址；因此 IPv6 候选由本端
    /// 经 `socket_addr_v6` 自报，服务端只做透传（见 `crates/remote-access/src/rendezvous.rs`）。
    pub(super) p2p_v6_addr: Option<SocketAddr>,
    /// 服务端观测到的**公网** UDP 源端口（0 = 尚无样本）。构造期探测初值，之后由 demux
    /// 周期刷新（见 [`super::PUBLIC_PORT_REFRESH_INTERVAL`]）。见 [`Self::udp_port_for_peer`]。
    public_udp_port: Arc<AtomicU16>,
    /// 本端 NAT 类型（`new()` 里预判一次；仅作日志/提示，**不再作为打洞否决门禁**）。
    nat_class: NatClass,
    /// 本端 NAT 画像（映射行为 + 多套接字可预测性；作排序/端口预测提示）。
    nat_profile: NatProfile,
    /// 本机网络指纹（host IPv4 哈希），用于把打洞失败缓存限定在当前网络。
    network_fp: u64,
    /// 打洞失败缓存（键 = `对端@网络指纹`；冷却内抑制，过期恢复，不再永久否决）。
    nat_cache: NatCache,
    /// 本端候选状态（多套接字观测、host、IPv6、UPnP/PCP 映射）。
    pub(super) candidate_state: Arc<CandidateState>,
    /// TCP P2P 同时打开端点（实验能力；绑定失败或禁用时为 None）。
    tcp_puncher: Option<Arc<TcpPuncher>>,
    /// 按需会话网络配置句柄（端口映射 / TCP 端点登记仅在会话尝试或进行期间武装）。
    session_net: SessionNetwork,
    /// 服务端经 UDP 推送的消息队列。
    pushes: Mutex<mpsc::UnboundedReceiver<RendezvousMessage>>,
    /// 直连接入的流队列（IPv4/IPv6 两个监听共用）。
    direct_rx: Mutex<mpsc::UnboundedReceiver<TcpStream>>,
    /// 关闭信号。
    cancel: CancellationToken,
    /// 后台 demux 任务（主套接字：UDP 心跳 + 推送处理 + 打洞数据报分发）。
    _registration: JoinHandle<()>,
    /// 兄弟 IPv4 套接字的打洞数据报分发任务。
    _sibling_tasks: Vec<JoinHandle<()>>,
    /// IPv6 打洞数据报分发任务（仅 IPv6 UDP 套接字存在时）。
    _registration_v6: Option<JoinHandle<()>>,
    /// 按需会话网络配置管理任务（租约计数 → 映射申请/撤销 + TCP 端点登记启停）。
    _session_net: JoinHandle<()>,
    /// 后台直连接受任务（IPv4）。
    _acceptor: JoinHandle<()>,
    /// 后台直连接受任务（IPv6）。
    _acceptor_v6: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for RemoteAccessTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteAccessTransport")
            .field("self_name", &self.cfg.self_name)
            .field("signal_server", &self.signal_server)
            .field("relay", &self.relay_addr)
            .field("direct", &self.direct_addr)
            .field("direct_v6", &self.direct_addr_v6)
            .field("p2p_v6", &self.p2p_v6_addr)
            .finish_non_exhaustive()
    }
}

impl Drop for RemoteAccessTransport {
    fn drop(&mut self) {
        // 析构即取消后台登记任务与直连接受任务。
        //
        // 为什么必须有：`RemoteAccessTransport::new` 会 spawn 一个登记任务（UDP 心跳 + 推送处理）和
        // 一个直连 accept 任务（监听 0.0.0.0:0）。若无人取消它们，`LazyTransport::transport_for`
        // 在 `self_name` 变化时重建、或建立阶段被取消而丢弃传输时，旧任务与那个 `TcpListener` 就会
        // **永久泄漏**——绑定的端口不释放、心跳也一直往外发。
        //
        // 这里的 `JoinHandle` 不 join（join 会要求 `Drop` 里阻塞等待，语义也过度），随结构体一起
        // detach 即可：`cancel` 一 fire，两个任务都在各自的 `select!` 里看到 `cancelled()` 后退出。
        self.cancel.cancel();
    }
}

impl RemoteAccessTransport {
    /// 构造并启动后台登记/直连监听任务。
    ///
    /// # Errors
    /// 主机解析、套接字绑定失败时返回 [`RemoteError::Signaling`] / [`RemoteError::Io`]。
    pub async fn new(cfg: SignalingConfig) -> RemoteResult<std::sync::Arc<Self>> {
        Self::new_with_udp_count(cfg, UDP_SOCKET_COUNT).await
    }

    /// 带指定 IPv4 UDP 套接字条数的构造（多套接字候选/预测测试用）。
    #[expect(
        clippy::too_many_lines,
        reason = "构造过程依次完成套接字绑定、NAT 探测、候选状态、多路 demux 与后台任务装配，线性流程拆开反而难读"
    )]
    pub(super) async fn new_with_udp_count(
        cfg: SignalingConfig,
        udp_count: usize,
    ) -> RemoteResult<std::sync::Arc<Self>> {
        let signal_server = resolve(&cfg.host, cfg.rendezvous_port).await?;
        let relay_host = if cfg.relay_server.is_empty() {
            cfg.host.clone()
        } else {
            cfg.relay_server.clone()
        };
        let relay_addr = resolve(&relay_host, cfg.relay_port).await?;

        let mut udp_v4 = Vec::with_capacity(udp_count.max(1));
        for _ in 0..udp_count.max(1) {
            let sock = UdpSocket::bind("0.0.0.0:0")
                .await
                .map_err(|err| RemoteError::Signaling(format!("绑定 UDP 失败: {err}")))?;
            udp_v4.push(Arc::new(sock));
        }
        let local_udp_port = udp_v4[0]
            .local_addr()
            .map_err(|err| RemoteError::Signaling(format!("取 UDP 地址失败: {err}")))?
            .port();
        let listener = TcpListener::bind("0.0.0.0:0")
            .await
            .map_err(|err| RemoteError::Signaling(format!("绑定直连监听失败: {err}")))?;
        let listen_port = listener
            .local_addr()
            .map_err(|err| RemoteError::Signaling(format!("取监听地址失败: {err}")))?
            .port();
        let local_ip = probe_local_ip(signal_server).await;
        let direct_addr = SocketAddr::new(local_ip, listen_port);

        // IPv6 资源尽力绑定；系统禁用 IPv6 时各项为 None，IPv4 路径完全不受影响。
        let (udp_v6, p2p_v6_addr, listener_v6, direct_addr_v6, v6_globals) =
            bind_ipv6_endpoints().await;
        let v6_udp_port = udp_v6
            .as_ref()
            .and_then(|sock| sock.local_addr().ok())
            .map(|addr| addr.port());

        // NAT 探测**必须在 spawn demux 之前**做完：demux 是 UDP 套接字唯一的 `recv_from`
        // 读者，两条读路径会互相偷走数据报（心跳应答 / 探测应答）。探测同时覆盖全部 v4 套接字：
        // 主套接字做两端口分类（识别 APDM），兄弟套接字各取自己的公网映射端口。
        let (probes, nat_class, nat_profile) =
            probe_v4_sockets(&udp_v4, signal_server, cfg.rendezvous_port).await;
        let local_ports: Vec<u16> = udp_v4
            .iter()
            .filter_map(|sock| sock.local_addr().ok().map(|addr| addr.port()))
            .collect();
        let mut public_ports = Vec::with_capacity(udp_v4.len());
        let mut public_addrs = Vec::with_capacity(udp_v4.len());
        for idx in 0..udp_v4.len() {
            let probe = probes.get(idx).copied().unwrap_or_default();
            public_ports.push(Arc::new(AtomicU16::new(probe.main_port.unwrap_or(0))));
            public_addrs.push(probe.observed);
        }
        let public_udp_port = Arc::clone(&public_ports[0]);
        let host_v4 = discover_host_v4();
        let network_fp = network_fingerprint(&host_v4);
        let candidate_state = Arc::new(CandidateState {
            host_v4,
            v4_local_ports: local_ports,
            v4_public_ports: public_ports,
            v4_public_addrs: StdMutex::new(public_addrs),
            v6_globals,
            v6_udp_port,
            mapped: StdMutex::new(None),
        });
        let pool = Arc::new(SocketPool::new(udp_v4.clone(), udp_v6.clone()));

        let (push_tx, push_rx) = mpsc::unbounded_channel();
        let (direct_tx, direct_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let (session_net, session_net_rx) = SessionNetwork::channel();

        let registration = tokio::spawn(udp_demux_task(
            Arc::clone(&pool),
            Arc::clone(&candidate_state),
            session_net.clone(),
            cfg.clone(),
            signal_server,
            direct_addr,
            direct_addr_v6,
            p2p_v6_addr,
            push_tx,
            cancel.clone(),
        ));
        let mut sibling_tasks = Vec::new();
        for idx in 1..udp_v4.len() {
            if let Ok(socket_id) = u8::try_from(idx) {
                sibling_tasks.push(tokio::spawn(udp_sibling_demux_task(
                    socket_id,
                    Arc::clone(&pool),
                    Arc::clone(&candidate_state),
                    signal_server,
                    cancel.clone(),
                )));
            }
        }
        let registration_v6 = udp_v6
            .as_ref()
            .map(|_| tokio::spawn(udp_demux_v6_task(Arc::clone(&pool), cancel.clone())));
        let acceptor = tokio::spawn(accept_task(listener, direct_tx.clone(), cancel.clone()));
        let acceptor_v6 =
            listener_v6.map(|l| tokio::spawn(accept_task(l, direct_tx, cancel.clone())));

        // 路由器端口映射（UPnP IGD / NAT-PMP / PCP）与 TCP 端点登记改为**按需**：
        // 只有远程会话尝试接入（PunchHole）或本端发起连接建立时才申请/登记，最后一个会话
        // 结束时撤销（见 `session_net` 模块）。传输构造本身不再触碰路由器，也不常驻固定
        // TCP 端点映射。
        let tcp_puncher = if tcp_p2p_enabled() {
            TcpPuncher::bind()
        } else {
            None
        };
        let tcp_target = tcp_puncher.as_ref().map(|puncher| TcpEndpointTarget {
            signal_server,
            self_name: cfg.self_name.clone(),
            local_port: puncher.local_port(),
        });
        let session_net_task = tokio::spawn(session_network_task(
            SessionNetConfig {
                local_udp_port,
                candidate_state: Arc::clone(&candidate_state),
                enabled: !cfg!(test),
                tcp: tcp_target,
                cancel: cancel.clone(),
            },
            session_net_rx,
        ));

        Ok(std::sync::Arc::new(Self {
            cfg,
            signal_server,
            relay_addr,
            direct_addr,
            direct_addr_v6,
            pool,
            local_udp_port,
            p2p_v6_addr,
            public_udp_port,
            nat_class,
            nat_profile,
            network_fp,
            nat_cache: NatCache::new(),
            candidate_state,
            tcp_puncher,
            session_net,
            pushes: Mutex::new(push_rx),
            direct_rx: Mutex::new(direct_rx),
            cancel,
            _registration: registration,
            _sibling_tasks: sibling_tasks,
            _registration_v6: registration_v6,
            _session_net: session_net_task,
            _acceptor: acceptor,
            _acceptor_v6: acceptor_v6,
        }))
    }

    /// 本端直连监听地址。
    #[must_use]
    pub fn direct_addr(&self) -> SocketAddr {
        self.direct_addr
    }

    /// 填进 `PunchHoleRequest.udp_port` 的端口。
    ///
    /// **必须是公网观测端口，不是本地端口**：对端拿 `(socket_addr 的 IP, udp_port)` 组地址反向
    /// 打洞，若填本地端口而 NAT 不做端口保持（很常见），那个端口在本端 NAT 上**没有映射**，包会
    /// 被直接丢掉。探测失败/老服务端（无观测值）时兜底填**本地端口**——退化成上游行为，不会更差。
    fn udp_port_for_peer(&self) -> i32 {
        let observed = self.public_udp_port.load(AtomicOrdering::Relaxed);
        i32::from(if observed == 0 {
            self.local_udp_port
        } else {
            observed
        })
    }

    /// 本端 NAT 分类（单测断言用）。
    #[cfg(test)]
    pub(super) fn nat_class_for_test(&self) -> NatClass {
        self.nat_class
    }

    /// 公网观测端口（单测断言用）。
    #[cfg(test)]
    pub(super) fn public_udp_port_for_test(&self) -> Option<u16> {
        match self.public_udp_port.load(AtomicOrdering::Relaxed) {
            0 => None,
            port => Some(port),
        }
    }

    /// 在某条本地套接字的打洞路由表上登记一个会话，返回该套接字收到的数据报接收端。
    ///
    /// 每条套接字独立登记（而非共享一张表）：同一 `conn_id` 可能从任一套接字收到数据报，但
    /// 回包必须用**收到它的那条套接字**，因此每条套接字各自把 `rx` 交给自己的
    /// `connect_multi` / `accept` future，先成功的那条是会话链路。
    ///
    /// 队列容量 256：demux 用 `try_send`，满了就丢这一条——UDP 语义本就允许丢包，可靠层会按
    /// RTO 重传；**绝不能阻塞 demux**（会拖垮所有会话）。
    ///
    /// # 注销绑在会话生命周期上
    ///
    /// 可靠层建立后 `rx` 被移进协议任务，**后续所有数据报仍须经 [`crate::punch::PunchRegistry`] 路由进来**——
    /// 所以**不能**在 `connect`/`accept` 返回时立刻注销（那会让本端从那一刻起收不到对端任何
    /// 数据报，会话半死）。而 `conn_id` 由一次性 token 派生、永不复用，一直留在表里则是**每会话
    /// 一条**的泄漏。故派生一个清理任务：`rx` 被丢弃（会话结束/落选尝试被取消）时
    /// `Sender::closed()` 就绪，随即注销。既保证会话期间路由不断，又不留悬挂表项。
    async fn register_punch_on(&self, socket: u8, conn_id: u64) -> Option<DatagramRx> {
        let registry = self.pool.registry_for(socket)?;
        let (tx, rx) = mpsc::channel(256);
        registry.register(conn_id, tx.clone()).await;
        tokio::spawn(async move {
            tx.closed().await;
            // 带身份校验：同一 conn_id 可能在同一套接字上被多次登记，别误删新表项。
            registry.unregister_if(conn_id, &tx).await;
        });
        Some(rx)
    }

    /// 失败缓存键：对端名 + 当前网络指纹（换网络后旧失败记录自然失效）。
    fn cache_key(&self, peer_name: &str) -> String {
        format!("{peer_name}@{}", self.network_fp)
    }

    /// 为一次直连尝试按需取得会话网络租约（UPnP/PMP/PCP 映射 + TCP 端点登记）。
    ///
    /// 返回时映射已就绪（或确认本次不可用），可直接参与候选交换；租约必须随返回的会话流
    /// 存活（经 [`bind_lease`] 绑定到流上），流随会话结束被丢弃时归还，最后一个租约归还即
    /// 撤销路由器配置。
    async fn lease_session_network(&self) -> Option<SessionLease> {
        self.session_net.acquire().await
    }

    /// 单条本地套接字向一组候选发 `SYN` 的握手 future（统一类型，供 `FuturesUnordered` 收集）。
    async fn connect_multi_future(
        link: Arc<dyn DatagramSender>,
        conn_id: u64,
        rx: DatagramRx,
        targets: Vec<SocketAddr>,
        budget: Duration,
        capacity: usize,
    ) -> RemoteResult<ReliableStream> {
        reliable::connect_multi(link, conn_id, rx, &targets, budget, capacity).await
    }

    /// 在**全部本地套接字**上等待同一 `conn_id` 的 `SYN`，先成功者胜出（被控端用）。
    ///
    /// 调用方在收到 `PunchHole` 时已经从各套接字向请求方候选反向打洞开窗，故任意一条套接字
    /// 都可能收到 SYN；每条套接字用自己收到的 `from` 回 `SYN|ACK` 并锁存链路。
    async fn accept_any(
        &self,
        conn_id: u64,
        budget: Duration,
        capacity: usize,
    ) -> RemoteResult<ReliableStream> {
        let mut attempts = FuturesUnordered::new();
        for socket in self.pool.socket_ids() {
            let Some(rx) = self.register_punch_on(socket, conn_id).await else {
                continue;
            };
            let Some(link) = self.pool.link_for(socket) else {
                continue;
            };
            attempts.push(async move {
                reliable::accept_with_capacity(link, conn_id, rx, budget, capacity).await
            });
        }
        let mut last_err = None;
        while let Some(res) = attempts.next().await {
            match res {
                Ok(stream) => return Ok(stream),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            RemoteError::Signaling("打洞 accept 失败：没有可用的本地套接字".into())
        }))
    }

    /// 从候选列表拆出 IPv4 / IPv6 目标（含少量端口预测目标）。
    fn split_targets(&self, candidates: &PunchCandidates) -> (Vec<SocketAddr>, Vec<SocketAddr>) {
        let mut v4: Vec<SocketAddr> = Vec::new();
        let mut v6: Vec<SocketAddr> = Vec::new();
        let mut base = candidates.remote.clone();
        candidate::sort_remote(&mut base);
        // 端口预测：只对"对端暴露了多条 IPv4 UDP 映射"或"本端被判 APDM"时做有界邻域探测，
        // 避免对普通单映射场景发多余包（也避免旧单套接字用例的噪声）。
        let ipv4_udp_srflx = base
            .iter()
            .filter(|c| {
                c.proto == CandidateProto::Udp
                    && c.addr.is_ipv4()
                    && c.kind == CandidateKind::ServerReflexive
            })
            .count();
        let predicted = if ipv4_udp_srflx >= 2
            || self.nat_class == NatClass::Symmetric
            || self.nat_profile.predictable == Some(true)
        {
            add_predicted_targets(&base, 2, 8)
        } else {
            Vec::new()
        };
        for cand in base.iter().chain(predicted.iter()) {
            if cand.proto != CandidateProto::Udp {
                continue;
            }
            match cand.addr {
                SocketAddr::V4(_) => {
                    if !v4.contains(&cand.addr) {
                        v4.push(cand.addr);
                    }
                }
                SocketAddr::V6(_) => {
                    if !v6.contains(&cand.addr) {
                        v6.push(cand.addr);
                    }
                }
            }
        }
        // 旧字段兜底（新服务端候选解析失败/空列表时仍保证至少能按旧路径试一次）。
        if let Some(addr) = candidates.v4 {
            if !v4.contains(&addr) {
                v4.push(addr);
            }
        }
        if let Some(addr) = candidates.v6 {
            if !v6.contains(&addr) {
                v6.push(addr);
            }
        }
        v4.truncate(12);
        v6.truncate(4);
        (v4, v6)
    }

    /// 用各条本地套接字并行向远端候选发 `SYN`（同一套接字向多目标 = `connect_multi`）。
    ///
    /// IPv6 候选先独跑一个短窗口（保持 v6 优先）；失败/超时后与 IPv4 候选并行跑剩余预算。
    async fn connect_udp_candidates(
        &self,
        conn_id: u64,
        v4_targets: &[SocketAddr],
        v6_targets: &[SocketAddr],
        budget: Duration,
        capacity: usize,
    ) -> RemoteResult<ReliableStream> {
        let deadline = Instant::now() + budget;
        if !v6_targets.is_empty() {
            if let Some(link) = self.pool.link_for(V6_SOCKET) {
                if let Some(rx) = self.register_punch_on(V6_SOCKET, conn_id).await {
                    let head = budget.min(V6_HEAD_START);
                    match reliable::connect_multi(link, conn_id, rx, v6_targets, head, capacity)
                        .await
                    {
                        Ok(stream) => return Ok(stream),
                        Err(err) => {
                            debug!(error = %err, "IPv6 打洞未在优先窗口内成功，转入并行检查");
                        }
                    }
                }
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(RemoteError::Signaling(
                "打洞握手超时：IPv6 优先窗口耗尽且无剩余预算".into(),
            ));
        }
        let mut attempts = FuturesUnordered::new();
        if !v4_targets.is_empty() {
            for idx in 0..self.pool.v4.len() {
                let Ok(socket) = u8::try_from(idx) else {
                    continue;
                };
                let Some(link) = self.pool.link_for(socket) else {
                    continue;
                };
                let Some(rx) = self.register_punch_on(socket, conn_id).await else {
                    continue;
                };
                let targets = v4_targets.to_vec();
                attempts.push(Self::connect_multi_future(
                    link, conn_id, rx, targets, remaining, capacity,
                ));
            }
        }
        if !v6_targets.is_empty() && self.pool.v6.is_some() {
            if let (Some(link), Some(rx)) = (
                self.pool.link_for(V6_SOCKET),
                self.register_punch_on(V6_SOCKET, conn_id).await,
            ) {
                let targets = v6_targets.to_vec();
                attempts.push(Self::connect_multi_future(
                    link, conn_id, rx, targets, remaining, capacity,
                ));
            }
        }
        let mut last_err = None;
        while let Some(res) = attempts.next().await {
            match res {
                Ok(stream) => return Ok(stream),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err
            .unwrap_or_else(|| RemoteError::Signaling("打洞失败：没有可用的候选目标".into())))
    }

    /// TCP P2P（同时打开）：用服务端下发的 TCP 候选地址做一次同时打开尝试。
    async fn try_tcp_punch(&self, candidates: &PunchCandidates) -> Option<TcpStream> {
        let puncher = self.tcp_puncher.as_ref()?;
        let peer = candidates
            .remote
            .iter()
            .find(|c| c.proto == CandidateProto::Tcp && c.addr.is_ipv4())?
            .addr;
        match puncher.connect(peer, TCP_PUNCH_BUDGET).await {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                Some(stream)
            }
            Err(err) => {
                debug!(error = %err, %peer, "TCP P2P 同时打开失败");
                None
            }
        }
    }

    /// 用候选列表尝试建立直连（UDP 打洞 + TCP P2P），成功返回完整 [`EstablishedStream`]。
    ///
    /// `use_cache = true` 时查询/更新失败冷却（初始建立用）；迁移传 `false`（不受冷却限制）。
    async fn try_connect_candidates(
        &self,
        cookie: [u8; 8],
        peer_name: &str,
        candidates: &PunchCandidates,
        budget: Duration,
        capacity: usize,
        use_cache: bool,
    ) -> Option<EstablishedStream> {
        let started = Instant::now();
        let cache_key = self.cache_key(peer_name);
        if use_cache && !self.nat_cache.should_punch(&cache_key, self.nat_class) {
            info!(peer = %peer_name, reason = "failure_cooldown", nat = ?self.nat_class, "打洞冷却中，跳过直连尝试");
            return None;
        }
        let conn_id = u64::from_be_bytes(cookie);
        let (v4, v6) = self.split_targets(candidates);
        let udp_result = self
            .connect_udp_candidates(conn_id, &v4, &v6, budget, capacity)
            .await;
        if let Ok(stream) = udp_result {
            if use_cache {
                self.nat_cache.record_success(&cache_key);
            }
            info!(
                peer = %peer_name,
                strategy = "udp",
                v4_targets = v4.len(),
                v6_targets = v6.len(),
                elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                nat = ?self.nat_class,
                "P2P 打洞成功"
            );
            return Some(EstablishedStream {
                stream: Box::new(stream.stream),
                path: TransportPath::Punch,
                reliable: Some(stream.metrics),
            });
        }
        let udp_err = udp_result.err().map(|err| err.to_string());
        if let Some(stream) = self.try_tcp_punch(candidates).await {
            if use_cache {
                self.nat_cache.record_success(&cache_key);
            }
            info!(
                peer = %peer_name,
                strategy = "tcp_p2p",
                elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                "P2P TCP 同时打开成功"
            );
            return Some(EstablishedStream {
                stream: Box::new(stream),
                path: TransportPath::Direct,
                reliable: None,
            });
        }
        if use_cache {
            self.nat_cache.record_failure(&cache_key);
        }
        info!(
            peer = %peer_name,
            reason = "direct_failed",
            v4_targets = v4.len(),
            v6_targets = v6.len(),
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            nat = ?self.nat_class,
            error = ?udp_err,
            "打洞/TCP 直连失败，回退或保留中继"
        );
        None
    }

    /// 向 signal_server 发一帧 `RequestRelay`（`id` = 目标端），让服务端把请求推给目标端。
    async fn notify_relay(&self, peer_name: &str, uuid: &str) -> RemoteResult<()> {
        let mut stream = TcpStream::connect(self.signal_server).await?;
        let msg = RendezvousMessage::with(Union::RequestRelay(RequestRelay {
            id: peer_name.to_owned(),
            uuid: uuid.to_owned(),
            ..Default::default()
        }));
        stream.write_all(&encode_message(&msg)?).await?;
        stream.flush().await?;
        // 无需应答；服务端已把它转发给目标端（UDP）。连接可直接关闭。
        Ok(())
    }

    /// 连接 relay_server 并写出 `RequestRelay` + 前置字节，返回裸字节流。
    async fn connect_relay(&self, uuid: &str, early: &[u8]) -> RemoteResult<TcpStream> {
        let mut stream = TcpStream::connect(self.relay_addr).await?;
        let _ = stream.set_nodelay(true);
        let msg = RendezvousMessage::with(Union::RequestRelay(RequestRelay {
            id: self.cfg.self_name.clone(),
            uuid: uuid.to_owned(),
            ..Default::default()
        }));
        let mut wire = encode_message(&msg)?;
        // 关键：RequestRelay 帧与首批应用字节（Hello）同一次 write，配对后对端立刻拿到。
        wire.extend_from_slice(early);
        stream.write_all(&wire).await?;
        stream.flush().await?;
        Ok(stream)
    }

    /// 等待一条匹配 `uuid` 的 `RequestRelay` 推送。
    async fn wait_relay_push(&self, uuid: &str, wait: Duration) -> RemoteResult<()> {
        let deadline = Instant::now() + wait;
        let mut guard = self.pushes.lock().await;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(RemoteError::Signaling("等待中继信令超时".to_owned()));
            }
            let msg = timeout(remaining, guard.recv())
                .await
                .map_err(|_| RemoteError::Signaling("等待中继信令超时".to_owned()))?
                .ok_or_else(|| RemoteError::Signaling("信令通道已关闭".to_owned()))?;
            if let Some(Union::RequestRelay(rf)) = msg.union {
                if rf.uuid == uuid {
                    return Ok(());
                }
            }
        }
    }

    /// 等待一条直连接入。
    async fn next_direct(&self) -> RemoteResult<TcpStream> {
        let mut guard = self.direct_rx.lock().await;
        guard
            .recv()
            .await
            .ok_or_else(|| RemoteError::Signaling("直连监听已关闭".to_owned()))
    }

    /// 打洞信令：向 signal_server 发 `PunchHoleRequest`，等 `PunchHoleResponse` 并按 oneof 分流。
    ///
    /// # 为什么这条 TCP 连接必须保持打开直到读到应答
    ///
    /// signal_server 靠这条连接的**源地址**在 `sinks` 表里找回路由（`push_to_connection`）：目标端的
    /// `PunchHoleSent` 经 signal_server 转成 `PunchHoleResponse` 后，正是推回**发起请求的那条连接**。若
    /// 提前关闭，应答就找不到路由（静默丢弃），控制器只会看到超时。读完再关。
    ///
    /// # 关键分流
    ///
    /// 改动 (b) 之后 `PunchHoleResponse.socket_addr` **一个字段两种含义**，只能靠 oneof 判别：
    ///
    /// - `IsLocal(true)` → 目标端**内网 TCP 监听地址** → [`PunchSignal::Local`]（TCP 直连）；
    /// - 其余（`None` / `NatType(_)`）→ 目标端**已登记的 UDP 映射** → [`PunchSignal::Punch`]
    ///   （UDP 打洞）。**绝不要**对它做 `TcpStream::connect`：那会白等满
    ///   [`DIRECT_CONNECT_TIMEOUT`] 才去尝试打洞。
    ///
    /// `failure != 0`、地址解不出、超时、连接失败一律返回 `None`（调用方回退中继）。
    pub(super) async fn signal_punch(&self, peer_name: &str) -> Option<PunchSignal> {
        self.signal_punch_ex(peer_name, false).await
    }

    /// 同 [`Self::signal_punch`]，`force_punch = true` 时请求服务端跳过"同内网"分支、强制下发
    /// `PunchHole`（同公网 IP 但不同私网 / 局域网直连失败后的 UDP hairpin 兜底）。
    pub(super) async fn signal_punch_ex(&self, peer_name: &str, force_punch: bool) -> Option<PunchSignal> {
        let mut stream = match TcpStream::connect(self.signal_server).await {
            Ok(s) => s,
            Err(err) => {
                debug!(error = %err, "连接会合服务器失败");
                return None;
            }
        };
        let msg = RendezvousMessage::with(Union::PunchHoleRequest(PunchHoleRequest {
            id: peer_name.to_owned(),
            version: CLIENT_VERSION.to_owned(),
            // 公网观测端口（见 `udp_port_for_peer`），不是本地端口。
            udp_port: self.udp_port_for_peer(),
            // 本端客户端名：服务端据此把自己的**登记 UDP 映射**（心跳观测，恒新鲜）下发给
            // 目标端作为反向打洞目标，不依赖上面可能陈旧的自报端口。
            requester_id: self.cfg.self_name.clone(),
            // IPv6 候选：中继服务端只有 IPv4 公网、观测不到本端 IPv6，故由本端自报，
            // 服务端在 `PunchHole` 里原样透传给目标端（见 rendezvous.rs）。
            socket_addr_v6: self.p2p_v6_addr.map_or_else(Vec::new, addr::encode),
            // 多候选列表（多套接字映射 / host / IPv6 / UPnP/PCP 映射）：新服务端原样透传给
            // 目标端，旧服务端忽略；新能力缺失时旧字段仍保证可退化到原逻辑。
            candidates: self.candidate_state.wire_candidates(),
            // 强制跳过"同内网"分支（同公网 IP 不同私网的 UDP 兜底）。
            force_punch,
            ..Default::default()
        }));
        let Ok(wire) = encode_message(&msg) else {
            return None;
        };
        if let Err(err) = stream.write_all(&wire).await {
            debug!(error = %err, "发送打洞请求失败");
            return None;
        }
        if let Err(err) = stream.flush().await {
            debug!(error = %err, "刷新打洞请求失败");
            return None;
        }

        // 短窗口等待：同内网/跨 NAT 都会回（见常量文档），网络故障则放弃、回退中继。
        let response = match timeout(DIRECT_SIGNAL_TIMEOUT, read_message(&mut stream)).await {
            Ok(Ok(msg)) => msg,
            Ok(Err(err)) => {
                debug!(error = %err, "读打洞应答失败");
                return None;
            }
            Err(_) => {
                debug!("等待打洞应答超时，回退中继");
                return None;
            }
        };
        let Some(Union::PunchHoleResponse(resp)) = response.union else {
            return None;
        };
        if resp.failure != 0 {
            debug!(failure = resp.failure, "打洞请求被服务端拒绝");
            return None;
        }
        let v4 = addr::decode(&resp.socket_addr);
        let v6 = addr::decode(&resp.socket_addr_v6).filter(SocketAddr::is_ipv6);
        let remote = decode_candidates(&resp.peer_candidates);
        if v4.is_none() && v6.is_none() && remote.is_empty() {
            debug!("打洞应答里没有可用的地址");
            return None;
        }
        let candidates = PunchCandidates { v4, v6, remote }.with_legacy();
        match resp.union {
            Some(punch_hole_response::Union::IsLocal(true)) => Some(PunchSignal::Local(candidates)),
            _ => Some(PunchSignal::Punch(candidates)),
        }
    }

    /// 迁移前置检查：`always_use_relay` 下两侧都无望，直接报错（不白付预算）。
    ///
    /// **对称 NAT 不再在这里一刀切**：直连（同内网 TCP）迁移与 NAT 分类无关，对称 NAT 下
    /// 照样可能成功。打洞分支的对称 NAT 判据下放到 [`Self::migrate_controller`] /
    /// [`Self::migrate_controlled`]——只有那里才知道这次尝试到底会走打洞还是直连。
    ///
    /// **为什么要显式检查而不是复用 `migration_supported`**：这里要给用户一条说得清的中文原因，
    /// 而 `migration_supported` 只有一个 `bool`。两侧共用同一套判据，语义必须一致。
    fn migration_guard(&self) -> RemoteResult<()> {
        if self.cfg.always_use_relay {
            return Err(RemoteError::Signaling(
                "迁移不可用：本端强制走中继（always_use_relay）".to_owned(),
            ));
        }
        Ok(())
    }

    /// 控制器侧的会话内路径迁移：**只走打洞或同内网直连**，绝不回退中继。
    ///
    /// # 为什么单独一套逻辑、不复用 [`Self::establish`]
    ///
    /// `establish` 会在打洞/直连失败时发 `RequestRelay` 并连 relay_server——但迁移的**语义前提**是
    /// 「当前会话本来就在中继上，现在试着换到更好的路径」，回退中继等于什么都没做（白写一帧
    /// 信令、还可能与既有中继连接抢配对 uuid）。故这里只接受 `PunchHoleResponse` 的两条
    /// 非中继分支：[`PunchSignal::Punch`]（UDP 打洞）与 [`PunchSignal::Local`]（同内网 TCP）。
    ///
    /// # 直连分支的鉴权
    ///
    /// 裸 TCP 连接本身不携带身份，必须先过 [`exchange_migration_hello`] 才返回（见该函数的
    /// 文档）：否则一个打错端口的连接可能被当成迁移流。
    ///
    /// # 为什么不碰 `NatCache`
    ///
    /// 会话落中继**往往正是**因为初始打洞失败被记了 10 分钟失败账（[`Self::try_punch`] 会
    /// `record_failure`）。迁移若去查 [`crate::nat::NatCache::should_punch`]，就会永远不尝试；
    /// 若失败后再 `record_failure`，又会把「这个对端打不了洞」的错误结论扩散给后续的**全新**
    /// 会话。所以迁移与这张表完全隔离：查不查它、写不写它，都不在本函数的职责里。
    async fn migrate_controller(&self, req: &MigrateRequest) -> RemoteResult<EstablishedStream> {
        self.migration_guard()?;
        // 迁移同样是直连尝试：按需申请/保持会话网络配置（已有会话租约时会直接复用）。
        let mut lease = self.lease_session_network().await;
        match self.signal_punch(&req.peer_name).await {
            Some(PunchSignal::Punch(candidates)) => {
                // 迁移尝试与初始建立共用同一套候选检查（多套接字并行 / 端口预测 / TCP P2P），
                // 但**不查/不写 NatCache**：中继会话本就可能因初始失败而来，迁移必须独立尝试。
                let mut stream = self
                    .try_connect_candidates(
                        req.punch_cookie,
                        &req.peer_name,
                        &candidates,
                        req.timeout,
                        reliable::MIGRATION_DUPLEX_CAPACITY,
                        false,
                    )
                    .await
                    .ok_or_else(|| {
                        RemoteError::Signaling(
                            "迁移打洞/直连不可用：所有候选均未建立连接".to_owned(),
                        )
                    })?;
                stream.stream = bind_lease(&mut lease, stream.stream);
                Ok(stream)
            }
            Some(PunchSignal::Local(candidates)) => {
                let mut stream =
                    connect_direct_prefer_v6(candidates.v6, candidates.v4, DIRECT_CONNECT_TIMEOUT)
                        .await
                        .map_err(|err| RemoteError::Signaling(format!("迁移直连失败：{err}")))?;
                let _ = stream.set_nodelay(true);
                exchange_migration_hello(&mut stream, req, Role::Controller).await?;
                Ok(EstablishedStream {
                    stream: bind_lease(&mut lease, Box::new(stream)),
                    path: TransportPath::Direct,
                    reliable: None,
                })
            }
            // 无应答/被拒：迁移不能回退中继，只能失败（状态机据此退避重试）。
            None => Err(RemoteError::Signaling(
                "迁移不可用：会合服务器无应答或拒绝了打洞请求".to_owned(),
            )),
        }
    }

    /// 被控端侧的会话内路径迁移：**打洞与直连两个候选并发竞争**，先成者胜。
    ///
    /// 与 [`Self::migrate_controller`] 对称：**绝不**走 [`Self::establish_controlled`]——那条路
    /// 会并发等中继推送，迁移必须只有「打洞/直连成功」与「失败」两种结局。同样不碰
    /// [`crate::nat::NatCache`]（被控端 `peer_name` 为空串，用空串当 key 会抑制所有对端）。
    ///
    /// # 直连候选为什么要循环
    ///
    /// 直连监听端口是**共享**的：前面可能排着别的连接（新会话建立、旁路扫描、上一次迁移的残留）。
    /// 所以每接受一条就过一遍 [`exchange_migration_hello`]，不匹配的**直接丢弃并取下一条**，
    /// 直到整轮预算（`req.timeout`）用完。这样一条无关连接不会让本轮迁移白失败，也不会被装进
    /// 会话。
    async fn migrate_controlled(&self, req: &MigrateRequest) -> RemoteResult<EstablishedStream> {
        self.migration_guard()?;
        // 迁移是直连尝试：按需取得会话网络租约，成功后随新数据流继续持有。
        let mut lease = self.lease_session_network().await;
        let conn_id = u64::from_be_bytes(req.punch_cookie);
        // 对称 NAT 不再否决打洞（分类只作提示）；在全部本地套接字上并行等 SYN。
        let punch_enabled = true;
        let punch_fut = async {
            self.accept_any(conn_id, req.timeout, reliable::MIGRATION_DUPLEX_CAPACITY)
                .await
        };
        let direct_fut = async {
            loop {
                let mut stream = self.next_direct().await?;
                let _ = stream.set_nodelay(true);
                match exchange_migration_hello(&mut stream, req, Role::Controlled).await {
                    Ok(()) => return Ok::<TcpStream, RemoteError>(stream),
                    Err(err) => {
                        debug!(error = %err, "直连迁移前导校验失败，丢弃该连接并等下一条");
                    }
                }
            }
        };
        // 与 `establish_controlled` 同样的纪律：future 只建一次并 pin，跨轮 `select!` 复用。
        tokio::pin!(punch_fut, direct_fut);

        let race = async {
            let mut punch_active = punch_enabled;
            let mut direct_active = true;
            loop {
                tokio::select! {
                    res = &mut punch_fut, if punch_active => match res {
                        Ok(stream) => break Ok(Candidate::Punch(stream)),
                        Err(err) => {
                            debug!(error = %err, "迁移打洞 accept 失败，继续等直连");
                            punch_active = false;
                        }
                    },
                    res = &mut direct_fut, if direct_active => match res {
                        Ok(stream) => break Ok(Candidate::Direct(stream)),
                        Err(err) => {
                            debug!(error = %err, "迁移直连接入通道已关闭");
                            direct_active = false;
                        }
                    },
                    else => break Err(RemoteError::Signaling(
                        "迁移建立失败：打洞与直连均不可用".to_owned(),
                    )),
                }
            }
        };

        let candidate = timeout(req.timeout, race)
            .await
            .map_err(|_| RemoteError::Signaling("迁移建立超时：打洞与直连均无结果".to_owned()))??;

        Ok(match candidate {
            Candidate::Punch(stream) => EstablishedStream {
                stream: bind_lease(&mut lease, Box::new(stream.stream)),
                path: TransportPath::Punch,
                reliable: Some(stream.metrics),
            },
            Candidate::Direct(stream) => EstablishedStream {
                stream: bind_lease(&mut lease, Box::new(stream)),
                path: TransportPath::Direct,
                reliable: None,
            },
            // `race` 不会产出 Relay（迁移绝不回退中继）；真出现就是逻辑错误。
            Candidate::Relay => return Err(RemoteError::Signaling("迁移不允许走中继".to_owned())),
        })
    }

    /// 被控端的建立：`always_use_relay` 时直接走中继；否则三个候选**并发竞争**。
    ///
    /// `always_use_relay` 是**两侧**的 kill switch。补上被控端这一侧（旧实现忽略它，导致规则
    /// 不对称：控制器强制中继、被控端仍去打洞/直连）。
    #[expect(
        clippy::too_many_lines,
        reason = "被控端三路候选（打洞/直连/中继）+ 中继宽限期的完整状态机集中在一处，拆函数会割裂 pin 与 select 的生命周期"
    )]
    async fn establish_controlled(
        &self,
        request: &EstablishRequest,
    ) -> RemoteResult<EstablishedStream> {
        let started = Instant::now();
        info!(
            always_use_relay = self.cfg.always_use_relay,
            nat = ?self.nat_class,
            prefer_direct = request.prefer_direct,
            "被控端开始建立数据面（路径候选）"
        );
        if self.cfg.always_use_relay {
            self.wait_relay_push(&request.session_id, RELAY_WAIT)
                .await?;
            let stream = self.connect_relay(&request.session_id, &[]).await?;
            return Ok(EstablishedStream {
                stream: Box::new(stream),
                path: TransportPath::Relay,
                reliable: None,
            });
        }

        // 需要直连/打洞时按需取得会话网络租约（UPnP/PMP/PCP 映射已就绪后才开始等 SYN / 回候选）；
        // 租约绑定到最终会话流上，随会话断开归还并在最后一个会话结束时撤销路由器配置。
        let mut lease = if request.prefer_direct {
            self.lease_session_network().await
        } else {
            None
        };

        // 三个候选：UDP 打洞 accept（全部本地套接字）、TCP 直连接入、中继推送。
        //
        // 对称 NAT 不再否决打洞（分类只作提示，打不通由预算兜底）；打洞仅在 `prefer_direct`
        // 时启用。被控端不用 `nat_cache`（`peer_name` 空串会把所有对端一起抑制）。
        let punch_enabled = request.prefer_direct;
        let conn_id = u64::from_be_bytes(request.punch_cookie);
        let punch_fut = async {
            if punch_enabled {
                self.accept_any(conn_id, PUNCH_BUDGET, reliable::DUPLEX_CAPACITY)
                    .await
            } else {
                std::future::pending().await
            }
        };
        let direct_fut = self.next_direct();
        let relay_fut = self.wait_relay_push(&request.session_id, RELAY_WAIT);
        // **必须先建好再 pin**：`wait_relay_push` 内部自己算 `Instant::now() + wait` 的 deadline。
        // 若每轮 `select!` 里重新调用它，超时会一轮一轮往后推（总等待变成 25s + 25s …）。pin 之后
        // 用 `&mut` 跨轮次复用同一个 future。
        tokio::pin!(punch_fut, direct_fut, relay_fut);

        let mut punch_active = punch_enabled;
        let mut direct_active = true;
        let mut relay_ready = false;
        let mut grace_deadline: Option<Instant> = None;
        let candidate = loop {
            if relay_ready {
                // 中继已就绪：给直连/打洞一个短宽限（优先低延迟直连），超时再用中继。
                let deadline = grace_deadline.unwrap_or_else(Instant::now);
                tokio::select! {
                    res = &mut punch_fut, if punch_active => match res {
                        Ok(stream) => break Candidate::Punch(stream),
                        Err(err) => {
                            debug!(error = %err, "UDP 打洞接受失败，继续等直连/中继宽限");
                            punch_active = false;
                        }
                    },
                    res = &mut direct_fut, if direct_active => match res {
                        Ok(stream) => break Candidate::Direct(stream),
                        Err(err) => {
                            debug!(error = %err, "直连接入通道已关闭");
                            direct_active = false;
                        }
                    },
                    () = tokio::time::sleep_until(deadline) => break Candidate::Relay,
                    else => break Candidate::Relay,
                }
            } else {
                tokio::select! {
                    res = &mut punch_fut, if punch_active => match res {
                        Ok(stream) => break Candidate::Punch(stream),
                        Err(err) => {
                            // 打洞失败**必须继续等** direct/relay，不能直接返回错误。
                            debug!(error = %err, "UDP 打洞接受失败，继续等直连/中继");
                            punch_active = false;
                        }
                    },
                    res = &mut direct_fut, if direct_active => match res {
                        Ok(stream) => break Candidate::Direct(stream),
                        Err(err) => {
                            debug!(error = %err, "直连接入通道已关闭");
                            direct_active = false;
                        }
                    },
                    res = &mut relay_fut => {
                        res?;
                        relay_ready = true;
                        grace_deadline = Some(Instant::now() + RELAY_DIRECT_GRACE);
                    }
                }
            }
        };

        let established = match candidate {
            Candidate::Punch(stream) => EstablishedStream {
                stream: bind_lease(&mut lease, Box::new(stream.stream)),
                path: TransportPath::Punch,
                reliable: Some(stream.metrics),
            },
            Candidate::Direct(stream) => {
                let _ = stream.set_nodelay(true);
                EstablishedStream {
                    stream: bind_lease(&mut lease, Box::new(stream)),
                    path: TransportPath::Direct,
                    reliable: None,
                }
            }
            Candidate::Relay => {
                let stream = self.connect_relay(&request.session_id, &[]).await?;
                EstablishedStream {
                    stream: bind_lease(&mut lease, Box::new(stream)),
                    path: TransportPath::Relay,
                    reliable: None,
                }
            }
        };
        info!(
            role = "controlled",
            path = ?established.path,
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            nat = ?self.nat_class,
            "数据面建立完成"
        );
        Ok(established)
    }
}

#[async_trait]
impl TransportEstablisher for RemoteAccessTransport {
    #[expect(
        clippy::too_many_lines,
        reason = "控制器/被控端建立分支集中在一个 trait 方法里，直连与中继竞速需要同处管理 pinned futures"
    )]
    async fn establish(
        &self,
        request: EstablishRequest,
        role: Role,
    ) -> RemoteResult<EstablishedStream> {
        match role {
            Role::Controller => {
                let started = Instant::now();
                let log_done = |path: TransportPath| {
                    info!(
                        role = "controller",
                        path = ?path,
                        elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        nat = ?self.nat_class,
                        "数据面建立完成"
                    );
                };
                // 直连尝试前按需取得会话网络租约（路由器映射 / TCP 端点登记仅在会话期间存在）。
                let mut lease = if request.prefer_direct && !self.cfg.always_use_relay {
                    self.lease_session_network().await
                } else {
                    None
                };
                if !request.prefer_direct || self.cfg.always_use_relay {
                    self.notify_relay(&request.peer_name, &request.session_id)
                        .await?;
                    let stream = self
                        .connect_relay(&request.session_id, &request.early)
                        .await?;
                    log_done(TransportPath::Relay);
                    return Ok(EstablishedStream {
                        stream: bind_lease(&mut lease, Box::new(stream)),
                        path: TransportPath::Relay,
                        reliable: None,
                    });
                }

                // 先取信令：同内网直连优先跑完（失败再用 force_punch 做 UDP hairpin 兜底），
                // 因为局域网直连延迟最低且 connect 超时可控；跨 NAT 则进入"中继先行 + 直连竞速"。
                let signal = self.signal_punch(&request.peer_name).await;
                match signal {
                    Some(PunchSignal::Local(candidates)) => {
                        if let Ok(mut stream) = connect_direct_prefer_v6(
                            candidates.v6,
                            candidates.v4,
                            DIRECT_CONNECT_TIMEOUT,
                        )
                        .await
                        {
                            if !request.early.is_empty() {
                                stream.write_all(&request.early).await?;
                                stream.flush().await?;
                            }
                            log_done(TransportPath::Direct);
                            return Ok(EstablishedStream {
                                stream: bind_lease(&mut lease, Box::new(stream)),
                                path: TransportPath::Direct,
                                reliable: None,
                            });
                        }
                        // 同公网 IP 不同私网 / 局域网直连失败：强制服务端下发 PunchHole 走 UDP 兜底。
                        if let Some(PunchSignal::Punch(candidates)) =
                            self.signal_punch_ex(&request.peer_name, true).await
                        {
                            if let Some(mut established) = self
                                .try_connect_candidates(
                                    request.punch_cookie,
                                    &request.peer_name,
                                    &candidates,
                                    PUNCH_BUDGET,
                                    reliable::DUPLEX_CAPACITY,
                                    true,
                                )
                                .await
                            {
                                established.stream = bind_lease(&mut lease, established.stream);
                                if !request.early.is_empty() {
                                    established.stream.write_all(&request.early).await?;
                                    established.stream.flush().await?;
                                }
                                log_done(established.path);
                                return Ok(established);
                            }
                        }
                        // 都不行：回退中继。
                        self.notify_relay(&request.peer_name, &request.session_id)
                            .await?;
                        let stream = self
                            .connect_relay(&request.session_id, &request.early)
                            .await?;
                        log_done(TransportPath::Relay);
                        return Ok(EstablishedStream {
                            stream: bind_lease(&mut lease, Box::new(stream)),
                            path: TransportPath::Relay,
                            reliable: None,
                        });
                    }
                    Some(PunchSignal::Punch(candidates)) => {
                        // 直连候选：UDP 多候选并行 + TCP P2P；与中继并行，中继晚
                        // RELAY_HEAD_START 起跑：直连若快速成功就用直连，否则中继接管首帧，
                        // 后台由会话内迁移继续升级（不阻塞首帧）。
                        let direct_fut = async {
                            let Some(mut established) = self
                                .try_connect_candidates(
                                    request.punch_cookie,
                                    &request.peer_name,
                                    &candidates,
                                    PUNCH_BUDGET,
                                    reliable::DUPLEX_CAPACITY,
                                    true,
                                )
                                .await
                            else {
                                return Ok::<Option<EstablishedStream>, RemoteError>(None);
                            };
                            if !request.early.is_empty() {
                                established.stream.write_all(&request.early).await?;
                                established.stream.flush().await?;
                            }
                            Ok(Some(established))
                        };
                        let relay_fut = async {
                            tokio::time::sleep(RELAY_HEAD_START).await;
                            self.notify_relay(&request.peer_name, &request.session_id)
                                .await?;
                            let stream = self
                                .connect_relay(&request.session_id, &request.early)
                                .await?;
                            Ok::<EstablishedStream, RemoteError>(EstablishedStream {
                                stream: Box::new(stream),
                                path: TransportPath::Relay,
                                reliable: None,
                            })
                        };
                        tokio::pin!(direct_fut, relay_fut);

                        let mut direct_active = true;
                        let mut relay_active = true;
                        let mut relay_err: Option<RemoteError> = None;
                        let outcome: RemoteResult<EstablishedStream> = loop {
                            if !direct_active && !relay_active {
                                break Err(relay_err.unwrap_or_else(|| {
                                    RemoteError::Signaling("中继与直连建立均失败".to_owned())
                                }));
                            }
                            tokio::select! {
                                biased;
                                res = &mut direct_fut, if direct_active => {
                                    direct_active = false;
                                    match res {
                                        Ok(Some(established)) => break Ok(established),
                                        Ok(None) => {}
                                        Err(err) => {
                                            debug!(error = %err, "直连建立出错，继续等中继");
                                        }
                                    }
                                }
                                res = &mut relay_fut, if relay_active => {
                                    relay_active = false;
                                    match res {
                                        Ok(established) => break Ok(established),
                                        Err(err) => {
                                            debug!(error = %err, "中继建立失败，继续等直连");
                                            relay_err = Some(err);
                                        }
                                    }
                                }
                            }
                        };
                        let mut established = outcome?;
                        established.stream = bind_lease(&mut lease, established.stream);
                        log_done(established.path);
                        Ok(established)
                    }
                    None => {
                        // 信令无应答/被拒：直接走中继，不再等待。
                        self.notify_relay(&request.peer_name, &request.session_id)
                            .await?;
                        let stream = self
                            .connect_relay(&request.session_id, &request.early)
                            .await?;
                        log_done(TransportPath::Relay);
                        Ok(EstablishedStream {
                            stream: bind_lease(&mut lease, Box::new(stream)),
                            path: TransportPath::Relay,
                            reliable: None,
                        })
                    }
                }
            }
            Role::Controlled => self.establish_controlled(&request).await,
        }
    }

    /// 迁移能力判据：只受强制中继（kill switch）约束。
    ///
    /// **对称 NAT 不再一票否决**：直连（同内网 TCP）迁移与 NAT 分类无关。打洞分支在
    /// [`Self::migrate_controller`] / [`Self::migrate_controlled`] 里自行规避对称 NAT。
    fn migration_supported(&self) -> bool {
        !self.cfg.always_use_relay
    }

    /// 会话内路径迁移（v12）：只建立打洞/直连流，绝不回退中继、不碰 `NatCache`。
    async fn migrate(
        &self,
        request: MigrateRequest,
        role: Role,
    ) -> RemoteResult<EstablishedStream> {
        match role {
            Role::Controller => self.migrate_controller(&request).await,
            Role::Controlled => self.migrate_controlled(&request).await,
        }
    }
}

/// 按「IPv6 优先、IPv4 回退」直连目标 TCP 监听，返回首个成功连接的流。
///
/// 每个候选各给 `wait` 超时；全部失败时汇总原因返回 [`RemoteError::Signaling`]。
async fn connect_direct_prefer_v6(
    v6: Option<SocketAddr>,
    v4: Option<SocketAddr>,
    wait: Duration,
) -> RemoteResult<TcpStream> {
    let mut errors = Vec::new();
    for (label, addr) in [("IPv6", v6), ("IPv4", v4)] {
        let Some(addr) = addr else {
            continue;
        };
        match timeout(wait, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Ok(Err(err)) => {
                debug!(error = %err, %addr, "直连目标失败");
                errors.push(format!("{label} {addr}: {err}"));
            }
            Err(_) => {
                debug!(%addr, "直连超时");
                errors.push(format!("{label} {addr}: 超时"));
            }
        }
    }
    Err(RemoteError::Signaling(if errors.is_empty() {
        "直连失败：无可用候选地址".to_owned()
    } else {
        format!("直连失败（{}）", errors.join("；"))
    }))
}

/// 探测到 `remote` 的可达本机 IP（用于直连监听地址的对外呈现）。
async fn probe_local_ip(remote: SocketAddr) -> std::net::IpAddr {
    match TcpStream::connect(remote).await {
        Ok(stream) => stream
            .local_addr()
            .map_or_else(|_| std::net::IpAddr::from([0, 0, 0, 0]), |a| a.ip()),
        Err(_) => std::net::IpAddr::from([0, 0, 0, 0]),
    }
}
