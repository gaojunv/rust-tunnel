//! signal_server：汇合 / ID 服务器（rendezvous）。
//!
//! # 它做什么
//!
//! 汇合服务器是**信令通道**，不碰任何会话数据。它回答两个问题、撮合两种连接：
//!
//! 1. **「客户端 `x` 在哪？」**——客户端用 UDP 心跳（`RegisterPeer`）把自己的客户端名与当前公网地址登记上来。
//!    地址登记上来；服务器回「要不要重新上报公钥」（`RegisterPeerResponse.request_pk`）。
//!
//! 撮合分两条路：
//!
//! - **打洞**：A 发 `PunchHoleRequest`（自带客户端名 `requester_id` 与自报的 `udp_port`），
//!   服务器把 A 的地址推给 B（`PunchHole`）；B 回 `PunchHoleSent`，服务器把它转成
//!   `PunchHoleResponse` 推给 A。两端同时向对方发包，从而在各自的 NAT 上打出通路。
//!
//!   两处地址的取值是**刻意不同**的，不要「顺手统一」：`PunchHole.socket_addr` 必须是 A 的
//!   **信令 TCP 源地址**（B 原样回填它，服务器靠它在 `sinks` 里找到 A 那条连接、把应答推回去），
//!   而 `PunchHoleResponse.socket_addr` 必须是 B **已登记的 UDP 映射**——那才是能打出洞的地址，
//!   信令 TCP 的源地址只是个没人监听的临时端口。
//!
//!   对称地，B 反向打洞要用的 A 的 UDP 映射也以**服务器登记表**为准：服务器按
//!   `PunchHoleRequest.requester_id`（老客户端缺省时按来源 IP 的唯一在线对端兜底）查 A 的
//!   心跳登记地址，写进 `PunchHole.requester_udp_addr` 并覆盖 `udp_port`。A 自报的 `udp_port`
//!   只在查不到登记时兜底——老客户端只在构造时探测一次公网端口，NAT 重绑/多出口后自报值会
//!   陈旧，B 按陈旧端口反向开窗会让 A 真正的打洞包被 B 的 NAT 丢弃（表现为「B 没回握手」）。
//! - **中继**：打洞不可用时改走 [`crate::relay`]（relay_server）。A 发 `RequestRelay` 请服务器
//!   转给 B，B 用 `RelayResponse` 应答，服务器再转回 A。
//!
//! # 三个不对称之处（都是上游如此，不是笔误）
//!
//! - **请求走 TCP，推送走 UDP**。客户端对汇合服务器的请求（`PunchHoleRequest`、
//!   `RequestRelay`）走它自己那条长连接；而服务器**主动推给对端**的消息（`PunchHole`、
//!   `FetchLocalAddr`）走对端登记时用的 UDP 地址。对端收到推送后的应答
//!   （`PunchHoleSent`、`LocalAddr`）又走 TCP。
//! - **应答走 TCP 的是「请求方那条连接」**。`PunchHoleResponse` 只经 TCP 下发，地址取自
//!   A 发起请求时的**连接源地址**（编码进 `PunchHole.socket_addr`，由 B 原样回填），
//!   所以服务器不需要按 ID 找 A 的连接。
//! - **大多数消息处理完就断开连接**。只有 `PunchHoleRequest`、`RequestRelay` 与
//!   `RegisterTcpEndpoint` 之后连接保持（前者要等 `PunchHoleResponse` 回来；中继申请要等
//!   对端应答；TCP 端点登记要保持连接以保活 NAT 上的 TCP 映射，空闲超时由
//!   `tcp_idle_timeout` 处理），其余消息（含未知消息）处理完即关。客户端有自己的重连
//!   逻辑，这是上游的既定行为，本实现照做。
//! - **打洞候选只转发不校验**：`PunchHoleRequest.candidates` 与 `PunchHoleSent.candidates`
//!   由客户端自报，服务端截断到 `MAX_CANDIDATES` 条后原样放进 `PunchHole.requester_candidates`
//!   与 `PunchHoleResponse.peer_candidates`；若对端用 `RegisterTcpEndpoint` 登记过 TCP 打洞
//!   端点，还会在末尾追加一条服务端观测到的 TCP 候选。旧客户端忽略这些新字段，行为不变。
//!
//! # 安全相关的取舍
//!
//! - **UDP 上不接受** `PunchHoleRequest` / `PunchHoleSent` / `LocalAddr`：这三者若走 UDP，
//!   任何人都能构造一个源地址伪造的包，让服务器替他去打别人（UDP 反射/放大）。TCP 需要
//!   完成握手，源地址不可伪造，因此只保留 TCP 路径。
//! - **`ConfigureUpdate` 不接受**：上游只允许回环来源改配置。本项目的配置走 Web 管理面，
//!   所以直接不做，避免留一条隐蔽的配置改写入口。
//!
//! # 与上游的有意差异
//!
//! - **不发空的服务端列表**：上游在 `serial` 更高时下发 `ConfigUpdate`，即使列表为空。
//!   空的汇合服务器列表会让客户端把配置清空，所以本实现只在列表非空时下发
//!   （见 [`RendezvousServer::config_update_if_newer`]）。默认 `serial = 0`，本来就
//!   永远不会触发下发。
//! - **内网中继地址的选用条件**：本实现在「目标端在内网 **且** `local_ip` 非空」时即把
//!   `local_ip` 作为推荐中继下发，不与「强制中继 / 跨网」分支绑定；上游的同一覆盖只在
//!   该分支内生效。放宽触发条件后，同内网的一对端也能拿到内网中继地址；`local_ip` 的
//!   非空守卫则避免在未配置它时把中继地址清空（那会让客户端收到一个空的中继地址）。
//! - **TCP 连接的写半边常驻**：上游在首次下发后就把写半边从表里取走，之后该连接不能再被
//!   推送。本实现保留到连接结束，因此一条连接可以接受多次推送。
//! - **不实现回环文本控制台**（`blacklist-add` / `limit-speed` 等）与软件更新提示：
//!   前者与本项目 Web 管理面重复，后者本项目有自己的分发链路。
//! - **NAT 探测端口多一个 UDP 半边，且主 UDP 端口也应答 `TestNatRequest`**：上游只在
//!   NAT 探测端口的 **TCP** 半边应答。客户端要自判「是否在对称 NAT 后面」，唯一的办法是从
//!   同一个套接字向**两个不同目的端口**各探一次、比对观测到的源端口——对称 NAT 对每个
//!   `(源IP, 源端口, 目的)` 三元组独立映射，单一目的地看不出差别。两个端口都应答是小常数
//!   （刻意不带 `cu`），放大系数 < 1，反反射性质不因此受损。

use crate::addr::{self, try_into_v4};
use crate::frame::{FrameCodec, FrameError};
use crate::peer::{PeerRegistry, MAX_PEER_ID_LEN};
use crate::proto::{
    punch_hole_response, rendezvous_message, Candidate, FetchLocalAddr, LocalAddr, NatType,
    OnlineResponse, PunchHole, PunchHoleRequest, PunchHoleResponse, PunchHoleSent,
    RegisterPeerResponse, RegisterTcpEndpointResponse, RelayResponse, RendezvousMessage,
    TestNatResponse,
};
use bytes::BytesMut;
use prost::Message as _;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::codec::Decoder as _;
use tracing::{debug, info};

/// UDP 接收缓冲：够装下最大的登记消息，多出的部分由内核丢弃。
const MAX_DATAGRAM: usize = 64 * 1024;

/// NAT 类型探测端口只读一条消息，等这么久没来就关。
const NAT_TEST_TIMEOUT: Duration = Duration::from_secs(30);

