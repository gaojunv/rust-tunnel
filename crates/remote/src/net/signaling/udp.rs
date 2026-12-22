//! UDP/TCP 数据面辅助：多套接字池、候选编解码、本地网络探测与后台 demux 任务。

use super::{
    encode_message, SignalingConfig, CLIENT_VERSION, MAX_WIRE_CANDIDATES, PUNCH_BACK_WINDOW,
    PUBLIC_PORT_REFRESH_INTERVAL, REGISTER_INTERVAL,
};
use crate::candidate::{
    self, build_local_candidates, CandidateKind, CandidateProto, LocalCandidate, RemoteCandidate,
    V6_SOCKET,
};
use crate::error::{RemoteError, RemoteResult};
use super::session_net::SessionNetwork;
use crate::nat::{
    classify, profile as nat_profile, NatClass, NatProfile, NAT_PROBE_TIMEOUT,
};
use crate::punch::{self, PunchRegistry};
use crate::reliable::{DatagramSender, ReliableStream};
use async_trait::async_trait;
use rust_tunnel_remote_access::addr;
use rust_tunnel_remote_access::proto::rendezvous_message::Union;
use rust_tunnel_remote_access::proto::{
    decode_datagram, encode_datagram, Candidate as WireCandidate, FetchLocalAddr, LocalAddr,
    PunchHole, PunchHoleSent, RegisterPeer, RegisterTcpEndpoint, RendezvousMessage, TestNatRequest,
};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU16, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::time::{interval, timeout, Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

// ───────────────────────── 本机 IPv6 候选地址（LAN 直连 / P2P 优先） ─────────────────────────

/// 本机可用于 IPv6 直连/打洞的地址选择结果。
#[derive(Debug, Clone, Default)]
pub(super) struct LocalIpv6 {
    /// 局域网直连候选：全局单播优先，其次 ULA（fc00::/7，站内可达）。
    direct: Option<Ipv6Addr>,
    /// 跨网 P2P 候选：只认全局单播（ULA 不能跨站点路由）。
    p2p: Option<Ipv6Addr>,
    /// 全部全局单播地址（多网卡/多前缀时作为多条候选，路由表选出的排最前）。
    globals: Vec<Ipv6Addr>,
}

/// 给本机 IPv6 地址分级：`Some(0)` 全局单播、`Some(1)` ULA、`None` 不可用。
///
/// 排除：
/// - 回环 / 未指定 / 多播 / IPv4-mapped（`::ffff:a.b.c.d`）；
/// - **链路本地 `fe80::/10`**：连接它必须带 scope id（网卡索引），而 `addr::encode`
///   只编码 16 字节地址 + 端口、不携带 scope id，宣告出去对端也拨不通；
/// - 6to4（`2002::/16`）与 Teredo（`2001:0000::/32`）：隧道封装地址，不适合作为直连候选。
pub(super) fn ipv6_rank(ip: Ipv6Addr) -> Option<u8> {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || ip.to_ipv4_mapped().is_some()
    {
        return None;
    }
    let segments = ip.segments();
    let first = segments[0];
    if (first & 0xffc0) == 0xfe80 {
        return None;
    }
    // 全局单播 2000::/3。
    if (first & 0xe000) == 0x2000 {
        if (first == 0x2001 && segments[1] == 0x0000) || first == 0x2002 {
            return None;
        }
        return Some(0);
    }
    // 唯一本地地址 fc00::/7。
    if (first & 0xfe00) == 0xfc00 {
        return Some(1);
    }
    None
}

/// 让内核按路由表选一个出网 IPv6 源地址（只 `connect` 不发送数据报）。
///
/// 多网卡/多前缀时，内核选出的默认源地址比网卡枚举顺序更可能是对端可回程的那个。
/// 没有 IPv6 默认路由（纯内网 ULA / 未开通 IPv6）时返回 `None`，由枚举结果兜底。
fn routed_local_ipv6() -> Option<Ipv6Addr> {
    const PROBES: [&str; 2] = ["[2001:4860:4860::8888]:53", "[2400:3200:baba::1]:53"];
    for probe in PROBES {
        let Ok(target) = probe.parse::<SocketAddr>() else {
            continue;
        };
        let Ok(sock) = std::net::UdpSocket::bind("[::]:0") else {
            continue;
        };
        if sock.connect(target).is_err() {
            continue;
        }
        if let Ok(local) = sock.local_addr() {
            if let IpAddr::V6(v6) = local.ip() {
                return Some(v6);
            }
        }
    }
    None
}

/// 枚举本机网卡并选出 LAN 直连 / P2P 的 IPv6 候选。
fn discover_local_ipv6() -> LocalIpv6 {
    let mut global = Vec::new();
    let mut ula = Vec::new();
    if let Ok(ifaces) = get_if_addrs::get_if_addrs() {
        for iface in ifaces {
            if let get_if_addrs::IfAddr::V6(v6) = iface.addr {
                match ipv6_rank(v6.ip) {
                    Some(0) => global.push(v6.ip),
                    Some(1) => ula.push(v6.ip),
                    _ => {}
                }
            }
        }
    }
    global.sort();
    global.dedup();
    ula.sort();
    ula.dedup();
    // 路由表选出的源地址排最前（先排序去重再前移，避免被 sort 挤走）。
    if let Some(routed) = routed_local_ipv6() {
        let front = match ipv6_rank(routed) {
            Some(0) => Some(&mut global),
            Some(1) => Some(&mut ula),
            _ => None,
        };
        if let Some(list) = front {
            if let Some(pos) = list.iter().position(|ip| *ip == routed) {
                list.remove(pos);
            }
            list.insert(0, routed);
        }
    }
    let p2p = global.first().copied();
    let direct = p2p.or_else(|| ula.first().copied());
    LocalIpv6 {
        direct,
        p2p,
        globals: global,
    }
}

/// 多套接字 UDP 池：IPv4 多条套接字（主 + 兄弟）+ 可选 IPv6 套接字，各自持有一条
/// [`PunchRegistry`]（`conn_id → 投递端`）。
///
/// # 为什么每条套接字要独立的 registry
///
/// 同一条 `conn_id` 的数据报可能从任一套接字到达；但可靠层回包必须用**收到该数据报的那条
/// 套接字**（同一个本地端口，NAT 映射才对得上）。独立 registry 让每条套接字各自把小
/// `rx` 丢给同一个会话的独立 `connect`/`accept` future，胜出的那条套接字锁存为会话链路。
pub(super) struct SocketPool {
    /// IPv4 套接字（index 0 为主套接字：登记/心跳/NAT 刷新）。
    pub(super) v4: Vec<Arc<UdpSocket>>,
    /// 每条 IPv4 套接字各自的打洞路由表。
    registries_v4: Vec<Arc<PunchRegistry>>,
    /// IPv6 UDP 套接字（双栈 P2P 用）。
    pub(super) v6: Option<Arc<UdpSocket>>,
    /// IPv6 套接字的打洞路由表。
    registry_v6: Option<Arc<PunchRegistry>>,
}

impl SocketPool {
    pub(super) fn new(v4: Vec<Arc<UdpSocket>>, v6: Option<Arc<UdpSocket>>) -> Self {
        let registries_v4 = v4.iter().map(|_| Arc::new(PunchRegistry::new())).collect();
        let registry_v6 = v6.as_ref().map(|_| Arc::new(PunchRegistry::new()));
        Self {
            v4,
            registries_v4,
            v6,
            registry_v6,
        }
    }

    /// 主 IPv4 套接字（池保证至少 1 条）。
    fn primary(&self) -> &Arc<UdpSocket> {
        &self.v4[0]
    }

    /// 所有可用套接字的 id（0..N-1 为 v4，v6 为 [`V6_SOCKET`]）。
    pub(super) fn socket_ids(&self) -> Vec<u8> {
        let mut ids: Vec<u8> = (0..self.v4.len())
            .filter_map(|idx| u8::try_from(idx).ok())
            .collect();
        if self.v6.is_some() {
            ids.push(V6_SOCKET);
        }
        ids
    }

    /// 取某条套接字对应的单套接字发送器（链路绑定本端端口）。
    pub(super) fn link_for(&self, socket: u8) -> Option<Arc<dyn DatagramSender>> {
        if socket == V6_SOCKET {
            self.v6.clone().map(|udp| udp as Arc<dyn DatagramSender>)
        } else {
            self.v4
                .get(usize::from(socket))
                .cloned()
                .map(|udp| udp as Arc<dyn DatagramSender>)
        }
    }

    /// 取某条套接字的打洞路由表。
    pub(super) fn registry_for(&self, socket: u8) -> Option<Arc<PunchRegistry>> {
        if socket == V6_SOCKET {
            self.registry_v6.clone()
        } else {
            self.registries_v4.get(usize::from(socket)).cloned()
        }
    }
}

#[async_trait]
impl DatagramSender for SocketPool {
    async fn send_datagram(&self, buf: &[u8], target: SocketAddr) -> std::io::Result<usize> {
        match target {
            SocketAddr::V4(_) => self.primary().send_to(buf, target).await,
            SocketAddr::V6(_) => match &self.v6 {
                Some(udp) => udp.send_to(buf, target).await,
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    "本端未启用 IPv6 UDP 套接字",
                )),
            },
        }
    }
}

