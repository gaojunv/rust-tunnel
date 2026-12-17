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
//! - **打洞**：A 发 `PunchHoleRequest`（`udp_port` 里自报它本地的 UDP 端口），服务器把 A 的
//!   地址推给 B（`PunchHole`）；B 回 `PunchHoleSent`，服务器把它转成 `PunchHoleResponse`
//!   推给 A。两端同时向对方发包，从而在各自的 NAT 上打出通路。
//!
//!   两处地址的取值是**刻意不同**的，不要「顺手统一」：`PunchHole.socket_addr` 必须是 A 的
//!   **信令 TCP 源地址**（B 原样回填它，服务器靠它在 `sinks` 里找到 A 那条连接、把应答推回去），
//!   而 `PunchHoleResponse.socket_addr` 必须是 B **已登记的 UDP 映射**——那才是能打出洞的地址，
//!   信令 TCP 的源地址只是个没人监听的临时端口。signal_server 无从自行得知 A 的 UDP 端口（信令 TCP
//!   源端口 ≠ UDP 登记端口），所以由 A 在 `PunchHoleRequest.udp_port` 里自报、服务器原样透传。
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
//! - **大多数消息处理完就断开连接**。只有 `PunchHoleRequest` 与 `RequestRelay` 之后连接
//!   保持（前者要等 `PunchHoleResponse` 回来），其余消息（含未知消息）处理完即关。
//!   客户端有自己的重连逻辑，这是上游的既定行为，本实现照做。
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
    punch_hole_response, rendezvous_message, FetchLocalAddr, LocalAddr, NatType, OnlineResponse,
    PunchHole, PunchHoleRequest, PunchHoleResponse, PunchHoleSent, RegisterPeerResponse,
    RelayResponse, RendezvousMessage, TestNatResponse,
};
use bytes::BytesMut;
use prost::Message as _;
use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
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

/// NAT 探测在 **UDP** 上的应答：只回报服务端看到的源端口，**刻意不带配置更新**。
///
/// `cu` 会随汇合服务器列表变长，留着它「应答是小常数、放大系数 < 1」这条反反射属性就只是
/// 「当前 `serial` 恰好为 0」的巧合，而不是结构不变量——`serial` 一旦被配上非 0 值就会悄悄
/// 失效。TCP 半边（`serve_nat_test_connection`）照旧下发 `cu`，与上游客户端行为一致。
fn nat_probe_response(remote: SocketAddr) -> RendezvousMessage {
    RendezvousMessage::with(rendezvous_message::Union::TestNatResponse(
        TestNatResponse {
            port: i32::from(remote.port()),
            ..Default::default()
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
                Outcome::close_with(self.test_nat_response(remote))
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
        let same_intranet = (peer_is_lan && remote_is_lan) || peer_addr.ip() == remote.ip();
        let socket_addr = addr::encode(remote);
        let msg = if same_intranet {
            debug!(%remote, id = %ph.id, %peer_addr, "同内网，索取内网地址");
            RendezvousMessage::with(rendezvous_message::Union::FetchLocalAddr(FetchLocalAddr {
                socket_addr,
                relay_server,
                // 请求方自报的 IPv6 信息原样透传（上游同名字段）。
                socket_addr_v6: ph.socket_addr_v6,
                ..Default::default()
            }))
        } else {
            debug!(%remote, id = %ph.id, %peer_addr, "打洞请求");
            // `udp_port` 是请求方**自报**的本地 UDP 端口，透传给目标端后由它组成打洞地址
            // `(socket_addr 的 IP, udp_port)`。`0` 表示老客户端没报（此时目标端拿不到端口，
            // 只能退回今天的行为：打洞不可用、走中继）。
            //
            // `socket_addr` 一个字都不能动：`forward_punch_result` 靠目标端回显的它去
            // `sinks` 表里找请求方那条信令 TCP 连接（按信令源地址索引），改了应答就找不到路由。
            //
            // `socket_addr_v6` 是请求方自报的 IPv6 P2P 候选（中继服务端只暴露 IPv4 公网，
            // 观测不到 IPv6 源地址），原样透传给目标端，供目标端反向打洞 / 回传自身候选。
            RendezvousMessage::with(rendezvous_message::Union::PunchHole(PunchHole {
                socket_addr,
                nat_type: ph.nat_type,
                relay_server,
                udp_port: ph.udp_port,
                socket_addr_v6: ph.socket_addr_v6,
                ..Default::default()
            }))
        };
        self.send_datagram(udp, &msg, peer_addr).await;
        None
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
        let mut response = PunchHoleResponse {
            socket_addr: addr::encode(punch_addr),
            relay_server: phs.relay_server,
            // 目标端自报的 IPv6 P2P 候选原样透传（优先于 IPv4 的 `socket_addr` 由客户端决定）。
            socket_addr_v6: phs.socket_addr_v6,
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

    /// 构造 NAT 探测应答。
    fn test_nat_response(&self, remote: SocketAddr) -> RendezvousMessage {
        RendezvousMessage::with(rendezvous_message::Union::TestNatResponse(
            TestNatResponse {
                port: i32::from(remote.port()),
            },
        ))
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
                self.test_nat_response(remote)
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