/// 单次转发里候选地址的条数上限（含服务端追加的 TCP 端点候选）。
///
/// 候选由客户端自报，服务端只做转发，必须限制条数以免旧客户端/异常客户端用超长列表
/// 放大 UDP 推送体积。
const MAX_CANDIDATES: usize = 16;

/// 截断候选列表：超过 [`MAX_CANDIDATES`] 时只保留前 `MAX_CANDIDATES` 条。
fn truncate_candidates(mut candidates: Vec<Candidate>) -> Vec<Candidate> {
    candidates.truncate(MAX_CANDIDATES);
    candidates
}

/// 组装转发给对端的候选列表。
///
/// 先截断客户端自报候选；若服务端观测到了对端的 TCP 打洞端点且列表仍有空位，就在末尾追加
/// 一条 `kind=1`（server-reflexive）、`proto=1`（TCP）、`priority=100` 的候选——其地址
/// 取自 TCP 信令连接的源地址，是客户端无法伪造的。
fn build_forwarded_candidates(
    candidates: Vec<Candidate>,
    tcp_addr: Option<SocketAddr>,
) -> Vec<Candidate> {
    let mut out = truncate_candidates(candidates);
    if let Some(tcp_addr) = tcp_addr {
        if out.len() < MAX_CANDIDATES {
            out.push(Candidate {
                id: 0,
                kind: 1,
                proto: 1,
                addr: addr::encode(tcp_addr),
                priority: 100,
                generation: 0,
            });
        }
    }
    out
}

/// IPv4 网段，用于判定「这个地址是不是在同一个内网」。
///
/// 只有当掩码配好（例如 `192.168.0.0/16`）时才生效；不配则 [`RendezvousServer::is_lan`]
/// 恒为 `false`，内网判定退化为「双方公网 IP 是否相同」——对同一个 NAT 后面的两台机器
/// 依然成立，所以不配掩码也不是致命的。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mask {
    base: Ipv4Addr,
    prefix: u8,
}

/// [`Mask`] 的解析错误。
#[derive(Debug, thiserror::Error)]
#[error("invalid ipv4 CIDR `{0}`; expected e.g. 192.168.0.0/16")]
pub struct MaskError(String);

impl FromStr for Mask {
    type Err = MaskError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || MaskError(s.to_owned());
        let (base, prefix) = s.split_once('/').ok_or_else(invalid)?;
        let base: Ipv4Addr = base.parse().map_err(|_| invalid())?;
        let prefix: u8 = prefix.parse().map_err(|_| invalid())?;
        if prefix > 32 {
            return Err(invalid());
        }
        Ok(Self { base, prefix })
    }
}

impl Mask {
    /// 网段前缀长度。
    #[must_use]
    pub fn prefix(&self) -> u8 {
        self.prefix
    }

    /// 判断地址是否落在网段内。
    #[must_use]
    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        if self.prefix == 0 {
            return true;
        }
        let shift = u32::from(32 - self.prefix);
        let bits = if shift == 32 { 0 } else { u32::MAX << shift };
        u32::from(ip) & bits == u32::from(self.base) & bits
    }
}

/// 汇合服务器的运行时配置。
#[derive(Debug, Clone)]
pub struct RendezvousConfig {
    /// 推荐给客户端的中继服务器；为空表示让客户端用它自己配置的。
    pub relay_servers: Vec<String>,
    /// 本机在内网里的地址；内网直连场景下作为中继地址下发。
    pub local_ip: String,
    /// 内网网段；见 [`Mask`]。
    pub mask: Option<Mask>,
    /// 强制所有会话走中继，不打洞。
    pub always_use_relay: bool,
    /// TCP 信令连接的读空闲超时。
    pub tcp_idle_timeout: Duration,
}

impl Default for RendezvousConfig {
    fn default() -> Self {
        Self {
            relay_servers: Vec::new(),
            local_ip: String::new(),
            mask: None,
            always_use_relay: false,
            tcp_idle_timeout: Duration::from_secs(30),
        }
    }
}

/// 汇合服务器的累计计数。
#[derive(Debug, Default)]
pub struct RendezvousStats {
    /// 累计接受的 TCP 信令连接数。
    tcp_connections: AtomicU64,
    /// 累计处理的 UDP 数据报数。
    udp_datagrams: AtomicU64,
    /// 累计处理的心跳（`RegisterPeer`）数。
    heartbeats: AtomicU64,
    /// 累计收到的打洞请求数。
    punch_hole_requests: AtomicU64,
    /// 累计收到的中继申请数。
    relay_requests: AtomicU64,
    /// 累计被拒绝的请求数（key 不符、限流、格式非法）。
    rejected: AtomicU64,
}

impl RendezvousStats {
    /// 取一份一致的快照。
    #[must_use]
    pub fn snapshot(&self) -> RendezvousStatsSnapshot {
        let load = |v: &AtomicU64| v.load(Ordering::Relaxed);
        RendezvousStatsSnapshot {
            tcp_connections: load(&self.tcp_connections),
            udp_datagrams: load(&self.udp_datagrams),
            heartbeats: load(&self.heartbeats),
            punch_hole_requests: load(&self.punch_hole_requests),
            relay_requests: load(&self.relay_requests),
            rejected: load(&self.rejected),
        }
    }
}

/// [`RendezvousStats`] 的可序列化快照。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RendezvousStatsSnapshot {
    /// 累计 TCP 信令连接数。
    pub tcp_connections: u64,
    /// 累计 UDP 数据报数。
    pub udp_datagrams: u64,
    /// 累计心跳数。
    pub heartbeats: u64,
    /// 累计打洞请求数。
    pub punch_hole_requests: u64,
    /// 累计中继申请数。
    pub relay_requests: u64,
    /// 累计拒绝数。
    pub rejected: u64,
}

/// 处理完一条 TCP 信令消息后的动作。
struct Outcome {
    /// 要回写到**同一条**连接的消息。
    reply: Option<RendezvousMessage>,
    /// 是否保持连接。
    keep_open: bool,
}

impl Outcome {
    /// 保持连接、不回写。
    fn keep() -> Self {
        Self {
            reply: None,
            keep_open: true,
        }
    }

    /// 关闭连接、不回写。
    fn close() -> Self {
        Self {
            reply: None,
            keep_open: false,
        }
    }

    /// 回写一条消息后关闭连接。
    fn close_with(msg: RendezvousMessage) -> Self {
        Self {
            reply: Some(msg),
            keep_open: false,
        }
    }
}

/// 汇合服务器。
pub struct RendezvousServer {
    peers: Arc<PeerRegistry>,
    config: RendezvousConfig,
    stats: Arc<RendezvousStats>,
    /// TCP 连接的推送端，按对端的 TCP 源地址（v4 归一后）索引。
    sinks: Mutex<HashMap<SocketAddr, mpsc::UnboundedSender<RendezvousMessage>>>,
    /// 多中继时轮转选择的游标。
    relay_rotation: AtomicUsize,
}

/// NAT 探测应答（UDP 探测端口与 TCP 探测连接共用）：回报服务端看到的源端口与完整源地址。
///
/// 应答是小常数、放大系数 < 1，不携带任何会随配置变长的字段，也不写登记表。
/// `addr` 是服务端观测到的完整源地址（旧客户端忽略该字段）。
fn nat_probe_response(remote: SocketAddr) -> RendezvousMessage {
    RendezvousMessage::with(rendezvous_message::Union::TestNatResponse(
        TestNatResponse {
            port: i32::from(remote.port()),
            addr: addr::encode(remote),
        },
    ))
}