/// 本端候选状态快照：构造期收集，后台端口刷新 / 端口映射可更新。
///
/// 用 `std::sync::Mutex` 保护可变槽位（只做极短赋值/拷贝，无 `await`），demux 任务与后台任务
/// 都能同步读取生成候选列表。
pub(super) struct CandidateState {
    /// 本机非回环 IPv4 地址（host 候选）。
    pub(super) host_v4: Vec<Ipv4Addr>,
    /// 每条 IPv4 套接字的本地端口（index = socket id）。
    pub(super) v4_local_ports: Vec<u16>,
    /// 每条 IPv4 套接字的服务端观测端口（主套接字那份同时是 `public_udp_port`）。
    pub(super) v4_public_ports: Vec<Arc<AtomicU16>>,
    /// 每条 IPv4 套接字的完整观测地址（服务端 `TestNatResponse.addr`；老服务端无此字段时保持 None）。
    pub(super) v4_public_addrs: StdMutex<Vec<Option<SocketAddr>>>,
    /// 全部全局 IPv6 地址。
    pub(super) v6_globals: Vec<Ipv6Addr>,
    /// IPv6 UDP 本地端口。
    pub(super) v6_udp_port: Option<u16>,
    /// UPnP/PCP 申请到的外部映射地址。
    pub(super) mapped: StdMutex<Option<SocketAddr>>,
}