impl RendezvousServer {
    /// 构造汇合服务器。
    #[must_use]
    pub fn new(peers: Arc<PeerRegistry>, config: RendezvousConfig) -> Self {
        Self {
            peers,
            config,
            stats: Arc::new(RendezvousStats::default()),
            sinks: Mutex::new(HashMap::new()),
            relay_rotation: AtomicUsize::new(0),
        }
    }

    /// 对端登记表（管理面读取用）。
    #[must_use]
    pub fn peers(&self) -> Arc<PeerRegistry> {
        Arc::clone(&self.peers)
    }

    /// 共享计数句柄（管理面读取用）。
    #[must_use]
    pub fn stats(&self) -> Arc<RendezvousStats> {
        Arc::clone(&self.stats)
    }

    /// 主端口：同时服务信令 TCP 与心跳/推送 UDP，直到 `shutdown` 收到 `true`。
    ///
    /// 监听套接字由调用方绑定（本 crate 不硬编码地址，也不登记端口）。
    ///
    /// # Errors
    /// accept 或 `recv_from` 失败时返回该错误；`shutdown` 是正常返回路径。
    pub async fn serve_rendezvous(
        self: Arc<Self>,
        listener: TcpListener,
        udp: Arc<UdpSocket>,
        mut shutdown: watch::Receiver<bool>,
    ) -> io::Result<()> {
        info!(
            tcp = %listener.local_addr()?,
            udp = %udp.local_addr()?,
            "远程接入会合服务已启动"
        );
        let mut tasks: JoinSet<()> = JoinSet::new();
        let mut buf = vec![0u8; MAX_DATAGRAM];
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, remote) = accepted?;
                    let me = Arc::clone(&self);
                    let udp = Arc::clone(&udp);
                    tasks.spawn(async move {
                        if let Err(err) = me.serve_signaling(stream, remote, udp).await {
                            debug!(%remote, error = %err, "汇合信令连接结束");
                        }
                    });
                }
                received = udp.recv_from(&mut buf) => {
                    let (len, remote) = received?;
                    // 处理是内存操作 + 一次 UDP 回包，就地做完即可，不必为每个数据报起任务
                    // （起任务反而会让洪水流量把任务表撑大）。
                    if let Some(payload) = buf.get(..len) {
                        self.handle_datagram(&udp, payload, remote).await;
                    }
                }
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
        tasks.shutdown().await;
        info!("远程接入会合服务已停止");
        Ok(())
    }

    /// NAT 类型探测端口（主端口 - 1）：接受一条 TCP 消息后应答并关闭。
    ///
    /// 两种用途：`TestNatRequest` 让客户端看到自己出网后的源端口（与本地端口比较即可判定
    /// NAT 类型）；`OnlineRequest` 查询一批 ID 的在线位图。
    ///
    /// # Errors
    /// accept 失败时返回该错误；`shutdown` 是正常返回路径。
    pub async fn serve_nat_test(
        self: Arc<Self>,
        listener: TcpListener,
        mut shutdown: watch::Receiver<bool>,
    ) -> io::Result<()> {
        info!(addr = %listener.local_addr()?, "远程接入 NAT 探测端口已启动");
        let mut tasks: JoinSet<()> = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, remote) = accepted?;
                    let me = Arc::clone(&self);
                    tasks.spawn(async move {
                        if let Err(err) = me.serve_nat_test_connection(stream, remote).await {
                            debug!(%remote, error = %err, "NAT 探测连接结束");
                        }
                    });
                }
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
        tasks.shutdown().await;
        info!("远程接入 NAT 探测端口已停止");
        Ok(())
    }

    /// NAT 探测端口的 UDP 半边：**只**应答 `TestNatRequest`。
    ///
    /// 为什么与主端口的 `handle_datagram` 分开：那边会受理 `RegisterPeer`/`RegisterPk`
    /// 并把来源地址写进登记表。若 NAT 端口也受理它们，「面向 NAT 端口的映射」就会被
    /// 当成打洞用的映射写进 `peers`，污染对端拿到地址的语义。故这里只认 `TestNatRequest`，
    /// 其余一律静默丢弃——**不回复**，因此不会被当成反射/放大工具。
    async fn handle_nat_datagram(&self, udp: &UdpSocket, payload: &[u8], remote: SocketAddr) {
        let remote = try_into_v4(remote);
        let Some(msg) = crate::proto::decode_datagram(payload) else {
            debug!(%remote, "NAT 探测 UDP 数据报不是合法 protobuf，丢弃");
            return;
        };
        if matches!(
            msg.union,
            Some(rendezvous_message::Union::TestNatRequest(_))
        ) {
            self.send_datagram(udp, &nat_probe_response(remote), remote)
                .await;
        } else {
            debug!(%remote, "NAT 探测端口只应答 TestNatRequest，其余静默丢弃");
        }
    }

    /// NAT 探测端口的 UDP 监听循环（与 `serve_nat_test` 的 TCP 半边同端口号）。
    ///
    /// 客户端从**登记用的那个 UDP 套接字**向本端口发 `TestNatRequest`，据此比对两次
    /// 观测到的源端口以判断是否在对称 NAT 后面。
    ///
    /// # Errors
    /// `recv_from` 失败时返回该错误；`shutdown` 是正常返回路径。
    pub async fn serve_nat_udp(
        self: Arc<Self>,
        udp: Arc<UdpSocket>,
        mut shutdown: watch::Receiver<bool>,
    ) -> io::Result<()> {
        info!(addr = %udp.local_addr()?, "远程接入 NAT 探测端口（UDP）已启动");
        // 处理是内存操作 + 一次 UDP 回包，就地做完即可，不必为每个数据报起任务
        // （起任务反而会让洪水流量把任务表撑大）——与 `serve_rendezvous` 的 UDP 分支同理。
        let mut buf = vec![0u8; MAX_DATAGRAM];
        loop {
            tokio::select! {
                received = udp.recv_from(&mut buf) => {
                    let (len, remote) = received?;
                    if let Some(payload) = buf.get(..len) {
                        self.handle_nat_datagram(&udp, payload, remote).await;
                    }
                }
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
        info!("远程接入 NAT 探测端口（UDP）已停止");
        Ok(())
    }

    /// 服务一条信令 TCP 连接：读客户端请求、写服务器推送，直到任一方结束。
    async fn serve_signaling(
        self: Arc<Self>,
        stream: TcpStream,
        remote: SocketAddr,
        udp: Arc<UdpSocket>,
    ) -> io::Result<()> {
        self.stats.tcp_connections.fetch_add(1, Ordering::Relaxed);
        if let Err(err) = stream.set_nodelay(true) {
            debug!(error = %err, "设置 TCP_NODELAY 失败");
        }
        let key = try_into_v4(remote);
        let (tx, mut rx) = mpsc::unbounded_channel();
        // 先登记推送端再开始读：否则客户端「刚连上就发请求、服务端立刻要推回它」时
        // 可能找不到这条连接。
        self.sinks.lock().await.insert(key, tx);
        let result = self.signaling_loop(stream, remote, &udp, &mut rx).await;
        self.sinks.lock().await.remove(&key);
        result
    }

    /// 信令连接的读写循环。
    ///
    /// 读写用 `into_split` 的两半，这样「读客户端消息」与「写服务器推送」可以放进同一个
    /// `select!`，不必让两个分支争一个可变借用。
    async fn signaling_loop(
        &self,
        stream: TcpStream,
        remote: SocketAddr,
        udp: &UdpSocket,
        rx: &mut mpsc::UnboundedReceiver<RendezvousMessage>,
    ) -> io::Result<()> {
        let (mut reader, mut writer) = stream.into_split();
        let mut codec = FrameCodec::new();
        let mut buf = BytesMut::with_capacity(4096);
        loop {
            tokio::select! {
                pushed = rx.recv() => {
                    // 发送端在 serve_signaling 里随连接一起结束，收到 None 即该收尾。
                    let Some(msg) = pushed else { return Ok(()) };
                    write_message(&mut writer, &msg).await?;
                }
                read = timeout(self.config.tcp_idle_timeout, reader.read_buf(&mut buf)) => {
                    match read {
                        // 读空闲超时或对端关闭：连接结束。
                        Err(_) | Ok(Ok(0)) => return Ok(()),
                        Ok(Ok(_)) => {}
                        Ok(Err(err)) => return Err(err),
                    }
                    // 一次读取可能带多帧，全部处理。
                    while let Some(payload) = codec.decode(&mut buf)? {
                        let Ok(msg) = RendezvousMessage::decode(&payload[..]) else {
                            debug!(%remote, "信令消息不是合法 protobuf，断开");
                            return Ok(());
                        };
                        let outcome = self.handle_signaling(msg, remote, udp).await;
                        if let Some(reply) = outcome.reply {
                            write_message(&mut writer, &reply).await?;
                        }
                        if !outcome.keep_open {
                            debug!(%remote, "该消息处理完即关闭连接");
                            return Ok(());
                        }
                    }
                }
            }
        }
    }

    /// 处理一条 UDP 数据报（心跳与公钥登记，外加按上游约定明确忽略的几类）。
    async fn handle_datagram(&self, udp: &UdpSocket, payload: &[u8], remote: SocketAddr) {
        let remote = try_into_v4(remote);
        let Some(msg) = crate::proto::decode_datagram(payload) else {
            debug!(%remote, "UDP 数据报不是合法 protobuf，丢弃");
            return;
        };
        self.stats.udp_datagrams.fetch_add(1, Ordering::Relaxed);
        match msg.union {
            Some(rendezvous_message::Union::RegisterPeer(rp)) => {
                if rp.id.is_empty() || rp.id.len() > MAX_PEER_ID_LEN {
                    debug!(%remote, "心跳的 ID 为空或过长，丢弃");
                    return;
                }
                self.stats.heartbeats.fetch_add(1, Ordering::Relaxed);
                let _ = rp.serial;
                self.peers.register_peer(&rp.id, remote).await;
                self.send_datagram(
                    udp,
                    &RendezvousMessage::with(rendezvous_message::Union::RegisterPeerResponse(
                        RegisterPeerResponse {},
                    )),
                    remote,
                )
                .await;
            }
            // NAT 探测**也走主端口**：客户端要判「是否在对称 NAT 后面」，唯一的办法是从同一个
            // 套接字向**两个不同目的端口**各探一次、比对观测到的源端口——只探 NAT 探测端口是
            // 判不出来的（对称 NAT 对每个 `(源IP, 源端口, 目的)` 三元组独立映射，单一目的地
            // 看不出差别）。所以两个 UDP 端口都得应答。
            //
            // 反反射仍然成立：应答是小常数（见 `nat_probe_response`，刻意不带 `cu`），
            // 放大系数 < 1；且**不写登记表**，否则「面向主端口的映射」之外还会多出噪声。
            Some(rendezvous_message::Union::TestNatRequest(_)) => {
                self.send_datagram(udp, &nat_probe_response(remote), remote)
                    .await;
            }
            // 有意不支持：这三类若走 UDP，源地址可以伪造，服务器会变成反射/放大工具。
            Some(
                rendezvous_message::Union::PunchHoleRequest(_)
                | rendezvous_message::Union::PunchHoleSent(_)
                | rendezvous_message::Union::LocalAddr(_),
            ) => {
                self.stats.rejected.fetch_add(1, Ordering::Relaxed);
                debug!(%remote, "UDP 信令（打洞请求/结果/本地地址）不受支持，忽略");
            }
            _ => {}
        }
    }

    /// 处理一条 TCP 信令消息。
    async fn handle_signaling(
        &self,
        msg: RendezvousMessage,
        remote: SocketAddr,
        udp: &UdpSocket,
    ) -> Outcome {
        let remote = try_into_v4(remote);
        match msg.union {
            Some(rendezvous_message::Union::PunchHoleRequest(ph)) => {
                self.stats
                    .punch_hole_requests
                    .fetch_add(1, Ordering::Relaxed);
                // 保持连接：请求方要在这条连接上等 PunchHoleResponse 回来。
                Outcome {
                    reply: self.handle_punch_hole_request(remote, ph, udp).await,
                    keep_open: true,
                }
            }
            Some(rendezvous_message::Union::RequestRelay(rf)) => {
                self.stats.relay_requests.fetch_add(1, Ordering::Relaxed);
                self.forward_relay_request(remote, rf, udp).await;
                Outcome::keep()
            }
            Some(rendezvous_message::Union::PunchHoleSent(phs)) => {
                self.forward_punch_result(remote, phs).await;
                Outcome::close()
            }
            Some(rendezvous_message::Union::LocalAddr(la)) => {
                self.forward_local_addr(remote, la).await;
                Outcome::close()
            }
            Some(rendezvous_message::Union::RelayResponse(rr)) => {
                self.forward_relay_response(remote, rr).await;
                Outcome::close()
            }
            Some(rendezvous_message::Union::TestNatRequest(tar)) => {
                let _ = tar.serial;
                Outcome::close_with(nat_probe_response(remote))
            }
            Some(rendezvous_message::Union::RegisterTcpEndpoint(req)) => {
                // 服务端只认这条 TCP 连接的源地址，不采信客户端自报的任何地址字段。
                self.peers.register_tcp_endpoint(&req.id, remote).await;
                // 保持连接：连接不断，NAT 上的 TCP 映射才不会提前回收；空闲超时由
                // `tcp_idle_timeout` 统一处理。
                Outcome {
                    reply: Some(RendezvousMessage::with(
                        rendezvous_message::Union::RegisterTcpEndpointResponse(
                            RegisterTcpEndpointResponse {
                                addr: addr::encode(remote),
                            },
                        ),
                    )),
                    keep_open: true,
                }
            }
            // 未知或不该由服务端接收的消息：按上游行为直接关闭连接。
            _ => Outcome::close(),
        }
    }

    /// 打洞请求：把请求方的地址推给目标端，或回一个失败原因。
    ///
    /// 返回 `Some` 表示要回写给请求方（失败情形），`None` 表示已经把 `PunchHole` /
    /// `FetchLocalAddr` 推给目标端、正在等目标端应答。
    async fn handle_punch_hole_request(
        &self,
        remote: SocketAddr,
        mut ph: PunchHoleRequest,
        udp: &UdpSocket,
    ) -> Option<RendezvousMessage> {
        let Some(peer) = self.peers.lookup(&ph.id).await else {
            debug!(%remote, id = %ph.id, "打洞目标不存在");
            return Some(punch_failure(punch_hole_response::Failure::IdNotExist));
        };
        if !peer.is_online() {
            debug!(%remote, id = %ph.id, "打洞目标离线");
            return Some(punch_failure(punch_hole_response::Failure::Offline));
        }
        let peer_addr = peer.socket_addr;
        let peer_is_lan = self.is_lan(peer_addr);
        let remote_is_lan = self.is_lan(remote);
        let mut relay_server = self.pick_relay_server();
        // 目标端在内网：推荐它用本机内网地址上的中继。这个地址随消息发给**目标端自己**，
        // 所以按消息接收方（目标端）的可达性来选，而不是按请求方——请求方该用哪个中继
        // 由它自己那条连接上的应答携带。
        if peer_is_lan && !self.config.local_ip.is_empty() {
            relay_server.clone_from(&self.config.local_ip);
        }
        // 一方在内网、另一方在外网时打洞通常不可行，直接让客户端走中继。
        if self.config.always_use_relay || (peer_is_lan ^ remote_is_lan) {
            ph.nat_type = NatType::Symmetric.into();
        }
        // 同一个内网里打洞会被路由器丢掉（自己连自己），改由双方交换内网地址。
        // 客户端显式要求 `force_punch` 时忽略这个分支、照常下发 `PunchHole`（客户端已自行
        // 判断该走打洞，例如它拿到了可用的内网候选或想直接尝试）。
        let same_intranet =
            ((peer_is_lan && remote_is_lan) || peer_addr.ip() == remote.ip()) && !ph.force_punch;
        // 请求方（A，控制器）在服务端登记的 UDP 映射：由它的 `RegisterPeer` 心跳（≤15s 一次）
        // 观测刷新，**恒新鲜**——和 `PunchHoleResponse.socket_addr`（目标端 B 的登记映射）取自
        // 同一张表。B 反向打洞必须打向这个地址而不是 A 自报的 `udp_port`：A 的自报值可能陈旧
        // （老客户端只在构造时探测一次；NAT 重绑/多出口后与实际出包端口不一致），B 家宽若是
        // 端口受限 cone，打向错误端口的开窗会让 A 真正打过来的 SYN 被丢弃，表现为「B 没收到
        // 打洞包 / A 收不到握手应答」。优先按 `requester_id` 精确查；老客户端不带名字时按
        // 「来源 IP 下唯一在线对端」兜底；都没有时保留旧的 `udp_port` 行为。
        let requester_udp = self
            .requester_registered_udp(&ph.requester_id, remote.ip())
            .await;
        let socket_addr = addr::encode(remote);
        let msg = if same_intranet {
            debug!(%remote, id = %ph.id, %peer_addr, "同内网，索取内网地址");
            RendezvousMessage::with(rendezvous_message::Union::FetchLocalAddr(FetchLocalAddr {
                socket_addr,
                relay_server,
                // 请求方自报的 IPv6 信息原样透传（上游同名字段）。
                socket_addr_v6: ph.socket_addr_v6,
            }))
        } else {
            debug!(%remote, id = %ph.id, %peer_addr, requester_udp = ?requester_udp, "打洞请求");
            // `socket_addr` 一个字都不能动：`forward_punch_result` 靠目标端回显的它去
            // `sinks` 表里找请求方那条信令 TCP 连接（按信令源地址索引），改了应答就找不到路由。
            //
            // `socket_addr_v6` 是请求方自报的 IPv6 P2P 候选（中继服务端只暴露 IPv4 公网，
            // 观测不到 IPv6 源地址），原样透传给目标端，供目标端反向打洞 / 回传自身候选。
            //
            // `udp_port` / `requester_udp_addr`：查得到请求方登记映射时填登记值（`udp_port`
            // 同填成登记端口，老被控端也能受益），查不到才保留请求方自报的 `udp_port`。
            let (udp_port, requester_udp_addr) = match requester_udp {
                Some(addr) => (i32::from(addr.port()), addr::encode(addr)),
                None => (ph.udp_port, Vec::new()),
            };
            // 候选：截断请求方自报列表，并在末尾追加服务端观测到的请求方 TCP 打洞端点
            // （按 `requester_id` 查；老客户端不带名字时没有这一条）。
            let requester_tcp = if ph.requester_id.is_empty() {
                None
            } else {
                self.peers.lookup_tcp_endpoint(&ph.requester_id).await
            };
            let requester_candidates = build_forwarded_candidates(ph.candidates, requester_tcp);
            RendezvousMessage::with(rendezvous_message::Union::PunchHole(PunchHole {
                socket_addr,
                nat_type: ph.nat_type,
                relay_server,
                udp_port,
                socket_addr_v6: ph.socket_addr_v6,
                requester_udp_addr,
                requester_candidates,
                ..Default::default()
            }))
        };
        self.send_datagram(udp, &msg, peer_addr).await;
        None
    }

    /// 查请求方（控制器）登记在服务端的 UDP 映射地址。
    ///
    /// 顺序：① 按 `requester_id` 精确查（在线且端口非零才算）；② 老客户端没带名字（或没查到）
    /// 时按来源 IP 找「唯一在线对端」；③ 找不到或同 IP 多对端有歧义 → `None`（调用方回退
    /// 客户端自报的 `udp_port`）。
    async fn requester_registered_udp(
        &self,
        requester_id: &str,
        remote_ip: IpAddr,
    ) -> Option<SocketAddr> {
        if !requester_id.is_empty() {
            if let Some(view) = self.peers.lookup(requester_id).await {
                if view.is_online() && view.socket_addr.port() != 0 {
                    return Some(view.socket_addr);
                }
            }
        }
        self.peers.unique_online_by_ip(remote_ip).await
    }

    /// `RequestRelay`：把请求方地址填进消息，转发给目标端（UDP）。
    async fn forward_relay_request(
        &self,
        remote: SocketAddr,
        mut rf: crate::proto::RequestRelay,
        udp: &UdpSocket,
    ) {
        let Some(peer) = self.peers.lookup(&rf.id).await else {
            debug!(%remote, id = %rf.id, "中继目标不在登记表中，无法转发");
            return;
        };
        if !peer.is_online() {
            debug!(%remote, id = %rf.id, "中继目标离线，无法转发");
            return;
        }
        rf.socket_addr = addr::encode(remote);
        self.send_datagram(
            udp,
            &RendezvousMessage::with(rendezvous_message::Union::RequestRelay(rf)),
            peer.socket_addr,
        )
        .await;
    }

    /// `PunchHoleSent`：把它转成 `PunchHoleResponse` 推给请求方（TCP），并附上目标端公钥签名。
    async fn forward_punch_result(&self, remote: SocketAddr, phs: PunchHoleSent) {
        let Some(requester) = addr::decode(&phs.socket_addr) else {
            debug!(%remote, "PunchHoleSent 里的地址无法解出，忽略");
            return;
        };
        // 打洞目标要用目标端**已登记的 UDP 映射**，而不是它这条信令 TCP 连接的源地址——
        // 后者是个没人监听的临时端口，跨 NAT 下「拿到地址就直连」必然失败。
        //
        // `phs.id` 是发送方（被控端）自己的客户端名，
        // 所以用它查登记表拿到的正是它自己那条 UDP 映射。
        //
        // 未登记 UDP 映射时退回旧行为：用信令源地址。
        let punch_addr = match self.peers.lookup(&phs.id).await {
            Some(peer) if peer.socket_addr.port() != 0 => peer.socket_addr,
            _ => remote,
        };
        // 候选：截断目标端自报列表，并在末尾追加服务端观测到的目标端 TCP 打洞端点
        // （按 `phs.id` 查；未登记或已过期时不追加）。
        let target_tcp = self.peers.lookup_tcp_endpoint(&phs.id).await;
        let peer_candidates = build_forwarded_candidates(phs.candidates, target_tcp);
        let mut response = PunchHoleResponse {
            socket_addr: addr::encode(punch_addr),
            relay_server: phs.relay_server,
            // 目标端自报的 IPv6 P2P 候选原样透传（优先于 IPv4 的 `socket_addr` 由客户端决定）。
            socket_addr_v6: phs.socket_addr_v6,
            peer_candidates,
            ..Default::default()
        };
        if let Ok(nat_type) = NatType::try_from(phs.nat_type) {
            response.union = Some(punch_hole_response::Union::NatType(nat_type.into()));
        }
        debug!(%remote, %requester, id = %phs.id, "打洞结果转发给请求方");
        self.push_to_connection(
            RendezvousMessage::with(rendezvous_message::Union::PunchHoleResponse(response)),
            requester,
        )
        .await;
    }

    /// `LocalAddr`：把目标端的内网地址转成 `PunchHoleResponse`（`is_local` 置位）推给请求方。
    async fn forward_local_addr(&self, remote: SocketAddr, la: LocalAddr) {
        let Some(requester) = addr::decode(&la.socket_addr) else {
            debug!(%remote, "LocalAddr 里的地址无法解出，忽略");
            return;
        };
        let response = PunchHoleResponse {
            socket_addr: la.local_addr,
            relay_server: la.relay_server,
            // 目标端内网监听的 IPv6 候选原样透传（客户端优先尝试 IPv6 直连）。
            socket_addr_v6: la.socket_addr_v6,
            union: Some(punch_hole_response::Union::IsLocal(true)),
            ..Default::default()
        };
        debug!(%remote, %requester, id = %la.id, "内网地址转发给请求方");
        self.push_to_connection(
            RendezvousMessage::with(rendezvous_message::Union::PunchHoleResponse(response)),
            requester,
        )
        .await;
    }

    /// `RelayResponse`：签名对端公钥、校正中继地址，然后转给请求方。
    async fn forward_relay_response(&self, remote: SocketAddr, mut rr: RelayResponse) {
        let Some(requester) = addr::decode(&rr.socket_addr) else {
            debug!(%remote, "RelayResponse 里的地址无法解出，忽略");
            return;
        };
        // 不再把请求方自己的地址回显给它。
        rr.socket_addr = Vec::new();
        if !rr.relay_server.is_empty() {
            if self.is_lan(requester) {
                // 请求方在内网，中继地址要用内网可达的那一个。
                rr.relay_server.clone_from(&self.config.local_ip);
            } else if rr.relay_server == self.config.local_ip {
                rr.relay_server = self.pick_relay_server();
            }
        }
        debug!(%remote, %requester, "中继应答转发给请求方");
        self.push_to_connection(
            RendezvousMessage::with(rendezvous_message::Union::RelayResponse(rr)),
            requester,
        )
        .await;
    }

    /// 服务一条 NAT 探测连接：读一条消息、答一条、关闭。
    async fn serve_nat_test_connection(
        &self,
        stream: TcpStream,
        remote: SocketAddr,
    ) -> io::Result<()> {
        let (mut reader, mut writer) = stream.into_split();
        let mut codec = FrameCodec::new();
        let mut buf = BytesMut::with_capacity(1024);
        let msg = match timeout(
            NAT_TEST_TIMEOUT,
            read_message(&mut reader, &mut codec, &mut buf),
        )
        .await
        {
            Ok(Ok(Some(msg))) => msg,
            Ok(Ok(None)) | Err(_) => return Ok(()),
            Ok(Err(err)) => return Err(err),
        };
        let reply = match msg.union {
            Some(rendezvous_message::Union::TestNatRequest(tar)) => {
                let _ = tar.serial;
                nat_probe_response(remote)
            }
            Some(rendezvous_message::Union::OnlineRequest(or)) => {
                let states = self.peers.online_bitmap(&or.peers).await;
                RendezvousMessage::with(rendezvous_message::Union::OnlineResponse(OnlineResponse {
                    states,
                }))
            }
            _ => return Ok(()),
        };
        write_message(&mut writer, &reply).await
    }

    /// 挑一个中继服务器下发：单台直接用，多台轮转，没配则返回空串（让客户端自己决定）。
    fn pick_relay_server(&self) -> String {
        match self.config.relay_servers.as_slice() {
            [] => String::new(),
            [only] => only.clone(),
            many => {
                let idx = self.relay_rotation.fetch_add(1, Ordering::Relaxed) % many.len();
                many.get(idx).cloned().unwrap_or_default()
            }
        }
    }

    /// 地址是否落在配置的内网网段里；未配掩码时恒为 `false`。
    fn is_lan(&self, remote: SocketAddr) -> bool {
        let Some(mask) = self.config.mask else {
            return false;
        };
        match try_into_v4(remote) {
            SocketAddr::V4(v4) => mask.contains(*v4.ip()),
            SocketAddr::V6(_) => false,
        }
    }

    /// 把消息推给一条已建立的 TCP 信令连接；没有该连接时记录并丢弃。
    async fn push_to_connection(&self, msg: RendezvousMessage, target: SocketAddr) {
        let key = try_into_v4(target);
        let sender = self.sinks.lock().await.get(&key).cloned();
        if let Some(tx) = sender {
            if tx.send(msg).is_err() {
                debug!(%target, "对端的信令连接已结束，推送丢弃");
            }
        } else {
            // 请求方此时应该有一条等待中的连接；没有说明它已经断开或换了源地址。
            debug!(%target, "对端没有 TCP 信令连接，无法推送");
        }
    }

    /// 发一个 UDP 数据报（裸 protobuf，UDP 自带边界，不加帧前缀）。
    async fn send_datagram(&self, udp: &UdpSocket, msg: &RendezvousMessage, target: SocketAddr) {
        match udp
            .send_to(&crate::proto::encode_datagram(msg), target)
            .await
        {
            Ok(_) => {}
            Err(err) => debug!(%target, error = %err, "UDP 发送失败"),
        }
    }
}

/// 构造一条表示失败的 `PunchHoleResponse`。
fn punch_failure(failure: punch_hole_response::Failure) -> RendezvousMessage {
    RendezvousMessage::with(rendezvous_message::Union::PunchHoleResponse(
        PunchHoleResponse {
            failure: failure.into(),
            ..Default::default()
        },
    ))
}

/// 把一条控制消息按帧格式写出去。
async fn write_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &RendezvousMessage,
) -> io::Result<()> {
    let framed = crate::frame::frame(&msg.encode_to_vec()).map_err(to_io)?;
    writer.write_all(&framed).await
}