impl CandidateState {
    /// 生成本端候选快照（去重、按优先级排序）。
    fn snapshot(&self) -> Vec<LocalCandidate> {
        let public_addrs = self
            .v4_public_addrs
            .lock()
            .map_or_else(|_| Vec::new(), |guard| guard.to_vec());
        let srflx: Vec<(u8, SocketAddr)> = public_addrs
            .iter()
            .enumerate()
            .filter_map(|(idx, addr)| {
                let socket = u8::try_from(idx).ok()?;
                addr.map(|addr| (socket, addr))
            })
            .collect();
        let mapped = self.mapped.lock().ok().and_then(|guard| *guard);
        build_local_candidates(
            &self.host_v4,
            self.v4_local_ports.first().copied().unwrap_or(0),
            &srflx,
            &self.v6_globals,
            self.v6_udp_port,
            mapped,
        )
    }

    /// 线上候选列表（截断到 [`MAX_WIRE_CANDIDATES`]）。
    pub(super) fn wire_candidates(&self) -> Vec<WireCandidate> {
        encode_candidates(&self.snapshot())
    }

    /// 更新某条 IPv4 套接字的服务端观测端口与完整地址。
    fn update_public(&self, idx: usize, port: u16, observed: Option<SocketAddr>) {
        if let Some(cell) = self.v4_public_ports.get(idx) {
            cell.store(port, AtomicOrdering::Relaxed);
        }
        if let Some(observed) = observed {
            if let Ok(mut guard) = self.v4_public_addrs.lock() {
                if let Some(slot) = guard.get_mut(idx) {
                    *slot = Some(observed);
                }
            }
        }
    }
}

/// 把本地候选编码成线上 `Candidate` 列表。
pub(super) fn encode_candidates(local: &[LocalCandidate]) -> Vec<WireCandidate> {
    let mut sorted = local.to_vec();
    sorted.sort_by_key(|c| c.priority);
    sorted.truncate(MAX_WIRE_CANDIDATES);
    sorted
        .into_iter()
        .enumerate()
        .filter_map(|(idx, c)| {
            Some(WireCandidate {
                id: u32::try_from(idx).ok()?,
                kind: candidate::kind_to_u32(c.kind),
                proto: candidate::proto_to_u32(c.proto),
                addr: addr::encode(c.addr),
                priority: c.priority,
                generation: 0,
            })
        })
        .collect()
}

/// 解码线上 `Candidate` 列表并排序去重；非法条目丢弃。
pub(super) fn decode_candidates(wire: &[WireCandidate]) -> Vec<RemoteCandidate> {
    let mut out: Vec<RemoteCandidate> = wire
        .iter()
        .filter_map(|w| {
            let kind = candidate::kind_from_u32(w.kind)?;
            let proto = candidate::proto_from_u32(w.proto)?;
            let addr = addr::decode(&w.addr)?;
            Some(RemoteCandidate {
                kind,
                proto,
                addr,
                priority: w.priority,
            })
        })
        .collect();
    candidate::sort_remote(&mut out);
    out
}

/// 枚举本机非回环、非链路本地 IPv4 地址（host 候选）。
pub(super) fn discover_host_v4() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    if let Ok(ifaces) = get_if_addrs::get_if_addrs() {
        for iface in ifaces {
            if let get_if_addrs::IfAddr::V4(v4) = iface.addr {
                if !v4.ip.is_loopback() && !v4.ip.is_unspecified() && !v4.ip.is_link_local() {
                    out.push(v4.ip);
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// 本机网络指纹（host IPv4 集合的 FNV-1a 哈希）：用于让打洞失败缓存随网络切换失效。
pub(super) fn network_fingerprint(host_v4: &[Ipv4Addr]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for ip in host_v4 {
        for byte in ip.octets() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

/// 单条 IPv4 套接字的 NAT 探测结果。
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct V4Probe {
    /// 服务端观测到的完整公网地址（新服务端在 `TestNatResponse.addr` 里给出）。
    pub(super) observed: Option<SocketAddr>,
    /// 对主端口探测观测到的源端口。
    pub(super) main_port: Option<u16>,
    /// 对 NAT 探测端口（`rendezvous_port - 1`）观测到的源端口（仅主套接字）。
    nat_port: Option<u16>,
}

/// 并发探测全部 IPv4 套接字：主套接字向主端口 + NAT 端口各探一次（分类映射行为），
/// 兄弟套接字只向主端口探一次（拿各自的公网映射端口）。
///
/// **必须在 demux 任务 spawn 之前调用**：它是这些套接字当前的唯一 `recv_from` 读者。
pub(super) async fn probe_v4_sockets(
    sockets: &[Arc<UdpSocket>],
    signal_server: SocketAddr,
    rendezvous_port: u16,
) -> (Vec<V4Probe>, NatClass, NatProfile) {
    let nat_port = rendezvous_port.checked_sub(1);
    let futs = sockets.iter().enumerate().map(|(idx, sock)| {
        let sock = Arc::clone(sock);
        let want_nat = idx == 0 && nat_port.is_some() && rendezvous_port >= 2;
        async move {
            let req_main = encode_datagram(&RendezvousMessage::with(Union::TestNatRequest(
                TestNatRequest { serial: 1 },
            )));
            let mut probe = V4Probe::default();
            if sock.send_to(&req_main, signal_server).await.is_err() {
                return probe;
            }
            if want_nat {
                if let Some(np) = nat_port {
                    let req_nat = encode_datagram(&RendezvousMessage::with(Union::TestNatRequest(
                        TestNatRequest { serial: 2 },
                    )));
                    let _ = sock
                        .send_to(&req_nat, SocketAddr::new(signal_server.ip(), np))
                        .await;
                }
            }
            let deadline = Instant::now() + NAT_PROBE_TIMEOUT;
            let mut buf = vec![0u8; 2048];
            while probe.main_port.is_none() || (want_nat && probe.nat_port.is_none()) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let Ok(Ok((len, from))) = timeout(remaining, sock.recv_from(&mut buf)).await else {
                    break;
                };
                if from.ip() != signal_server.ip() {
                    continue;
                }
                let Some(msg) = decode_datagram(&buf[..len]) else {
                    continue;
                };
                let Some(Union::TestNatResponse(resp)) = msg.union else {
                    continue;
                };
                let observed_port = u16::try_from(resp.port).ok();
                if from.port() == signal_server.port() {
                    probe.main_port = observed_port;
                    if let Some(addr) = addr::decode(&resp.addr) {
                        probe.observed = Some(addr);
                    }
                } else if want_nat && nat_port == Some(from.port()) {
                    probe.nat_port = observed_port;
                }
            }
            probe
        }
    });
    let probes: Vec<V4Probe> = futures_util::future::join_all(futs).await;
    let first = probes.first().copied().unwrap_or_default();
    let nat_class = classify(first.main_port, first.nat_port);
    let sibling_ports: Vec<u16> = probes.iter().skip(1).filter_map(|p| p.main_port).collect();
    let nat_profile = nat_profile(first.main_port, first.nat_port, &sibling_ports);
    (probes, nat_class, nat_profile)
}

/// 是否启用 TCP P2P（实验能力，默认开；测试与环境变量 `RUST_TUNNEL_TCP_P2P=0` 关闭）。
pub(super) fn tcp_p2p_enabled() -> bool {
    !cfg!(test) && std::env::var("RUST_TUNNEL_TCP_P2P").map_or(true, |value| value != "0")
}

/// 尽力绑定 IPv6 数据面资源：返回 `(v6 UDP、v6 P2P 候选、v6 TCP 监听、v6 直连候选、全部全局 v6)`。
///
/// 任意一项绑定失败（系统禁用 IPv6）只降级该项为 `None`，不影响 IPv4 路径。
pub(super) async fn bind_ipv6_endpoints() -> (
    Option<Arc<UdpSocket>>,
    Option<SocketAddr>,
    Option<TcpListener>,
    Option<SocketAddr>,
    Vec<Ipv6Addr>,
) {
    let udp_v6 = match UdpSocket::bind("[::]:0").await {
        Ok(sock) => Some(Arc::new(sock)),
        Err(err) => {
            debug!(error = %err, "IPv6 UDP 套接字绑定失败，IPv6 P2P 不可用");
            None
        }
    };
    let local_udp_v6_port = udp_v6
        .as_ref()
        .and_then(|sock| sock.local_addr().ok())
        .map(|addr| addr.port());
    let local_v6 = discover_local_ipv6();
    let p2p_v6_addr = local_v6
        .p2p
        .zip(local_udp_v6_port)
        .map(|(ip, port)| SocketAddr::new(IpAddr::V6(ip), port));

    let listener_v6 = match TcpListener::bind("[::]:0").await {
        Ok(l) => Some(l),
        Err(err) => {
            debug!(error = %err, "IPv6 直连监听绑定失败，IPv6 局域网直连不可用");
            None
        }
    };
    let direct_addr_v6 = local_v6
        .direct
        .zip(
            listener_v6
                .as_ref()
                .and_then(|l| l.local_addr().ok())
                .map(|addr| addr.port()),
        )
        .map(|(ip, port)| SocketAddr::new(IpAddr::V6(ip), port));
    (
        udp_v6,
        p2p_v6_addr,
        listener_v6,
        direct_addr_v6,
        local_v6.globals,
    )
}

/// 一个信令结果里的候选地址（旧字段 v4/v6 + 新候选列表）。
#[derive(Debug, Clone, Default)]
pub(super) struct PunchCandidates {
    /// IPv4 候选；`socket_addr` 字段解出的地址（兼容旧服务端）。
    pub(super) v4: Option<SocketAddr>,
    /// IPv6 候选；`socket_addr_v6` 字段解出的地址（新服务端透传，**优先尝试**）。
    pub(super) v6: Option<SocketAddr>,
    /// 新服务端透传的候选列表（`peer_candidates` / `requester_candidates`），已排序去重。
    pub(super) remote: Vec<RemoteCandidate>,
}

impl PunchCandidates {
    /// 用旧字段补齐候选列表（若新候选里没有对应地址）。
    pub(super) fn with_legacy(mut self) -> Self {
        let has = |remote: &Vec<RemoteCandidate>, addr: SocketAddr| {
            remote
                .iter()
                .any(|c| c.proto == CandidateProto::Udp && c.addr == addr)
        };
        if let Some(v4) = self.v4 {
            if !has(&self.remote, v4) {
                self.remote.push(RemoteCandidate {
                    kind: CandidateKind::ServerReflexive,
                    proto: CandidateProto::Udp,
                    addr: v4,
                    priority: candidate::PRIORITY_REFLEXIVE,
                });
            }
        }
        if let Some(v6) = self.v6 {
            if !has(&self.remote, v6) {
                self.remote.push(RemoteCandidate {
                    kind: CandidateKind::ServerReflexive,
                    proto: CandidateProto::Udp,
                    addr: v6,
                    priority: candidate::PRIORITY_V6,
                });
            }
        }
        candidate::sort_remote(&mut self.remote);
        self
    }
}

/// 打洞信令的两种结果（`PunchHoleResponse.socket_addr` **一个字段两种含义**，只能靠 oneof 判别）。
pub(super) enum PunchSignal {
    /// 同内网：该地址是目标端的**内网 TCP 监听地址** → 走 TCP 直连（优先 IPv6）。
    Local(PunchCandidates),
    /// 跨 NAT：该地址是目标端**已登记的 UDP 映射** → 走 UDP 打洞（优先 IPv6）。
    /// **绝不要**对它 `TcpStream::connect`（会白等满 [`super::DIRECT_CONNECT_TIMEOUT`] 才去尝试打洞）。
    Punch(PunchCandidates),
}

/// 被控端三个建立候选的胜出者。
pub(super) enum Candidate {
    /// UDP 打洞成功（已建立可靠层字节流 + 指标句柄）。
    Punch(ReliableStream),
    /// TCP 直连接入成功。
    Direct(TcpStream),
    /// 中继推送到达（后续再连 relay_server）。
    Relay,
}

/// 后台 demux 任务：**唯一**的 UDP `recv_from` 读者——UDP 心跳、服务端推送、打洞数据报全在这里分派。
///
/// # 每条数据报的分派顺序（**不可乱**）
///
/// 1. **可靠层数据报**：`peek_conn_id` 命中（前 4 字节 == `RTP1` 且长度 ≥ 27）→ 按 `conn_id` 路由。
///    命中即 `continue`。
/// 2. **未命中则继续往下走 protobuf 路径**（**不要直接丢**）。理由：`peek_conn_id` 只做廉价判定，
///    理论上存在首 4 字节恰为 `RTP1` 的合法会合消息；落回 protobuf 解析的代价是零（真打洞数据报
///    会解析失败被丢），却能保证**心跳路径逐字节不变**。
/// 3. **protobuf 路径**：与接线前**逐字节一致**，排最后。
///
/// # 安全不变量（配机械锁）
///
/// 未命中登记表的 `conn_id` **永远不被投递给任何会话、且永远不产生任何回复**（反反射）。解析失败
/// / 未知变体一律静默丢弃。
/// 主 IPv4 UDP 套接字的后台分发任务：心跳/登记、服务端推送、打洞数据报都在这里分派。
///
/// 兄弟套接字的打洞数据报由 [`udp_sibling_demux_task`] 各自分发；每条套接字的路由表独立
/// （见 [`SocketPool`]），确保回复走「收到包的那条套接字」。
///
/// # 每条数据报的分派顺序（**不可乱**）
///
/// 1. **可靠层数据报**：`peek_conn_id` 命中（前 4 字节 == `RTP1` 且长度 ≥ 27）→ 按 `conn_id` 路由。
/// 2. 未命中则继续走 protobuf 路径（心跳应答 / 服务端推送 / `PunchHole`）。
/// 3. 未命中登记表的 `conn_id` 永远不投递、不回复（反反射）。
#[expect(
    clippy::too_many_arguments,
    reason = "demux 任务需要持有套接字池、候选状态、配置、推送队列等协作句柄，拆结构体收益有限"
)]
pub(super) async fn udp_demux_task(
    pool: Arc<SocketPool>,
    candidates: Arc<CandidateState>,
    session_net: SessionNetwork,
    cfg: SignalingConfig,
    signal_server: SocketAddr,
    direct_addr: SocketAddr,
    direct_addr_v6: Option<SocketAddr>,
    p2p_v6_addr: Option<SocketAddr>,
    pushes: mpsc::UnboundedSender<RendezvousMessage>,
    cancel: CancellationToken,
) {
    let udp = Arc::clone(pool.primary());
    let registry = Arc::clone(&pool.registries_v4[0]);
    let mut ticker = interval(REGISTER_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // 公网端口刷新：首拍跳过（构造期的 `probe_v4_sockets` 刚探过一次），之后定期刷新全部 v4 套接字。
    let mut nat_refresh = interval(PUBLIC_PORT_REFRESH_INTERVAL);
    nat_refresh.set_missed_tick_behavior(MissedTickBehavior::Delay);
    nat_refresh.tick().await;
    let mut serial: i32 = 0;
    let mut buf = vec![0u8; 64 * 1024];

    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            _ = ticker.tick() => {
                serial = serial.wrapping_add(1);
                let msg = RendezvousMessage::with(Union::RegisterPeer(RegisterPeer {
                    id: cfg.self_name.clone(),
                    serial,
                }));
                if udp.send_to(&encode_datagram(&msg), signal_server).await.is_err() {
                    debug!("心跳发送失败");
                }
            }
            _ = nat_refresh.tick() => {
                // 从每条 v4 套接字各发一条探测，让服务端回报它们此刻的映射端口；应答由各自
                // 的 demux 收到并写回 CandidateState（主套接字在本任务、兄弟在各自任务）。
                let msg = RendezvousMessage::with(Union::TestNatRequest(TestNatRequest {
                    serial: 0,
                }));
                let datagram = encode_datagram(&msg);
                for sock in &pool.v4 {
                    if sock.send_to(&datagram, signal_server).await.is_err() {
                        debug!("公网端口刷新探测发送失败");
                    }
                }
            }
            received = udp.recv_from(&mut buf) => {
                let Ok((len, from)) = received else { continue };
                let Some(payload) = buf.get(..len) else { continue };

                // 1) 可靠层快速路径：magic 命中 → 按 conn_id 路由（未命中则落回 protobuf）。
                if let Some(conn_id) = punch::peek_conn_id(payload) {
                    if registry.route(conn_id, from, bytes::Bytes::copy_from_slice(payload)).await {
                        continue;
                    }
                }

                // 2/3) 控制消息路径（魔数 + 版本 + 消息体）。
                let Some(msg) = decode_datagram(payload) else { continue };
                match msg.union.clone() {
                    Some(Union::FetchLocalAddr(fla)) => {
                        // 同内网直连：回报本端监听地址（IPv4 + IPv6 候选，供对端优先 v6）。
                        tokio::spawn(reply_local_addr(
                            signal_server,
                            cfg.self_name.clone(),
                            direct_addr,
                            direct_addr_v6,
                            fla,
                        ));
                    }
                    Some(Union::RequestRelay(_)) => {
                        // 交给等待中的 establish；无人接收说明会话已结束。
                        let dropped = pushes.send(msg).is_err();
                        if dropped {
                            debug!("中继推送无人接收，丢弃");
                        }
                    }
                    Some(Union::TestNatResponse(resp)) if from.ip() == signal_server.ip() => {
                        // 周期刷新的观测端口：只认 signal_server 主端口的应答，防伪造改写本端
                        // 对外宣告的打洞端口（旧值保留到下一次成功样本，不因单次丢包清空）。
                        if let Ok(port) = u16::try_from(resp.port) {
                            if port != 0 {
                                candidates.update_public(0, port, addr::decode(&resp.addr));
                            }
                        }
                    }
                    Some(Union::PunchHole(ph)) => {
                        spawn_punch_hole_reply(
                            signal_server,
                            cfg.self_name.clone(),
                            p2p_v6_addr,
                            &pool,
                            &candidates,
                            &session_net,
                            &ph,
                        );
                    }
                    _ => {}
                }
            }
        }
    }
    debug!("UDP demux 任务结束");
}

/// 兄弟 IPv4 套接字（socket_id 1..N-1）的分发任务：只负责可靠层路由与 NAT 端口刷新应答。
pub(super) async fn udp_sibling_demux_task(
    socket_id: u8,
    pool: Arc<SocketPool>,
    candidates: Arc<CandidateState>,
    signal_server: SocketAddr,
    cancel: CancellationToken,
) {
    let idx = usize::from(socket_id);
    let Some(udp) = pool.v4.get(idx).cloned() else {
        return;
    };
    let Some(registry) = pool.registries_v4.get(idx).cloned() else {
        return;
    };
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            received = udp.recv_from(&mut buf) => {
                let Ok((len, from)) = received else { continue };
                let Some(payload) = buf.get(..len) else { continue };
                if let Some(conn_id) = punch::peek_conn_id(payload) {
                    let _ = registry.route(conn_id, from, bytes::Bytes::copy_from_slice(payload)).await;
                    continue;
                }
                // 刷新该套接字的服务端观测端口/地址（只认会合服务端来源）。
                if from.ip() != signal_server.ip() { continue; }
                let Some(msg) = decode_datagram(payload) else { continue };
                if let Some(Union::TestNatResponse(resp)) = msg.union {
                    if let Ok(port) = u16::try_from(resp.port) {
                        if port != 0 {
                            candidates.update_public(idx, port, addr::decode(&resp.addr));
                        }
                    }
                }
            }
        }
    }
    debug!("IPv4 兄弟套接字 demux 任务结束");
}