/// 从流里读一条控制消息；对端正常关闭时返回 `Ok(None)`。
async fn read_message<R: AsyncRead + Unpin>(
    reader: &mut R,
    codec: &mut FrameCodec,
    buf: &mut BytesMut,
) -> io::Result<Option<RendezvousMessage>> {
    loop {
        if let Some(payload) = codec.decode(buf)? {
            return RendezvousMessage::decode(&payload[..])
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
        }
        if reader.read_buf(buf).await? == 0 {
            return Ok(None);
        }
    }
}

/// 帧错误转 `io::Error`。
fn to_io(err: FrameError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::decode_datagram;

    /// 建一个默认配置的汇合服务 + 充当中继目标/捕获端的本地 UDP 套接字。
    async fn capture_server() -> (Arc<RendezvousServer>, UdpSocket, SocketAddr) {
        let server = Arc::new(RendezvousServer::new(
            Arc::new(PeerRegistry::new()),
            RendezvousConfig::default(),
        ));
        let sock = UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("绑定捕获套接字");
        let addr = sock.local_addr().expect("取本地地址");
        (server, sock, addr)
    }

    /// 收一条推给捕获端的消息并取出其中的 `PunchHole`。
    async fn recv_punch_hole(sock: &UdpSocket) -> Option<PunchHole> {
        let mut buf = vec![0u8; 2048];
        let (len, _from) = timeout(Duration::from_millis(500), sock.recv_from(&mut buf))
            .await
            .ok()?
            .ok()?;
        let msg = decode_datagram(&buf[..len])?;
        match msg.union {
            Some(rendezvous_message::Union::PunchHole(ph)) => Some(ph),
            _ => None,
        }
    }

    /// 新客户端（带 `requester_id`）：`PunchHole` 必须用请求方**登记的 UDP 映射**（含完整
    /// 地址，可跨多出口）覆盖自报的陈旧 `udp_port`，并把登记地址放进 `requester_udp_addr`。
    #[tokio::test]
    async fn punch_hole_uses_requester_registered_udp_mapping() {
        let (server, sock, capture) = capture_server().await;
        server.peers.register_peer("home", capture).await;
        let registered: SocketAddr = "203.0.113.9:5555".parse().expect("登记地址");
        server.peers.register_peer("office", registered).await;

        let ph = PunchHoleRequest {
            id: "home".to_owned(),
            requester_id: "office".to_owned(),
            udp_port: 1111, // 陈旧/自报错误端口
            ..Default::default()
        };
        let signaling_src: SocketAddr = "203.0.113.5:60000".parse().expect("信令源");
        assert!(server
            .handle_punch_hole_request(signaling_src, ph, &sock)
            .await
            .is_none());

        let pushed = recv_punch_hole(&sock)
            .await
            .expect("应向目标端推 PunchHole");
        assert_eq!(pushed.udp_port, 5555, "udp_port 应被登记映射端口覆盖");
        assert_eq!(
            addr::decode(&pushed.requester_udp_addr),
            Some(registered),
            "requester_udp_addr 应是完整的登记映射地址"
        );
        // 路由用 socket_addr 必须保持信令源地址，不能被登记地址替换。
        assert_eq!(addr::decode(&pushed.socket_addr), Some(signaling_src));
    }

    /// 老客户端（不带 `requester_id`）：按来源 IP 的唯一在线对端兜底命中登记映射。
    #[tokio::test]
    async fn punch_hole_old_requester_falls_back_to_unique_ip_registration() {
        let (server, sock, capture) = capture_server().await;
        server.peers.register_peer("home", capture).await;
        server
            .peers
            .register_peer("office", "203.0.113.5:5555".parse().expect("登记"))
            .await;

        let ph = PunchHoleRequest {
            id: "home".to_owned(),
            udp_port: 1111,
            ..Default::default()
        };
        let signaling_src: SocketAddr = "203.0.113.5:60000".parse().expect("信令源");
        assert!(server
            .handle_punch_hole_request(signaling_src, ph, &sock)
            .await
            .is_none());

        let pushed = recv_punch_hole(&sock).await.expect("应推 PunchHole");
        assert_eq!(pushed.udp_port, 5555);
        assert_eq!(
            addr::decode(&pushed.requester_udp_addr),
            Some("203.0.113.5:5555".parse().expect("登记"))
        );
    }

    /// 同 IP 有多个在线对端（歧义）或查无登记：保留请求方自报 `udp_port`，不发权威地址。
    #[tokio::test]
    async fn punch_hole_ambiguous_or_unknown_requester_keeps_reported_port() {
        let (server, sock, capture) = capture_server().await;
        server.peers.register_peer("home", capture).await;
        server
            .peers
            .register_peer("office-a", "203.0.113.5:5555".parse().expect("登记"))
            .await;
        server
            .peers
            .register_peer("office-b", "203.0.113.5:6666".parse().expect("登记"))
            .await;

        let ph = PunchHoleRequest {
            id: "home".to_owned(),
            udp_port: 1111,
            ..Default::default()
        };
        let signaling_src: SocketAddr = "203.0.113.5:60000".parse().expect("信令源");
        assert!(server
            .handle_punch_hole_request(signaling_src, ph, &sock)
            .await
            .is_none());

        let pushed = recv_punch_hole(&sock).await.expect("应推 PunchHole");
        assert_eq!(pushed.udp_port, 1111, "歧义时不得猜端口");
        assert_eq!(
            pushed.requester_udp_addr,
            Vec::<u8>::new(),
            "歧义时不给权威地址"
        );
    }

    /// 构造一条 UDP 候选（`kind=0`、`proto=0`），地址由字符串解析。
    fn candidate(id: u32, addr_str: &str, generation: u32) -> Candidate {
        Candidate {
            id,
            kind: 0,
            proto: 0,
            addr: addr::encode(addr_str.parse().expect("候选地址应可解析")),
            priority: id,
            generation,
        }
    }

    /// 收一条推给捕获端的消息，原样返回信封。
    async fn recv_message(sock: &UdpSocket) -> Option<RendezvousMessage> {
        let mut buf = vec![0u8; 4096];
        let (len, _from) = timeout(Duration::from_millis(500), sock.recv_from(&mut buf))
            .await
            .ok()?
            .ok()?;
        decode_datagram(&buf[..len])
    }

    /// 给指定地址挂一条假 TCP 信令连接，返回推送端的接收句柄。
    async fn attach_sink(
        server: &RendezvousServer,
        target: SocketAddr,
    ) -> mpsc::UnboundedReceiver<RendezvousMessage> {
        let (tx, rx) = mpsc::unbounded_channel();
        server.sinks.lock().await.insert(try_into_v4(target), tx);
        rx
    }

    /// 候选转发：`PunchHoleRequest.candidates` 应原样进入 `PunchHole.requester_candidates`。
    #[tokio::test]
    async fn punch_hole_forwards_requester_candidates() {
        let (server, sock, capture) = capture_server().await;
        server.peers.register_peer("home", capture).await;

        let ph = PunchHoleRequest {
            id: "home".to_owned(),
            candidates: vec![
                candidate(1, "192.168.1.10:21116", 3),
                candidate(2, "198.51.100.20:21116", 3),
            ],
            ..Default::default()
        };
        let signaling_src: SocketAddr = "203.0.113.5:60000".parse().expect("信令源");
        assert!(server
            .handle_punch_hole_request(signaling_src, ph, &sock)
            .await
            .is_none());

        let pushed = recv_punch_hole(&sock).await.expect("应推 PunchHole");
        assert_eq!(pushed.requester_candidates.len(), 2);
        let decoded: Vec<SocketAddr> = pushed
            .requester_candidates
            .iter()
            .filter_map(|c| addr::decode(&c.addr))
            .collect();
        assert_eq!(
            decoded,
            vec![
                "192.168.1.10:21116".parse::<SocketAddr>().expect("候选"),
                "198.51.100.20:21116".parse::<SocketAddr>().expect("候选"),
            ],
            "候选地址应与请求方自报一致且顺序不变"
        );
        assert_eq!(pushed.requester_candidates[0].generation, 3, "代际应透传");
        assert_eq!(pushed.requester_candidates[1].id, 2, "序号应透传");
    }

    /// 候选转发：`PunchHoleSent.candidates` 应原样进入 `PunchHoleResponse.peer_candidates`。
    #[tokio::test]
    async fn punch_hole_response_forwards_peer_candidates() {
        let (server, _sock, capture) = capture_server().await;
        server.peers.register_peer("home", capture).await;
        let signaling_src: SocketAddr = "203.0.113.5:60000".parse().expect("信令源");
        let mut rx = attach_sink(&server, signaling_src).await;

        let phs = PunchHoleSent {
            socket_addr: addr::encode(signaling_src),
            id: "home".to_owned(),
            candidates: vec![candidate(7, "198.51.100.30:40000", 2)],
            ..Default::default()
        };
        server.forward_punch_result(capture, phs).await;

        let msg = timeout(Duration::from_millis(500), rx.recv())
            .await
            .expect("应收到推送")
            .expect("通道未关闭");
        let Some(rendezvous_message::Union::PunchHoleResponse(resp)) = msg.union else {
            panic!("应为 PunchHoleResponse");
        };
        assert_eq!(resp.peer_candidates.len(), 1);
        assert_eq!(
            addr::decode(&resp.peer_candidates[0].addr),
            Some("198.51.100.30:40000".parse().expect("候选"))
        );
        assert_eq!(resp.peer_candidates[0].generation, 2);
        // 原有 UDP 映射登记逻辑不受影响：socket_addr 仍是目标端登记的 UDP 地址。
        assert_eq!(addr::decode(&resp.socket_addr), Some(capture));
    }

    /// 截断：客户端自报 20 条候选时，两个方向都只转发 `MAX_CANDIDATES` 条。
    #[tokio::test]
    async fn candidates_are_truncated_to_limit() {
        let (server, sock, capture) = capture_server().await;
        server.peers.register_peer("home", capture).await;
        let many: Vec<Candidate> = (0..20)
            .map(|i| candidate(i, &format!("198.51.100.{}:{}", i + 1, 30000 + i), 1))
            .collect();
        let ph = PunchHoleRequest {
            id: "home".to_owned(),
            candidates: many,
            ..Default::default()
        };
        let signaling_src: SocketAddr = "203.0.113.5:60000".parse().expect("信令源");
        assert!(server
            .handle_punch_hole_request(signaling_src, ph, &sock)
            .await
            .is_none());
        let pushed = recv_punch_hole(&sock).await.expect("应推 PunchHole");
        assert_eq!(pushed.requester_candidates.len(), MAX_CANDIDATES);

        let mut rx = attach_sink(&server, signaling_src).await;
        let many: Vec<Candidate> = (0..20)
            .map(|i| candidate(i, &format!("198.51.100.{}:{}", i + 1, 40000 + i), 1))
            .collect();
        let phs = PunchHoleSent {
            socket_addr: addr::encode(signaling_src),
            id: "home".to_owned(),
            candidates: many,
            ..Default::default()
        };
        server.forward_punch_result(capture, phs).await;
        let msg = timeout(Duration::from_millis(500), rx.recv())
            .await
            .expect("应收到推送")
            .expect("通道未关闭");
        let Some(rendezvous_message::Union::PunchHoleResponse(resp)) = msg.union else {
            panic!("应为 PunchHoleResponse");
        };
        assert_eq!(resp.peer_candidates.len(), MAX_CANDIDATES);
    }

    /// `force_punch`：同内网默认收 `FetchLocalAddr`；带 `force_punch` 时强制收 `PunchHole`。
    #[tokio::test]
    async fn force_punch_bypasses_same_intranet_branch() {
        let server = Arc::new(RendezvousServer::new(
            Arc::new(PeerRegistry::new()),
            RendezvousConfig {
                mask: Some("127.0.0.0/8".parse().expect("掩码应可解析")),
                ..Default::default()
            },
        ));
        let sock = UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("绑定捕获套接字");
        let capture = sock.local_addr().expect("取本地地址");
        server.peers.register_peer("home", capture).await;
        // 请求方与目标同 IP（且都在掩码内），构成同内网。
        let signaling_src: SocketAddr = "127.0.0.1:60000".parse().expect("信令源");

        let ph = PunchHoleRequest {
            id: "home".to_owned(),
            ..Default::default()
        };
        assert!(server
            .handle_punch_hole_request(signaling_src, ph, &sock)
            .await
            .is_none());
        let msg = recv_message(&sock).await.expect("应推 FetchLocalAddr");
        assert!(
            matches!(
                msg.union,
                Some(rendezvous_message::Union::FetchLocalAddr(_))
            ),
            "同内网且未强制时应下发 FetchLocalAddr"
        );

        let ph = PunchHoleRequest {
            id: "home".to_owned(),
            force_punch: true,
            ..Default::default()
        };
        assert!(server
            .handle_punch_hole_request(signaling_src, ph, &sock)
            .await
            .is_none());
        let msg = recv_message(&sock).await.expect("应推 PunchHole");
        assert!(
            matches!(msg.union, Some(rendezvous_message::Union::PunchHole(_))),
            "force_punch 应强制下发 PunchHole"
        );
    }

    /// `TestNatResponse.addr` 应携带服务端观测到的完整源地址且可解码。
    #[test]
    fn nat_probe_response_carries_decodable_addr() {
        let remote: SocketAddr = "203.0.113.5:40000".parse().expect("源地址");
        let msg = nat_probe_response(remote);
        let Some(rendezvous_message::Union::TestNatResponse(resp)) = msg.union else {
            panic!("应为 TestNatResponse");
        };
        assert_eq!(resp.port, 40000);
        assert!(!resp.addr.is_empty(), "addr 不应为空");
        assert_eq!(addr::decode(&resp.addr), Some(remote));
    }

    /// TCP 端点登记：信令入口应答观测地址并保持连接；两个方向的候选末尾都追加 TCP 候选。
    #[tokio::test]
    async fn register_tcp_endpoint_replies_and_appends_candidate() {
        let (server, sock, capture) = capture_server().await;
        server.peers.register_peer("home", capture).await;
        let office_tcp: SocketAddr = "203.0.113.5:5555".parse().expect("TCP 端点");
        let office_udp: SocketAddr = "203.0.113.5:5556".parse().expect("UDP 映射");
        server.peers.register_peer("office", office_udp).await;

        let reg = RendezvousMessage::with(rendezvous_message::Union::RegisterTcpEndpoint(
            crate::proto::RegisterTcpEndpoint {
                id: "office".to_owned(),
            },
        ));
        let outcome = server.handle_signaling(reg, office_tcp, &sock).await;
        assert!(outcome.keep_open, "TCP 端点登记后应保持连接");
        let reply = outcome.reply.expect("应回 RegisterTcpEndpointResponse");
        let Some(rendezvous_message::Union::RegisterTcpEndpointResponse(resp)) = reply.union else {
            panic!("应为 RegisterTcpEndpointResponse");
        };
        assert_eq!(addr::decode(&resp.addr), Some(office_tcp));
        assert_eq!(
            server.peers.lookup_tcp_endpoint("office").await,
            Some(office_tcp)
        );

        // PunchHole：自报 1 条 + 追加的请求方 TCP 候选。
        let ph = PunchHoleRequest {
            id: "home".to_owned(),
            requester_id: "office".to_owned(),
            candidates: vec![candidate(1, "10.0.0.2:21116", 1)],
            ..Default::default()
        };
        assert!(server
            .handle_punch_hole_request(office_tcp, ph, &sock)
            .await
            .is_none());
        let pushed = recv_punch_hole(&sock).await.expect("应推 PunchHole");
        assert_eq!(pushed.requester_candidates.len(), 2);
        let tcp = pushed.requester_candidates.last().expect("应有 TCP 候选");
        assert_eq!((tcp.kind, tcp.proto, tcp.priority), (1, 1, 100));
        assert_eq!(addr::decode(&tcp.addr), Some(office_tcp));

        // PunchHoleResponse：自报 1 条 + 追加的被控端 TCP 候选。
        let home_tcp: SocketAddr = "203.0.113.6:6666".parse().expect("TCP 端点");
        server.peers.register_tcp_endpoint("home", home_tcp).await;
        let mut rx = attach_sink(&server, office_tcp).await;
        let phs = PunchHoleSent {
            socket_addr: addr::encode(office_tcp),
            id: "home".to_owned(),
            candidates: vec![candidate(1, "10.0.0.3:21116", 1)],
            ..Default::default()
        };
        server.forward_punch_result(capture, phs).await;
        let msg = timeout(Duration::from_millis(500), rx.recv())
            .await
            .expect("应收到推送")
            .expect("通道未关闭");
        let Some(rendezvous_message::Union::PunchHoleResponse(resp)) = msg.union else {
            panic!("应为 PunchHoleResponse");
        };
        assert_eq!(resp.peer_candidates.len(), 2);
        let tcp = resp.peer_candidates.last().expect("应有 TCP 候选");
        assert_eq!((tcp.kind, tcp.proto, tcp.priority), (1, 1, 100));
        assert_eq!(addr::decode(&tcp.addr), Some(home_tcp));
    }
}