/// 处理服务端推送的 `PunchHole`：回 `PunchHoleSent` 并用**每条本地套接字**向请求方候选反向打洞。
///
/// 反向打洞的目标来自 `requester_candidates`（新服务端透传的多候选），并以旧字段
/// (`requester_udp_addr` / `udp_port` + 信令源 IP / `socket_addr_v6`) 兜底。每条本地套接字
/// 都要向候选出包：多套接字下控制器可能命中任意一条映射，对应套接字的 NAT 过滤窗必须打开。
fn spawn_punch_hole_reply(
    signal_server: SocketAddr,
    self_name: String,
    p2p_v6_addr: Option<SocketAddr>,
    pool: &Arc<SocketPool>,
    candidates: &Arc<CandidateState>,
    session_net: &SessionNetwork,
    ph: &PunchHole,
) {
    // 远端会话尝试接入：按需武装会话网络配置（路由器端口映射），映射就绪后再生成本端候选
    // 并回 `PunchHoleSent`，让控制器拿到映射地址；会话建立后由会话流租约继续持有，否则
    // 本次临时租约在反向打洞窗口结束后自动归还（最后一个租约归还即撤销映射）。
    let net = session_net.clone();
    let candidate_state = Arc::clone(candidates);
    let reply_ph = ph.clone();
    tokio::spawn(async move {
        let lease = net.acquire().await;
        let wire_candidates = candidate_state.wire_candidates();
        reply_punch_hole_sent(signal_server, self_name, p2p_v6_addr, reply_ph, wire_candidates)
            .await;
        tokio::time::sleep(PUNCH_BACK_WINDOW).await;
        drop(lease);
    });

    // 收集请求方 UDP 候选（IPv4/IPv6 各取前几个，限制总探测量）。
    let mut remote = decode_candidates(&ph.requester_candidates);
    let mut push_remote = |addr: SocketAddr, kind: CandidateKind, priority: u32| {
        if !remote
            .iter()
            .any(|c| c.proto == CandidateProto::Udp && c.addr == addr)
        {
            remote.push(RemoteCandidate {
                kind,
                proto: CandidateProto::Udp,
                addr,
                priority,
            });
        }
    };
    if let Some(v6) = addr::decode(&ph.socket_addr_v6).filter(SocketAddr::is_ipv6) {
        push_remote(v6, CandidateKind::ServerReflexive, candidate::PRIORITY_V6);
    }
    if let Some(auth) = addr::decode(&ph.requester_udp_addr).filter(SocketAddr::is_ipv4) {
        push_remote(
            auth,
            CandidateKind::ServerReflexive,
            candidate::PRIORITY_REFLEXIVE,
        );
    }
    let port = u16::try_from(ph.udp_port).ok().filter(|p| *p != 0);
    if let (Some(port), Some(ip)) = (port, addr::decode(&ph.socket_addr).map(|a| a.ip())) {
        push_remote(
            SocketAddr::new(ip, port),
            CandidateKind::ServerReflexive,
            candidate::PRIORITY_REFLEXIVE,
        );
    }
    candidate::sort_remote(&mut remote);
    let mut v4_targets: Vec<SocketAddr> = Vec::new();
    let mut v6_targets: Vec<SocketAddr> = Vec::new();
    for cand in &remote {
        if cand.proto != CandidateProto::Udp {
            continue;
        }
        match cand.addr {
            SocketAddr::V4(_) => {
                if v4_targets.len() < 4 && !v4_targets.contains(&cand.addr) {
                    v4_targets.push(cand.addr);
                }
            }
            SocketAddr::V6(_) => {
                if v6_targets.len() < 4 && !v6_targets.contains(&cand.addr) {
                    v6_targets.push(cand.addr);
                }
            }
        }
    }
    if let Some(link) = pool.link_for(V6_SOCKET) {
        for target in &v6_targets {
            tokio::spawn(punch::punch_back(
                Arc::clone(&link),
                *target,
                PUNCH_BACK_WINDOW,
            ));
        }
    }
    for idx in 0..pool.v4.len() {
        let Ok(socket) = u8::try_from(idx) else {
            continue;
        };
        let Some(link) = pool.link_for(socket) else {
            continue;
        };
        for target in &v4_targets {
            tokio::spawn(punch::punch_back(
                Arc::clone(&link),
                *target,
                PUNCH_BACK_WINDOW,
            ));
        }
    }
}

/// 回应 `PunchHole`：把本端 ID、**原样回显的请求方地址**与候选列表经 TCP 回报给 signal_server。
///
/// **`socket_addr` 必须原样回显 `ph.socket_addr`**：signal_server 的 `forward_punch_result` 靠解码它去
/// `sinks` 表（按信令 TCP 源地址索引）里找请求方那条连接。填错/填空就找不到路由，请求方永远
/// 收不到 `PunchHoleResponse`，于是白等满 [`super::DIRECT_SIGNAL_TIMEOUT`] 才回退中继。
///
/// 形状照抄既有 [`reply_local_addr`]：新建一条 TCP 连 signal_server、发一帧、不管应答。
pub(super) async fn reply_punch_hole_sent(
    signal_server: SocketAddr,
    self_name: String,
    p2p_v6_addr: Option<SocketAddr>,
    ph: PunchHole,
    candidates: Vec<WireCandidate>,
) {
    let Ok(mut stream) = TcpStream::connect(signal_server).await else {
        debug!("回报打洞结果时连接失败");
        return;
    };
    let msg = RendezvousMessage::with(Union::PunchHoleSent(PunchHoleSent {
        socket_addr: ph.socket_addr,
        id: self_name,
        version: CLIENT_VERSION.to_owned(),
        socket_addr_v6: p2p_v6_addr.map_or_else(Vec::new, addr::encode),
        candidates,
        ..Default::default()
    }));
    if let Ok(wire) = encode_message(&msg) {
        if stream.write_all(&wire).await.is_err() {
            warn!("回报打洞结果失败");
        }
    }
}

/// 回应 `FetchLocalAddr`：把本端内网监听地址经 TCP 回报给 signal_server。
pub(super) async fn reply_local_addr(
    signal_server: SocketAddr,
    self_name: String,
    direct_addr: SocketAddr,
    direct_addr_v6: Option<SocketAddr>,
    fla: FetchLocalAddr,
) {
    let Ok(mut stream) = TcpStream::connect(signal_server).await else {
        debug!("回报内网地址时连接失败");
        return;
    };
    let msg = RendezvousMessage::with(Union::LocalAddr(LocalAddr {
        socket_addr: fla.socket_addr,
        local_addr: addr::encode(direct_addr),
        id: self_name,
        version: CLIENT_VERSION.to_owned(),
        socket_addr_v6: direct_addr_v6.map_or_else(Vec::new, addr::encode),
        ..Default::default()
    }));
    if let Ok(wire) = encode_message(&msg) {
        if stream.write_all(&wire).await.is_err() {
            warn!("回报内网地址失败");
        }
    }
}

/// TCP P2P 端点登记保活循环：从固定本地端口连会合服务并保持连接，使服务端能观测并记录
/// 本端的公网 TCP 映射（`RegisterTcpEndpoint`），并周期性重连刷新。
pub(super) async fn tcp_endpoint_register_loop(
    signal_server: SocketAddr,
    self_name: String,
    local_port: u16,
    cancel: CancellationToken,
) {
    loop {
        if cancel.is_cancelled() {
            break;
        }
        if let Err(err) =
            register_tcp_endpoint_once(signal_server, &self_name, local_port, &cancel).await
        {
            debug!(error = %err, "TCP 打洞端点登记连接结束/失败，稍后重试");
        }
        tokio::select! {
            () = cancel.cancelled() => break,
            () = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
}

/// 建立一条绑定本地 `local_port` 的 TCP 连接向会合服务登记 TCP 端点，并保持到连接关闭/取消。
async fn register_tcp_endpoint_once(
    signal_server: SocketAddr,
    self_name: &str,
    local_port: u16,
    cancel: &CancellationToken,
) -> RemoteResult<()> {
    let sock = tokio::net::TcpSocket::new_v4()
        .map_err(|err| RemoteError::Signaling(format!("创建 TCP 端点套接字失败: {err}")))?;
    let _ = sock.set_reuseaddr(true);
    sock.bind(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        local_port,
    ))
    .map_err(|err| RemoteError::Signaling(format!("绑定 TCP 打洞端点失败: {err}")))?;
    let mut stream = sock
        .connect(signal_server)
        .await
        .map_err(|err| RemoteError::Signaling(format!("连接会合服务登记 TCP 端点失败: {err}")))?;
    let _ = stream.set_nodelay(true);
    let msg = RendezvousMessage::with(Union::RegisterTcpEndpoint(RegisterTcpEndpoint {
        id: self_name.to_owned(),
    }));
    let wire = encode_message(&msg)?;
    stream
        .write_all(&wire)
        .await
        .map_err(|err| RemoteError::Signaling(format!("发送 TCP 端点登记失败: {err}")))?;
    stream
        .flush()
        .await
        .map_err(|err| RemoteError::Signaling(format!("刷新 TCP 端点登记失败: {err}")))?;
    let mut buf = [0u8; 128];
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            read = stream.read(&mut buf) => match read {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            },
        }
    }
    Ok(())
}

/// IPv6 UDP 打洞数据报分发任务：只做可靠层 `conn_id` 路由（IPv6 独立路由表）。
///
/// signal_server 信令/心跳始终走 IPv4 套接字（中继服务端只暴露 IPv4 公网）。IPv6 套接字上只会收到
/// 对端的 P2P 打洞数据报；未命中登记表的包一律静默丢弃（反反射，与 v4 路径一致）。
pub(super) async fn udp_demux_v6_task(pool: Arc<SocketPool>, cancel: CancellationToken) {
    let Some(udp) = pool.v6.clone() else {
        return;
    };
    let Some(registry) = pool.registry_v6.clone() else {
        return;
    };
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            received = udp.recv_from(&mut buf) => {
                let Ok((len, from)) = received else { continue };
                let Some(payload) = buf.get(..len) else { continue };
                if let Some(conn_id) = punch::peek_conn_id(payload) {
                    let _ = registry
                        .route(conn_id, from, bytes::Bytes::copy_from_slice(payload))
                        .await;
                }
            }
        }
    }
    debug!("IPv6 UDP demux 任务结束");
}

/// 后台直连接受任务。
pub(super) async fn accept_task(
    listener: TcpListener,
    tx: mpsc::UnboundedSender<TcpStream>,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _addr)) => {
                        if tx.send(stream).is_err() {
                            break;
                        }
                    }
                    Err(err) => debug!(error = %err, "直连 accept 失败"),
                }
            }
        }
    }
    debug!("直连接受任务结束");
}
