//! 客户端侧的 远程接入 会合/中继编排（数据面建立）。
//!
//! 复用 `rust-tunnel-remote-access` 的 `frame`/`proto`/`addr`，只实现**客户端**行为：
//!
//! # 服务端语义（照抄 `crates/remote-access`，不要凭记忆改）
//!
//! - 心跳 `RegisterPeer` 与 `RegisterPk` **只走 UDP** 到 signal_server 主端口（`rendezvous_port`）。
//! - 打洞/中继信令走主端口 **TCP**；`OnlineRequest` 只在主端口 **-1** 受理。
//! - 中继服务：两端各自 TCP 连中继端口，各发**恰好一帧** `RequestRelay{id, uuid}`，
//!   之后立即裸字节；**没有任何 ack**；按 **uuid 相同**配对；`pair_window`/`idle_timeout`
//!   都是 30s。第一到者最多在等待表里停 30s，期间其「帧后残留字节」会被缓存并在配对时
//!   补给对端——因此把 `RequestRelay` 与会话 `Hello` 写在**同一次 write** 可以省一个 RTT。
//! - 同内网直连：控制器发 `PunchHoleRequest` → 服务端推 `FetchLocalAddr` 给被控端 →
//!   被控端回 `LocalAddr`（带自己的内网地址）→ 服务端回 `PunchHoleResponse{is_local}` 给
//!   控制器 → 控制器直连该地址。
//! - 跨 NAT 打洞：控制器发 `PunchHoleRequest`（`udp_port` 填**公网观测端口**，见下）→ 服务端把
//!   请求方地址推给被控端（`PunchHole`，含请求方 `socket_addr` 与 `udp_port`）→ 被控端回
//!   `PunchHoleSent`（`socket_addr` **原样回显**请求方地址）**并反向打洞** → 服务端把目标端
//!   **已登记的 UDP 映射**转成 `PunchHoleResponse` 回给控制器那条信令连接 → 两端对打 UDP。
//!   路径由 `PunchHoleResponse.socket_addr` 是「内网 TCP 地址」还是「UDP 映射」经 oneof
//!   (`IsLocal(true)`) 区分。
//!
//! # 为什么 UDP 打洞**不需要**端口复用
//!
//! TCP 同时打开才要求两端在同一端口上收发（故需 SO_REUSEADDR/端口复用）；UDP 不需要——
//! 从**已注册的那个 UDP 套接字**向对端发一个数据报，就为「本端 → 对端」建立了一条 NAT 映射，
//! 对端从它自己的套接字发过来的包便能穿过本端 NAT（cone 下）。这正是 UDP 打洞比 TCP 同时打开
//! 简单的地方，也是本实现让 NAT 探测、demux、可靠层发送**共用同一个 UDP 套接字**的原因
//! （换了套接字，映射就对不上）。
//!
//! # 鉴权
//!
//! 不依赖任何服务端密钥或公钥签名：会话授权由控制通道下发的一次性 token 承担，
//! 两端在数据面握手时以 token 做 HMAC 证明（见 [`crate::auth`]）。

use crate::candidate::{
    self, add_predicted_targets, build_local_candidates, CandidateKind, CandidateProto,
    LocalCandidate, RemoteCandidate, V6_SOCKET,
};
use crate::error::{RemoteError, RemoteResult};
use crate::mapped;
use crate::nat::{
    classify, profile as nat_profile, NatCache, NatClass, NatProfile, NAT_PROBE_TIMEOUT,
};
use crate::punch::{self, PunchRegistry, PUNCH_BUDGET};
use crate::reliable::{self, DatagramRx, DatagramSender, ReliableStream};
use crate::tcp_punch::TcpPuncher;
use crate::transport::{
    EstablishRequest, EstablishedStream, MigrateRequest, Role, TransportEstablisher, TransportPath,
};
use async_trait::async_trait;
use bytes::BytesMut;
use futures_util::stream::{FuturesUnordered, StreamExt};
use hmac::{Hmac, Mac};
use rust_tunnel_common::protocol::RemoteParams;
use rust_tunnel_remote_access::addr;
use rust_tunnel_remote_access::frame::{frame, FrameCodec};
use rust_tunnel_remote_access::proto::punch_hole_response;
use rust_tunnel_remote_access::proto::rendezvous_message::Union;
use rust_tunnel_remote_access::proto::{
    decode_datagram, encode_datagram, Candidate as WireCandidate, FetchLocalAddr, LocalAddr,
    ProstMessage, PunchHole, PunchHoleRequest, PunchHoleSent, RegisterPeer, RegisterTcpEndpoint,
    RendezvousMessage, RequestRelay, TestNatRequest,
};
use sha2::Sha256;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tokio::time::{interval, timeout, Instant, MissedTickBehavior};
use tokio_util::codec::Decoder as _;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// 客户端版本串（非空即可；服务端据此决定是否对 `ID ‖ 公钥` 签名）。
const CLIENT_VERSION: &str = "1.2.2";

/// 心跳间隔；必须小于 signal_server 的 `REG_TIMEOUT`（30s）。
const REGISTER_INTERVAL: Duration = Duration::from_secs(15);

/// 刷新「服务端观测到的公网 UDP 端口」的间隔。
///
/// 构造期只探测一次；但 NAT 映射会随 **休眠唤醒 / 换网 / 路由器重拨 / NAT 超时** 变化。
/// 被控端自己的地址由 signal_server 的 `RegisterPeer` 心跳每 15s 刷新，控制器填进
/// `PunchHoleRequest.udp_port` 的却不能用启动时的旧值——否则对端会往一个已经不存在的
/// NAT 映射端口反向打洞，本端过滤窗口也只对错误端口开放，打洞必失败（典型现象：同一台
/// 机器做被控端能 P2P、做控制器就不行，直到重启客户端）。故每 5s 从同一个套接字发一次
/// `TestNatRequest`，用 `TestNatResponse` 刷新下面这个共享端口。
#[cfg(not(test))]
const PUBLIC_PORT_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// 测试里缩短刷新间隔，避免单测等 5 秒。
#[cfg(test)]
const PUBLIC_PORT_REFRESH_INTERVAL: Duration = Duration::from_millis(150);

/// 等待中继信令推送的最长时间（略小于中继的 `pair_window`）。
const RELAY_WAIT: Duration = Duration::from_secs(25);

/// 直连尝试的连接超时。
const DIRECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// 迁移直连前导帧的魔数（`RTMG`）。
const MIGRATION_HELLO_MAGIC: [u8; 4] = *b"RTMG";

/// 迁移直连前导帧的协议版本。
const MIGRATION_HELLO_VERSION: u8 = 1;

/// 迁移直连前导帧长度：魔数(4) + 版本(1) + 角色(1) + attempt(4) + MAC(32)。
const MIGRATION_HELLO_LEN: usize = 4 + 1 + 1 + 4 + 32;

/// 迁移直连前导交换的超时（写入与读取共享一个窗口）。
///
/// 本端先写、再读对端的前导，两端**都先写**，所以不会互相等（全双工）。
const MIGRATION_HELLO_TIMEOUT: Duration = Duration::from_secs(2);

/// HMAC-SHA256 类型别名。
type HmacSha256 = Hmac<Sha256>;

/// 等待 `PunchHoleResponse` 的超时（**不是** [`RELAY_WAIT`]，见下）。
///
/// # 它覆盖的是什么
///
/// 无论同内网还是跨 NAT，signal_server 都会回一条 `PunchHoleResponse`——只是路径不同：
///
/// - 同内网：`PunchHoleRequest` → 服务端推 `FetchLocalAddr` → 目标端回 `LocalAddr` → 服务端把
///   内网地址转成 `PunchHoleResponse{IsLocal(true)}` 回给请求方；
/// - 跨 NAT：`PunchHoleRequest` → 服务端推 `PunchHole` 给目标端 → 目标端回 `PunchHoleSent`（并
///   反向打洞）→ 服务端把它转成 `PunchHoleResponse` 回给请求方那条连接。
///
/// 所以这个超时覆盖的是「约 3 个 RTT」，不再是阶段 1 那句「跨 NAT 永远等不到应答」。
///
/// # 为什么必须远小于 `RELAY_WAIT`
///
/// 若这里沿用 `RELAY_WAIT`(25s)，而 signal_server 因网络故障/对端未登记而**真的**不回（例如
/// `PunchHoleRequest` 落到一个静默的服务端），控制器要空等 25s 才去发中继信令，而被控端的
/// `wait_relay_push(RELAY_WAIT)` 几乎同时超时 → **会话直接失败**，用户看到的是「卡在连接中」
/// 25 秒。故给它一个短窗口：拿不到就立刻回退中继。
///
/// # 预算不等式（打洞全链路）
///
/// 控制器最坏耗时 = `DIRECT_SIGNAL_TIMEOUT`(3s) + [`PUNCH_BUDGET`](3s) = **6s**，必须 **≪**
/// 被控端 `RELAY_WAIT`(25s)，否则会出现「控制器还在打洞、被控端已放弃转中继」的错位。
/// 配 `try_direct_gives_up_quickly_when_signal_server_never_answers` 锁定。
const DIRECT_SIGNAL_TIMEOUT: Duration = Duration::from_secs(3);

/// 打洞用 IPv4 UDP 套接字条数（主套接字 + 端口预测/多映射兄弟套接字）。
///
/// 测试里固定 1 条，避免既有假会合服务端用例被多条探测干扰；生产 3 条：多组独立 NAT 映射
/// 既是多一次命中机会，也为端口预测提供样本（移动端可后续按功耗调成 2）。
const UDP_SOCKET_COUNT: usize = if cfg!(test) { 1 } else { 3 };

/// 中继先行的"起跑延迟"：直连路径先独跑这么久，中继信令才发出。
///
/// 直连能在这个窗口内成功就直接用直连；否则中继立刻接管首帧，直连转为后台迁移尝试。
/// 既不让首帧等满打洞预算，也给低延迟直连留出赢面。
const RELAY_HEAD_START: Duration = Duration::from_millis(400);

/// 被控端收到中继推送后，给正在进行的直连/打洞留的短宽限。
const RELAY_DIRECT_GRACE: Duration = Duration::from_millis(600);

/// 被控端收到 `PunchHole` 后反向打洞（开 NAT 过滤窗）的总窗口。
///
/// 覆盖控制器并行检查 + 迁移的完整时间窗，不能像旧实现那样只持续一个
/// [`PUNCH_BUDGET`](3s)——否则控制器晚一点发出的 SYN 会落在已关闭的窗口外。
const PUNCH_BACK_WINDOW: Duration = Duration::from_secs(8);

/// 有 IPv6 候选时它先独跑的时间（保持"v6 优先"），失败或超时后再与 v4 并行。
const V6_HEAD_START: Duration = Duration::from_millis(350);

/// 线上候选列表上限（服务端同样按 16 截断）。
const MAX_WIRE_CANDIDATES: usize = 16;

/// 端口映射（UPnP/PCP）后台申请的总预算。
const MAP_PORT_TIMEOUT: Duration = Duration::from_millis(1500);

/// TCP P2P 同时打开的单次预算。
const TCP_PUNCH_BUDGET: Duration = Duration::from_secs(3);

/// 会合/中继客户端配置。
#[derive(Debug, Clone)]
pub struct SignalingConfig {
    /// 本端客户端名。
    pub self_name: String,
    /// 会合服务器主机（由控制通道下发的 `RemoteParams.rendezvous_host` 补齐）。
    pub host: String,
    /// 会合主端口。
    pub rendezvous_port: u16,
    /// 中继端口。
    pub relay_port: u16,
    /// 中继地址覆盖（空串 = 用 `host`）。
    pub relay_server: String,
    /// 是否强制走中继（跳过直连尝试）。
    pub always_use_relay: bool,
}

impl SignalingConfig {
    /// 从控制通道下发的 [`RemoteParams`] 与本端客户端名构造。
    #[must_use]
    pub fn from_params(params: &RemoteParams, self_name: String, local_host: &str) -> Self {
        let host = if params.rendezvous_host.is_empty() {
            local_host.to_owned()
        } else {
            params.rendezvous_host.clone()
        };
        Self {
            self_name,
            host,
            rendezvous_port: params.rendezvous_port,
            relay_port: params.relay_port,
            relay_server: params.relay_server.clone(),
            always_use_relay: params.always_use_relay,
        }
    }
}

/// 把一条会合消息编码成一帧线上字节。
fn encode_message(msg: &RendezvousMessage) -> RemoteResult<BytesMut> {
    frame(&msg.encode_to_vec())
        .map_err(|err| RemoteError::Signaling(format!("会合帧编码失败: {err}")))
}

/// 剥掉 `host` 里可能带的端口，只留主机部分。
///
/// GUI 传进来的 `server_host` 就是 `config.server`，即 `host:port`；而这里的端口由
/// [`RemoteParams`] 单独给出。若不剥离，`getaddrinfo` 会把 `"signal_server.example:8080"`
/// 整个当成主机名而解析失败，会话永远建不起来。
///
/// 同时处理 IPv6 字面量：`[::1]:8080` → `::1`；裸 `::1` 有多个冒号、右侧不是端口，
/// 原样返回。
fn strip_port(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    match host.rsplit_once(':') {
        Some((head, tail)) if !head.contains(':') && tail.parse::<u16>().is_ok() => head,
        _ => host,
    }
}

/// 从一次 DNS 解析结果里挑地址：**优先 IPv4**。
///
/// 会合/中继服务端只暴露 IPv4 公网（[`SignalingConfig`] 的 host/relay 均按此部署）。
/// 双栈域名的解析顺序由系统决定，若首条是 AAAA，直接取首条会让 signal_server/relay_server 连接打到不可达
/// 的 IPv6 地址上；因此这里显式优先 IPv4，只有纯 IPv6 部署（无 A 记录）才退回 IPv6。
fn prefer_ipv4(mut addrs: Vec<SocketAddr>) -> Option<SocketAddr> {
    if let Some(pos) = addrs.iter().position(SocketAddr::is_ipv4) {
        return Some(addrs.swap_remove(pos));
    }
    addrs.into_iter().next()
}

/// 解析主机 + 端口为套接字地址。
///
/// `host` 允许带端口（见 [`strip_port`]），带的端口会被忽略，以 `port` 为准。
async fn resolve(host: &str, port: u16) -> RemoteResult<SocketAddr> {
    let host = strip_port(host);
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|err| RemoteError::Signaling(format!("无法解析 {host}:{port}: {err}")))?
        .collect();
    prefer_ipv4(addrs).ok_or_else(|| RemoteError::Signaling(format!("{host}:{port} 无可用地址")))
}

// ───────────────────────── 本机 IPv6 候选地址（LAN 直连 / P2P 优先） ─────────────────────────

/// 本机可用于 IPv6 直连/打洞的地址选择结果。
#[derive(Debug, Clone, Default)]
struct LocalIpv6 {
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
fn ipv6_rank(ip: Ipv6Addr) -> Option<u8> {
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
struct SocketPool {
    /// IPv4 套接字（index 0 为主套接字：登记/心跳/NAT 刷新）。
    v4: Vec<Arc<UdpSocket>>,
    /// 每条 IPv4 套接字各自的打洞路由表。
    registries_v4: Vec<Arc<PunchRegistry>>,
    /// IPv6 UDP 套接字（双栈 P2P 用）。
    v6: Option<Arc<UdpSocket>>,
    /// IPv6 套接字的打洞路由表。
    registry_v6: Option<Arc<PunchRegistry>>,
}

impl SocketPool {
    fn new(v4: Vec<Arc<UdpSocket>>, v6: Option<Arc<UdpSocket>>) -> Self {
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
    fn socket_ids(&self) -> Vec<u8> {
        let mut ids: Vec<u8> = (0..self.v4.len())
            .filter_map(|idx| u8::try_from(idx).ok())
            .collect();
        if self.v6.is_some() {
            ids.push(V6_SOCKET);
        }
        ids
    }

    /// 取某条套接字对应的单套接字发送器（链路绑定本端端口）。
    fn link_for(&self, socket: u8) -> Option<Arc<dyn DatagramSender>> {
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
    fn registry_for(&self, socket: u8) -> Option<Arc<PunchRegistry>> {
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
struct CandidateState {
    /// 本机非回环 IPv4 地址（host 候选）。
    host_v4: Vec<Ipv4Addr>,
    /// 每条 IPv4 套接字的本地端口（index = socket id）。
    v4_local_ports: Vec<u16>,
    /// 每条 IPv4 套接字的服务端观测端口（主套接字那份同时是 `public_udp_port`）。
    v4_public_ports: Vec<Arc<AtomicU16>>,
    /// 每条 IPv4 套接字的完整观测地址（服务端 `TestNatResponse.addr`；老服务端无此字段时保持 None）。
    v4_public_addrs: StdMutex<Vec<Option<SocketAddr>>>,
    /// 全部全局 IPv6 地址。
    v6_globals: Vec<Ipv6Addr>,
    /// IPv6 UDP 本地端口。
    v6_udp_port: Option<u16>,
    /// UPnP/PCP 申请到的外部映射地址。
    mapped: StdMutex<Option<SocketAddr>>,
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
    fn wire_candidates(&self) -> Vec<WireCandidate> {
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
fn encode_candidates(local: &[LocalCandidate]) -> Vec<WireCandidate> {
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
fn decode_candidates(wire: &[WireCandidate]) -> Vec<RemoteCandidate> {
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
fn discover_host_v4() -> Vec<Ipv4Addr> {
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
fn network_fingerprint(host_v4: &[Ipv4Addr]) -> u64 {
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
struct V4Probe {
    /// 服务端观测到的完整公网地址（新服务端在 `TestNatResponse.addr` 里给出）。
    observed: Option<SocketAddr>,
    /// 对主端口探测观测到的源端口。
    main_port: Option<u16>,
    /// 对 NAT 探测端口（`rendezvous_port - 1`）观测到的源端口（仅主套接字）。
    nat_port: Option<u16>,
}

/// 并发探测全部 IPv4 套接字：主套接字向主端口 + NAT 端口各探一次（分类映射行为），
/// 兄弟套接字只向主端口探一次（拿各自的公网映射端口）。
///
/// **必须在 demux 任务 spawn 之前调用**：它是这些套接字当前的唯一 `recv_from` 读者。
async fn probe_v4_sockets(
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
fn tcp_p2p_enabled() -> bool {
    !cfg!(test) && std::env::var("RUST_TUNNEL_TCP_P2P").map_or(true, |value| value != "0")
}

/// 尽力绑定 IPv6 数据面资源：返回 `(v6 UDP、v6 P2P 候选、v6 TCP 监听、v6 直连候选、全部全局 v6)`。
///
/// 任意一项绑定失败（系统禁用 IPv6）只降级该项为 `None`，不影响 IPv4 路径。
async fn bind_ipv6_endpoints() -> (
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

/// 读一条带长度前缀帧的会合消息（复用 `remote_access::frame::FrameCodec` 的可变长头部解析）。
async fn read_message<R: AsyncRead + Unpin>(reader: &mut R) -> RemoteResult<RendezvousMessage> {
    let mut codec = FrameCodec::new();
    let mut buf = BytesMut::with_capacity(1024);
    loop {
        if let Some(payload) = codec
            .decode(&mut buf)
            .map_err(|err| RemoteError::Signaling(format!("会合帧解码失败: {err}")))?
        {
            return RendezvousMessage::decode(&payload[..])
                .map_err(|err| RemoteError::Signaling(format!("会合消息解码失败: {err}")));
        }
        let n = reader.read_buf(&mut buf).await?;
        if n == 0 {
            return Err(RemoteError::Signaling("信令连接提前关闭".to_owned()));
        }
    }
}

/// 一个信令结果里的候选地址（旧字段 v4/v6 + 新候选列表）。
#[derive(Debug, Clone, Default)]
struct PunchCandidates {
    /// IPv4 候选；`socket_addr` 字段解出的地址（兼容旧服务端）。
    v4: Option<SocketAddr>,
    /// IPv6 候选；`socket_addr_v6` 字段解出的地址（新服务端透传，**优先尝试**）。
    v6: Option<SocketAddr>,
    /// 新服务端透传的候选列表（`peer_candidates` / `requester_candidates`），已排序去重。
    remote: Vec<RemoteCandidate>,
}

impl PunchCandidates {
    /// 用旧字段补齐候选列表（若新候选里没有对应地址）。
    fn with_legacy(mut self) -> Self {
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
enum PunchSignal {
    /// 同内网：该地址是目标端的**内网 TCP 监听地址** → 走 TCP 直连（优先 IPv6）。
    Local(PunchCandidates),
    /// 跨 NAT：该地址是目标端**已登记的 UDP 映射** → 走 UDP 打洞（优先 IPv6）。
    /// **绝不要**对它 `TcpStream::connect`（会白等满 [`DIRECT_CONNECT_TIMEOUT`] 才去尝试打洞）。
    Punch(PunchCandidates),
}

/// 被控端三个建立候选的胜出者。
enum Candidate {
    /// UDP 打洞成功（已建立可靠层字节流 + 指标句柄）。
    Punch(ReliableStream),
    /// TCP 直连接入成功。
    Direct(TcpStream),
    /// 中继推送到达（后续再连 relay_server）。
    Relay,
}

// ───────────────────────── 迁移直连前导（v12 阶段 B） ─────────────────────────

/// 前导帧里的角色字节（0=控制器，1=被控端）。**线上契约，别改既有取值。**
const fn role_byte(role: Role) -> u8 {
    match role {
        Role::Controller => 0,
        Role::Controlled => 1,
    }
}

/// 本端角色的对端角色。
const fn peer_role(role: Role) -> Role {
    match role {
        Role::Controller => Role::Controlled,
        Role::Controlled => Role::Controller,
    }
}

/// `mac = HMAC-SHA256(hello_key, MAGIC ‖ version ‖ role ‖ attempt_be)`。
///
/// 覆盖魔数与版本是必须的：否则同一把密钥下，把帧头改成另一个版本/魔数的重放也能通过（MAC
/// 只看 attempt 与 role 时）。这里不引入 nonce——attempt 每次尝试唯一、且密钥本就不上数据面，
/// 重放一条**同 attempt** 的旧连接没有额外收益（它对应的正是同一轮迁移）。
fn migration_hello_mac(key: &[u8; 32], role: Role, attempt: u32) -> [u8; 32] {
    let Ok(mut mac) = HmacSha256::new_from_slice(key) else {
        // HMAC 接受任意长度密钥，构造失败实际不可能；返回全零必然通不过校验（fail-closed）。
        return [0u8; 32];
    };
    mac.update(&MIGRATION_HELLO_MAGIC);
    mac.update(&[MIGRATION_HELLO_VERSION]);
    mac.update(&[role_byte(role)]);
    mac.update(&attempt.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// 组装一条前导帧：
/// `"RTMG"(4) | version=1(1) | role(1) | attempt BE(4) | mac(32)`。
fn migration_hello_frame(key: &[u8; 32], role: Role, attempt: u32) -> [u8; MIGRATION_HELLO_LEN] {
    let mut frame = [0u8; MIGRATION_HELLO_LEN];
    frame[..4].copy_from_slice(&MIGRATION_HELLO_MAGIC);
    frame[4] = MIGRATION_HELLO_VERSION;
    frame[5] = role_byte(role);
    frame[6..10].copy_from_slice(&attempt.to_be_bytes());
    frame[10..].copy_from_slice(&migration_hello_mac(key, role, attempt));
    frame
}

/// 校验一条对端前导帧：魔数、版本、**对端角色**、**期望的 attempt**、MAC（常数时间）。
///
/// 任何一项不符都返回 `false`：被控端据此丢弃这条 TCP 连接并继续等下一条，而不是把无关连接
/// 当成迁移流装进会话（那会让会话在提交点之前就因首帧 AEAD 失败而断掉）。
fn verify_migration_hello(
    bytes: &[u8],
    key: &[u8; 32],
    expect_attempt: u32,
    expect_peer_role: Role,
) -> bool {
    if bytes.len() != MIGRATION_HELLO_LEN || bytes[..4] != MIGRATION_HELLO_MAGIC {
        return false;
    }
    if bytes[4] != MIGRATION_HELLO_VERSION {
        return false;
    }
    let role = match bytes[5] {
        0 => Role::Controller,
        1 => Role::Controlled,
        _ => return false,
    };
    if role != expect_peer_role {
        return false;
    }
    let Ok(attempt) = <[u8; 4]>::try_from(&bytes[6..10]) else {
        return false;
    };
    if u32::from_be_bytes(attempt) != expect_attempt {
        return false;
    }
    let Ok(mut mac) = HmacSha256::new_from_slice(key) else {
        return false;
    };
    // MAC 的输入恰是帧头 10 字节（魔数 ‖ 版本 ‖ 角色 ‖ attempt）。
    mac.update(&bytes[..10]);
    // `verify_slice` 是常数时间比对且自带长度校验（与 `crate::auth` 一致）。
    mac.verify_slice(&bytes[10..]).is_ok()
}

/// 在一条裸 TCP 上交换迁移前导：先写本端帧，再读并校验对端帧。
///
/// # 为什么直连需要它
///
/// 直连监听端口对任何能到达它的机器都是敞开的（同内网、甚至被端口转发到公网）。若不先证明
/// 「这条连接确实来自持有会话 token 的对端」，任何一条无关连接都会被 `install_pending` 当成
/// 迁移流，随后会话在首帧 AEAD 上失败——而**这个问题在提交点之前就会把会话搞死**，与
/// 「迁移失败可安全放弃」的不变量直接冲突。前导把流绑定到 `token` + `attempt`，让被控端能在
/// 装流之前拒掉不匹配的连接。
///
/// 写与读共享 [`MIGRATION_HELLO_TIMEOUT`] 一个窗口；两端都先写，所以全双工下不会互相等。
async fn exchange_migration_hello(
    stream: &mut TcpStream,
    req: &MigrateRequest,
    role: Role,
) -> RemoteResult<()> {
    let frame = migration_hello_frame(&req.hello_key, role, req.attempt);
    let exchange = async {
        stream.write_all(&frame).await?;
        stream.flush().await?;
        let mut peer = [0u8; MIGRATION_HELLO_LEN];
        stream.read_exact(&mut peer).await?;
        if !verify_migration_hello(&peer, &req.hello_key, req.attempt, peer_role(role)) {
            return Err(RemoteError::Signaling("迁移直连前导校验失败".to_owned()));
        }
        Ok(())
    };
    match timeout(MIGRATION_HELLO_TIMEOUT, exchange).await {
        Ok(res) => res,
        Err(_) => Err(RemoteError::Signaling("迁移直连前导交换超时".to_owned())),
    }
}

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
    p2p_v6_addr: Option<SocketAddr>,
    /// 服务端观测到的**公网** UDP 源端口（0 = 尚无样本）。构造期探测初值，之后由 demux
    /// 周期刷新（见 [`PUBLIC_PORT_REFRESH_INTERVAL`]）。见 [`Self::udp_port_for_peer`]。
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
    candidate_state: Arc<CandidateState>,
    /// TCP P2P 同时打开端点（实验能力；绑定失败或禁用时为 None）。
    tcp_puncher: Option<Arc<TcpPuncher>>,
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
    /// TCP 端点登记保活任务（仅启用 TCP P2P 且登记端点成功时）。
    _tcp_register: Option<JoinHandle<()>>,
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
    async fn new_with_udp_count(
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

        let registration = tokio::spawn(udp_demux_task(
            Arc::clone(&pool),
            Arc::clone(&candidate_state),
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

        // 路由器端口映射（UPnP IGD / NAT-PMP / PCP）：best-effort 后台跑，不阻塞构造与会话。
        // 测试不发起真实 SSDP/HTTP 探测，避免拖慢/污染单测。
        if !cfg!(test) {
            let mapped_state = Arc::clone(&candidate_state);
            let mapped_cancel = cancel.clone();
            let mapped_local_port = local_udp_port;
            drop(tokio::spawn(async move {
                let mapped = tokio::select! {
                    () = mapped_cancel.cancelled() => return,
                    mapped = mapped::map_udp_port(mapped_local_port, MAP_PORT_TIMEOUT) => mapped,
                };
                let Some(mapped) = mapped else { return };
                if mapped.local_port == mapped_local_port {
                    if let Ok(mut guard) = mapped_state.mapped.lock() {
                        *guard = Some(mapped.external);
                    }
                    debug!(external = %mapped.external, local_port = mapped.local_port, "路由器端口映射成功，已加入候选");
                }
                // 映射随传输生命周期存活：传输销毁（重建 / 程序退出）时主动撤销路由器规则，
                // 不等 3600s 租约到期。进程直接退出时由 `mapped` 模块的 atexit 钩子同步兜底。
                mapped_cancel.cancelled().await;
                mapped.release().await;
            }));
        }

        // TCP P2P 同时打开端点 + 向会合服务登记固定本地端口的公网 TCP 映射（保活连接）。
        let tcp_puncher = if tcp_p2p_enabled() {
            TcpPuncher::bind()
        } else {
            None
        };
        let tcp_register = tcp_puncher.as_ref().map(|puncher| {
            tokio::spawn(tcp_endpoint_register_loop(
                signal_server,
                cfg.self_name.clone(),
                puncher.local_port(),
                cancel.clone(),
            ))
        });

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
            pushes: Mutex::new(push_rx),
            direct_rx: Mutex::new(direct_rx),
            cancel,
            _registration: registration,
            _sibling_tasks: sibling_tasks,
            _registration_v6: registration_v6,
            _tcp_register: tcp_register,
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
    fn nat_class_for_test(&self) -> NatClass {
        self.nat_class
    }

    /// 公网观测端口（单测断言用）。
    #[cfg(test)]
    fn public_udp_port_for_test(&self) -> Option<u16> {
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
    /// 可靠层建立后 `rx` 被移进协议任务，**后续所有数据报仍须经 [`PunchRegistry`] 路由进来**——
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
    async fn signal_punch(&self, peer_name: &str) -> Option<PunchSignal> {
        self.signal_punch_ex(peer_name, false).await
    }

    /// 同 [`Self::signal_punch`]，`force_punch = true` 时请求服务端跳过"同内网"分支、强制下发
    /// `PunchHole`（同公网 IP 但不同私网 / 局域网直连失败后的 UDP hairpin 兜底）。
    async fn signal_punch_ex(&self, peer_name: &str, force_punch: bool) -> Option<PunchSignal> {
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
        match self.signal_punch(&req.peer_name).await {
            Some(PunchSignal::Punch(candidates)) => {
                // 迁移尝试与初始建立共用同一套候选检查（多套接字并行 / 端口预测 / TCP P2P），
                // 但**不查/不写 NatCache**：中继会话本就可能因初始失败而来，迁移必须独立尝试。
                let stream = self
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
                    stream: Box::new(stream),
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
                stream: Box::new(stream.stream),
                path: TransportPath::Punch,
                reliable: Some(stream.metrics),
            },
            Candidate::Direct(stream) => EstablishedStream {
                stream: Box::new(stream),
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
                stream: Box::new(stream.stream),
                path: TransportPath::Punch,
                reliable: Some(stream.metrics),
            },
            Candidate::Direct(stream) => {
                let _ = stream.set_nodelay(true);
                EstablishedStream {
                    stream: Box::new(stream),
                    path: TransportPath::Direct,
                    reliable: None,
                }
            }
            Candidate::Relay => {
                let stream = self.connect_relay(&request.session_id, &[]).await?;
                EstablishedStream {
                    stream: Box::new(stream),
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
                if !request.prefer_direct || self.cfg.always_use_relay {
                    self.notify_relay(&request.peer_name, &request.session_id)
                        .await?;
                    let stream = self
                        .connect_relay(&request.session_id, &request.early)
                        .await?;
                    log_done(TransportPath::Relay);
                    return Ok(EstablishedStream {
                        stream: Box::new(stream),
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
                                stream: Box::new(stream),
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
                            stream: Box::new(stream),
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
                        let established = outcome?;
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
                            stream: Box::new(stream),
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
async fn udp_demux_task(
    pool: Arc<SocketPool>,
    candidates: Arc<CandidateState>,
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
async fn udp_sibling_demux_task(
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
    ph: &PunchHole,
) {
    let wire_candidates = candidates.wire_candidates();
    tokio::spawn(reply_punch_hole_sent(
        signal_server,
        self_name,
        p2p_v6_addr,
        ph.clone(),
        wire_candidates,
    ));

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
/// 收不到 `PunchHoleResponse`，于是白等满 [`DIRECT_SIGNAL_TIMEOUT`] 才回退中继。
///
/// 形状照抄既有 [`reply_local_addr`]：新建一条 TCP 连 signal_server、发一帧、不管应答。
async fn reply_punch_hole_sent(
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
async fn reply_local_addr(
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
async fn tcp_endpoint_register_loop(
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
async fn udp_demux_v6_task(pool: Arc<SocketPool>, cancel: CancellationToken) {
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
async fn accept_task(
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

/// 延迟构造的 [`RemoteAccessTransport`]。
///
/// [`RemoteManager`](crate::RemoteManager) 构造时就需要 `Arc<dyn TransportEstablisher>`，而
/// [`RemoteAccessTransport::new`] 依赖 [`RemoteParams`]（会合/中继地址）——它要等
/// 控制通道下发 `RemoteCapability` 才有。本类型把构造推迟到参数到手，并在拿到参数时**立即**
/// 构造（见 [`TransportEstablisher::prepare`] 的文档），让本端提前登记到会合服务器。
///
/// 按本端 `self_name` 缓存：`self_name` 变化（重新注册、换服务端）时重建。
pub struct LazyTransport {
    /// 本机服务端 `host:port`（`params.rendezvous_host` 留空时补齐）。
    server_host: String,
    /// 已构造的传输及其对应的本端 `self_name`。
    inner: Mutex<Option<(String, std::sync::Arc<RemoteAccessTransport>)>>,
    /// 内层传输最近一次上报的迁移能力。
    ///
    /// `migration_supported()` 是**同步**方法，不能去锁 `inner`（`tokio::sync::Mutex` 需要
    /// `.await`）。故在构造/重建内层传输时把结论缓存到这里：管理器据此决定是否为一场中继
    /// 会话构造迁移运行时，避免在强制中继（kill switch）下白做一次 `PunchHoleRequest` 与一次
    /// 10 秒的 accept。首次构造之前是 `false`（保守），而管理器只会在会话建立**之后**问它。
    migration_ok: std::sync::atomic::AtomicBool,
    /// 释放代际：每次 [`Self::release`] 递增。
    ///
    /// `transport_for` 构造新传输期间持有 `inner` 锁并 `await`；若期间发生身份切换/释放，
    /// 构造完成后发现代际变了就丢弃刚建好的传输并重试——避免「释放之后又把旧名字的传输
    /// 登记回去」的竞态。
    epoch: AtomicU64,
}

impl LazyTransport {
    /// 以本机服务端地址构造。
    #[must_use]
    pub fn new(server_host: String) -> Self {
        Self {
            server_host,
            inner: Mutex::new(None),
            migration_ok: std::sync::atomic::AtomicBool::new(false),
            epoch: AtomicU64::new(0),
        }
    }

    /// 取（必要时构造并缓存）`local_name` 对应的传输。
    ///
    /// [`RemoteAccessTransport::new`] 构造时即向会合服务器登记，因此「构造」就等于「上线」。
    ///
    /// # Errors
    /// 参数无法解析出地址、或套接字绑定失败时返回 [`RemoteError`]。
    async fn transport_for(
        &self,
        params: &RemoteParams,
        local_name: &str,
    ) -> RemoteResult<std::sync::Arc<RemoteAccessTransport>> {
        loop {
            let mut guard = self.inner.lock().await;
            if let Some((cached_name, transport)) = guard.as_ref() {
                if cached_name == local_name {
                    return Ok(std::sync::Arc::clone(transport));
                }
            }
            let epoch = self.epoch.load(AtomicOrdering::SeqCst);
            let config =
                SignalingConfig::from_params(params, local_name.to_owned(), &self.server_host);
            let transport = RemoteAccessTransport::new(config).await?;
            if self.epoch.load(AtomicOrdering::SeqCst) != epoch {
                // 构造期间被 `release`：这份传输属于旧的登记窗口，绝不能写回缓存
                // （否则它继续以旧名字心跳，与服务实例争抢会合登记）。
                drop(transport);
                drop(guard);
                continue;
            }
            // 缓存内层的迁移能力（同步 `migration_supported` 不能锁 `inner`，见字段文档）。
            self.migration_ok
                .store(transport.migration_supported(), AtomicOrdering::Relaxed);
            *guard = Some((local_name.to_owned(), std::sync::Arc::clone(&transport)));
            return Ok(transport);
        }
    }
}

#[async_trait]
impl TransportEstablisher for LazyTransport {
    /// 提前构造传输 = 提前向会合服务器登记。
    ///
    /// **必须做**：signal_server 对未登记的对端会静默丢弃中继请求，而控制器的中继请求往往在目标登记
    /// 之前就发出（详见 [`TransportEstablisher::prepare`]）。管理器在收到 `RemoteCapability`
    /// 与打开「允许被远程控制」开关时都会调用本方法。
    async fn prepare(&self, params: &RemoteParams, local_name: &str) -> RemoteResult<()> {
        let transport = self.transport_for(params, local_name).await?;
        debug!(
            self_name = %local_name,
            direct = %transport.direct_addr(),
            "远程数据面已预登记到会合服务器"
        );
        Ok(())
    }

    /// 释放缓存的传输：取消后台登记/心跳并撤销端口映射，旧名字不再覆盖会合服务器的登记。
    async fn release(&self) {
        self.epoch.fetch_add(1, AtomicOrdering::SeqCst);
        let released = self.inner.lock().await.take();
        if let Some((name, _)) = released {
            debug!(self_name = %name, "已释放数据面传输（停止旧身份会合登记）");
        }
        self.migration_ok.store(false, AtomicOrdering::Relaxed);
    }

    async fn establish(
        &self,
        request: EstablishRequest,
        role: Role,
    ) -> RemoteResult<EstablishedStream> {
        let transport = self
            .transport_for(&request.params, &request.local_name)
            .await?;
        transport.establish(request, role).await
    }

    /// 返回**内层传输最近一次上报的能力**（构造时缓存，见 `migration_ok`）。
    ///
    /// 不用 `true` 一了百了：强制中继下真去尝试会白做一次 `PunchHoleRequest` 和一次 10 秒的
    /// accept。管理器只会在会话建立之后问它，此时缓存必然是新鲜的。
    fn migration_supported(&self) -> bool {
        self.migration_ok.load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn migrate(
        &self,
        request: MigrateRequest,
        role: Role,
    ) -> RemoteResult<EstablishedStream> {
        let transport = self
            .transport_for(&request.params, &request.local_name)
            .await?;
        transport.migrate(request, role).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::punch::{conn_id_from_token, peek_conn_id};
    use crate::reliable::{self, DatagramSender, SEGMENT_HEADER_LEN};
    use bytes::Bytes;
    use rust_tunnel_remote_access::proto::{PunchHoleResponse, TestNatResponse};
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::sync::Mutex as StdMutex;

    #[test]
    fn signaling_config_fills_host_from_local_when_params_empty() {
        let params = RemoteParams {
            rendezvous_host: String::new(),
            rendezvous_port: 21116,
            relay_port: 21117,
            relay_server: String::new(),
            always_use_relay: false,
        };
        let cfg = SignalingConfig::from_params(&params, "123456789".into(), "tunnel.example:8080");
        assert_eq!(cfg.host, "tunnel.example:8080");
        assert_eq!(cfg.rendezvous_port, 21116);
    }

    #[test]
    fn signaling_config_prefers_params_host() {
        let params = RemoteParams {
            rendezvous_host: "signal_server.example".into(),
            rendezvous_port: 21116,
            relay_port: 21117,
            relay_server: "relay.example".into(),
            always_use_relay: true,
        };
        let cfg = SignalingConfig::from_params(&params, "x".into(), "ignored");
        assert_eq!(cfg.host, "signal_server.example");
        assert_eq!(cfg.relay_server, "relay.example");
        assert!(cfg.always_use_relay);
    }

    /// 身份让出（`set_controller_only(true)`）时必须释放旧名字（被控客户端名）的传输：
    /// 否则它的 15 秒心跳会继续以旧名字登记，与服务实例交替覆盖会合服务器上的同一
    /// peer 条目（打洞/中继请求随机打到旧传输，表现为无人值守下只能中继或连不上）。
    #[tokio::test]
    async fn lazy_transport_release_stops_old_identity_registration() {
        let hbbs = FakeRendezvous::start().await;
        let lazy = LazyTransport::new("127.0.0.1".into());
        let params = RemoteParams {
            rendezvous_host: "127.0.0.1".into(),
            rendezvous_port: hbbs.main_port,
            relay_port: hbbs.relay_port,
            relay_server: "127.0.0.1".into(),
            always_use_relay: false,
        };
        lazy.prepare(&params, "HOME-PC")
            .await
            .expect("预登记应成功");
        assert!(lazy.inner.lock().await.is_some(), "预登记后应缓存传输");

        lazy.release().await;
        assert!(
            lazy.inner.lock().await.is_none(),
            "释放后旧名字的传输必须被丢弃（心跳随 Drop 取消）"
        );
        assert!(!lazy.migration_supported(), "释放后迁移能力缓存也复位");

        lazy.prepare(&params, "HOME-PC#controller")
            .await
            .expect("新名字应能重新登记");
        let guard = lazy.inner.lock().await;
        let (name, _) = guard.as_ref().expect("新名字应重新缓存");
        assert_eq!(name, "HOME-PC#controller");
    }

    #[tokio::test]
    async fn resolve_accepts_host_with_port() {
        // GUI 传进来的 `server_host` 是 `config.server`，即 `host:port`。若 `resolve`
        // 把整串当主机名交给 getaddrinfo，会解析失败，导致会话永远建不起来。
        let addr = resolve("127.0.0.1:8080", 21116).await;
        assert_eq!(
            addr.ok(),
            Some("127.0.0.1:21116".parse().unwrap()),
            "带端口的 host 应被剥掉端口后解析"
        );
    }

    #[test]
    fn strip_port_handles_hosts_and_ipv6() {
        assert_eq!(
            strip_port("signal_server.example:8080"),
            "signal_server.example"
        );
        assert_eq!(strip_port("127.0.0.1:3000"), "127.0.0.1");
        assert_eq!(strip_port("signal_server.example"), "signal_server.example");
        assert_eq!(strip_port("127.0.0.1"), "127.0.0.1");
        // 裸 IPv6 的冒号不是端口分隔符，不能误剥。
        assert_eq!(strip_port("::1"), "::1");
        assert_eq!(strip_port("2001:db8::1"), "2001:db8::1");
        // 带方括号的 IPv6 字面量。
        assert_eq!(strip_port("[::1]:8080"), "::1");
        assert_eq!(strip_port("[::1]"), "::1");
    }

    #[test]
    fn prefer_ipv4_orders_rendezvous_resolution_results() {
        let v4: SocketAddr = "127.0.0.1:21116".parse().unwrap();
        let v6: SocketAddr = "[::1]:21116".parse().unwrap();
        assert_eq!(
            prefer_ipv4(vec![v6, v4]),
            Some(v4),
            "双栈解析结果应优先 IPv4（中继服务端只暴露 IPv4 公网）"
        );
        assert_eq!(prefer_ipv4(vec![v6]), Some(v6), "纯 IPv6 部署仍可解析");
        assert_eq!(prefer_ipv4(Vec::new()), None);
    }

    #[test]
    fn ipv6_rank_filters_and_ranks_candidates() {
        let rank = |s: &str| ipv6_rank(s.parse().unwrap());
        assert_eq!(rank("2408:8207::1"), Some(0), "全局单播优先");
        assert_eq!(rank("fd00::1"), Some(1), "ULA 只作 LAN 直连候选");
        assert_eq!(rank("fe80::1"), None, "链路本地无 scope id 不可拨号");
        assert_eq!(rank("::1"), None, "回环不可作对外候选");
        assert_eq!(rank("::ffff:192.168.1.2"), None, "IPv4-mapped 不是原生 v6");
    }

    #[test]
    fn encode_message_produces_framed_protobuf() {
        let msg = RendezvousMessage::with(Union::RegisterPeer(RegisterPeer {
            id: "123456789".into(),
            serial: 1,
        }));
        let wire = encode_message(&msg).unwrap();
        // 首字节低 2 位是头宽标记；载荷应能被解回同一消息。
        let mut buf = BytesMut::from(&wire[..]);
        let mut codec = rust_tunnel_remote_access::frame::FrameCodec::new();
        let payload = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(
            RendezvousMessage::decode(&payload[..]).unwrap(),
            msg,
            "帧应能解回原消息"
        );
    }

    /// signal_server **永不回** `PunchHoleResponse`（网络故障 / 静默服务端）：`signal_punch` 必须在**短窗口**
    /// 内放弃并回退中继。
    ///
    /// 回归用例：若沿用 `RELAY_WAIT`(25s)，控制器要空等 25s 才去发中继信令，而被控端的
    /// `wait_relay_push(RELAY_WAIT)` 几乎同时超时——跨 NAT（最常见的部署形态）下会话**必现失败**，
    /// 用户看到的是「卡在连接中」25 秒。
    #[tokio::test]
    async fn try_direct_gives_up_quickly_when_signal_server_never_answers() {
        // 假 signal_server：接受 TCP 连接后保持沉默。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let signal_port = listener.local_addr().unwrap().port();
        let held = tokio::spawn(async move {
            let mut keep = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                // 拿着不放、也不回任何字节。
                keep.push(stream);
            }
        });

        let transport = RemoteAccessTransport::new(SignalingConfig {
            self_name: "111111111".into(),
            host: "127.0.0.1".into(),
            rendezvous_port: signal_port,
            relay_port: signal_port,
            relay_server: String::new(),
            always_use_relay: false,
        })
        .await
        .unwrap();

        let started = Instant::now();
        let result = transport.signal_punch("222222222").await;
        let elapsed = started.elapsed();
        held.abort();

        assert!(result.is_none(), "无应答时应放弃打洞/直连、回退中继");
        assert!(
            elapsed >= DIRECT_SIGNAL_TIMEOUT,
            "不该在应答窗口结束前就放弃（实测 {elapsed:?}）"
        );
        assert!(
            elapsed < Duration::from_secs(6),
            "必须在远小于 RELAY_WAIT({RELAY_WAIT:?}) 的时间内放弃，实测 {elapsed:?}"
        );
    }

    // ─────────────── 假 signal_server / 假 relay_server / 假对端（真实 UDP+TCP，本地回环） ───────────────

    /// 假 signal_server 的共享状态。
    #[derive(Default)]
    struct SignalServerState {
        /// 收到的全部 TCP 会合消息（断言用）。
        received: StdMutex<Vec<RendezvousMessage>>,
        /// 最近一次 NAT 探测的观测源（= 客户端 UDP 套接字地址）。
        client_udp: StdMutex<Option<SocketAddr>>,
        /// 收到 `PunchHoleRequest` 时回给请求方的应答（`None` = 保持沉默）。
        punch_response: StdMutex<Option<PunchHoleResponse>>,
        /// 两个 NAT 探测端口是否回**不同**的观测端口（模拟对称 NAT）。
        symmetric_nat: AtomicBool,
        /// 是否完全不回 NAT 探测应答（模拟老服务端 / 端口被墙）。
        silent_nat: AtomicBool,
        /// 主端口应答的观测端口附加偏移（模拟 NAT 重绑后端口变化）。
        main_bump: AtomicI32,
    }

    /// 假 signal_server（UDP 主端口 + UDP NAT 端口 + TCP 信令端口）+ 假 relay_server（TCP 中继端口）。
    struct FakeRendezvous {
        /// 会合主端口（= UDP 主端口 = TCP 信令端口）。
        main_port: u16,
        /// 假 relay_server 中继端口。
        relay_port: u16,
        /// 共享状态。
        state: Arc<SignalServerState>,
        /// 后台任务（`Drop` 时全部 abort）。
        tasks: Vec<JoinHandle<()>>,
    }

    impl Drop for FakeRendezvous {
        fn drop(&mut self) {
            for task in &self.tasks {
                task.abort();
            }
        }
    }

    impl FakeRendezvous {
        async fn start() -> Self {
            // NAT 探测端口必须 = 主端口 − 1（`probe_nat` 的硬约束），且同一端口号还要能被 TCP
            // 信令监听占用（UDP/TCP 端口空间独立，可能被其它并行测试的 TCP 监听占用），故一起重试。
            let (udp_main, udp_nat, tcp, main_port) = loop {
                let (udp_main, udp_nat, main_port) = bind_udp_pair().await;
                if let Ok(tcp) = TcpListener::bind(("127.0.0.1", main_port)).await {
                    break (udp_main, udp_nat, tcp, main_port);
                }
            };
            let relay_server = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let relay_port = relay_server.local_addr().unwrap().port();
            let state = Arc::new(SignalServerState::default());

            let mut tasks = Vec::new();
            tasks.push(tokio::spawn(nat_responder(udp_main, Arc::clone(&state), 0)));
            // NAT 端口用 delta=1：`symmetric_nat` 打开时两个端口观测不同 → 对称 NAT。
            tasks.push(tokio::spawn(nat_responder(udp_nat, Arc::clone(&state), 1)));
            tasks.push(tokio::spawn(tcp_handler(tcp, Arc::clone(&state))));
            tasks.push(tokio::spawn(async move {
                // 假 relay_server：接受连接后拿着不放（中继路径只需 TCP 连上）。
                let mut keep = Vec::new();
                while let Ok((stream, _)) = relay_server.accept().await {
                    keep.push(stream);
                }
            }));
            Self {
                main_port,
                relay_port,
                state,
                tasks,
            }
        }

        fn make_config(&self, always_use_relay: bool) -> SignalingConfig {
            SignalingConfig {
                self_name: "111111111".into(),
                host: "127.0.0.1".into(),
                rendezvous_port: self.main_port,
                relay_port: self.relay_port,
                relay_server: "127.0.0.1".into(),
                always_use_relay,
            }
        }

        async fn make_transport(&self) -> Arc<RemoteAccessTransport> {
            self.make_transport_with(false).await
        }

        async fn make_transport_with(&self, always_use_relay: bool) -> Arc<RemoteAccessTransport> {
            RemoteAccessTransport::new(self.make_config(always_use_relay))
                .await
                .unwrap()
        }

        /// 配置 `PunchHoleRequest` 的应答（`socket_addr` 会被编码）。
        fn set_punch_response(
            &self,
            socket_addr: SocketAddr,
            union: Option<punch_hole_response::Union>,
        ) {
            self.set_punch_response_v6(Some(socket_addr), None, union);
        }

        /// 配置带 IPv6 候选的 `PunchHoleResponse`。
        fn set_punch_response_v6(
            &self,
            v4: Option<SocketAddr>,
            v6: Option<SocketAddr>,
            union: Option<punch_hole_response::Union>,
        ) {
            let resp = PunchHoleResponse {
                socket_addr: v4.map_or_else(Vec::new, addr::encode),
                socket_addr_v6: v6.map_or_else(Vec::new, addr::encode),
                union,
                ..Default::default()
            };
            *self.state.punch_response.lock().unwrap() = Some(resp);
        }

        fn received(&self) -> Vec<RendezvousMessage> {
            self.state.received.lock().unwrap().clone()
        }

        fn client_udp(&self) -> Option<SocketAddr> {
            *self.state.client_udp.lock().unwrap()
        }
    }

    /// 绑一对相邻的 UDP 端口（`main` 与 `main − 1`）。
    async fn bind_udp_pair() -> (UdpSocket, UdpSocket, u16) {
        for _ in 0..100 {
            // 绑定通配地址（而非仅 127.0.0.1）：避免与本进程其它并行测试的客户端
            // `UdpSocket::bind("0.0.0.0:0")` 撞上同一端口导致数据报被其它套接字截胡。
            let main = UdpSocket::bind("0.0.0.0:0").await.unwrap();
            let port = main.local_addr().unwrap().port();
            if port >= 2 {
                if let Ok(nat) = UdpSocket::bind(("0.0.0.0", port - 1)).await {
                    return (main, nat, port);
                }
            }
        }
        panic!("无法绑到相邻的 UDP 端口对");
    }

    /// NAT 探测应答器：回 `from.port() + bump`（`symmetric_nat` 下两个端口 bump 不同）。
    async fn nat_responder(udp: UdpSocket, state: Arc<SignalServerState>, delta: i32) {
        let mut buf = vec![0u8; 2048];
        loop {
            let Ok((len, from)) = udp.recv_from(&mut buf).await else {
                continue;
            };
            let Some(msg) = decode_datagram(&buf[..len]) else {
                continue;
            };
            if !matches!(msg.union, Some(Union::TestNatRequest(_))) {
                continue;
            }
            // 即便保持沉默也要记下观测源（未知分类的用例要用它当「本地端口」）。
            if let Ok(mut guard) = state.client_udp.lock() {
                *guard = Some(from);
            }
            if state.silent_nat.load(Ordering::SeqCst) {
                continue;
            }
            let bump = if state.symmetric_nat.load(Ordering::SeqCst) {
                delta
            } else if delta == 0 {
                state.main_bump.load(Ordering::SeqCst)
            } else {
                0
            };
            let port = i32::from(from.port()).saturating_add(bump);
            // 同时回报观测到的完整地址（新服务端字段）；端口按 NAT 偏移模拟。
            let observed_addr = u16::try_from(port)
                .ok()
                .map(|p| SocketAddr::new(from.ip(), p));
            let resp = RendezvousMessage::with(Union::TestNatResponse(TestNatResponse {
                port,
                addr: observed_addr.map_or_else(Vec::new, addr::encode),
            }));
            let _ = udp.send_to(&encode_datagram(&resp), from).await;
        }
    }

    /// 假 signal_server 的 TCP 信令处理：记录消息；`PunchHoleRequest` 时按配置回一条应答。
    async fn tcp_handler(listener: TcpListener, state: Arc<SignalServerState>) {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                continue;
            };
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                loop {
                    let Ok(msg) = read_message(&mut stream).await else {
                        break;
                    };
                    let is_punch = matches!(msg.union, Some(Union::PunchHoleRequest(_)));
                    if let Ok(mut guard) = state.received.lock() {
                        guard.push(msg);
                    }
                    if is_punch {
                        let resp = state
                            .punch_response
                            .lock()
                            .ok()
                            .and_then(|guard| guard.clone());
                        if let Some(resp) = resp {
                            let wire = RendezvousMessage::with(Union::PunchHoleResponse(resp))
                                .encode_to_vec();
                            if let Ok(framed) = frame(&wire) {
                                let _ = stream.write_all(&framed).await;
                                let _ = stream.flush().await;
                            }
                        }
                    }
                }
            });
        }
    }

    /// 轮询等待条件成立（有界）。
    async fn wait_for<T>(mut cond: impl FnMut() -> Option<T>) -> Option<T> {
        for _ in 0..200 {
            if let Some(v) = cond() {
                return Some(v);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cond()
    }

    /// 造一个 UDP 套接字 + 自建 demux（`peek_conn_id` → `try_send`），返回套接字、地址、接收端。
    async fn spawn_udp_endpoint_on(
        bind: &str,
        conn_id: u64,
    ) -> Option<(Arc<UdpSocket>, SocketAddr, DatagramRx)> {
        let sock = Arc::new(UdpSocket::bind(bind).await.ok()?);
        let addr = sock.local_addr().unwrap();
        let (tx, rx) = mpsc::channel(256);
        let demux_sock = Arc::clone(&sock);
        tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            loop {
                let Ok((len, from)) = demux_sock.recv_from(&mut buf).await else {
                    continue;
                };
                if peek_conn_id(&buf[..len]) == Some(conn_id) {
                    let _ = tx.try_send((from, Bytes::copy_from_slice(&buf[..len])));
                }
            }
        });
        Some((sock, addr, rx))
    }

    async fn spawn_udp_endpoint(conn_id: u64) -> (Arc<UdpSocket>, SocketAddr, DatagramRx) {
        spawn_udp_endpoint_on("127.0.0.1:0", conn_id)
            .await
            .expect("应能在 IPv4 回环绑定 UDP")
    }

    /// 假对端（被控端角色）：跑 `reliable::accept`。
    async fn spawn_fake_acceptor(
        conn_id: u64,
    ) -> (SocketAddr, JoinHandle<RemoteResult<ReliableStream>>) {
        let (sock, addr, rx) = spawn_udp_endpoint(conn_id).await;
        let link: Arc<dyn DatagramSender> = sock;
        let handle =
            tokio::spawn(async move { reliable::accept(link, conn_id, rx, PUNCH_BUDGET).await });
        (addr, handle)
    }

    /// 假对端（被控端角色，指定绑定地址族）：跑 `reliable::accept`；系统不支持 IPv6 时返回 `None`。
    async fn spawn_fake_acceptor_on(
        bind: &str,
        conn_id: u64,
    ) -> Option<(SocketAddr, JoinHandle<RemoteResult<ReliableStream>>)> {
        let (sock, addr, rx) = spawn_udp_endpoint_on(bind, conn_id).await?;
        let link: Arc<dyn DatagramSender> = sock;
        let handle =
            tokio::spawn(async move { reliable::accept(link, conn_id, rx, PUNCH_BUDGET).await });
        Some((addr, handle))
    }

    /// 假对端（控制器角色）：跑 `reliable::connect`，向 `peer` 发 SYN。
    async fn spawn_fake_connector(
        conn_id: u64,
        peer: SocketAddr,
    ) -> (SocketAddr, JoinHandle<RemoteResult<ReliableStream>>) {
        let (sock, addr, rx) = spawn_udp_endpoint(conn_id).await;
        let link: Arc<dyn DatagramSender> = sock;
        let handle =
            tokio::spawn(
                async move { reliable::connect(link, conn_id, rx, peer, PUNCH_BUDGET).await },
            );
        (addr, handle)
    }

    fn dummy_request(
        session_id: &str,
        peer_name: &str,
        cookie: [u8; 8],
        early: Vec<u8>,
    ) -> EstablishRequest {
        EstablishRequest {
            session_id: session_id.to_owned(),
            local_name: "111111111".to_owned(),
            peer_name: peer_name.to_owned(),
            params: RemoteParams {
                rendezvous_host: "127.0.0.1".into(),
                rendezvous_port: 21116,
                relay_port: 21117,
                relay_server: String::new(),
                always_use_relay: false,
            },
            prefer_direct: true,
            early,
            punch_cookie: cookie,
        }
    }

    // ───────────────────────────── 打洞端到端 ─────────────────────────────

    /// **最重要的一条**：控制器打洞成功 → `TransportPath::Punch`，且流上双向字节真的通。
    #[tokio::test]
    async fn punch_succeeds_end_to_end_on_controller_side() {
        let signal_server = FakeRendezvous::start().await;
        let conn_id = conn_id_from_token("session-token-abc");
        let (peer_addr, peer_handle) = spawn_fake_acceptor(conn_id).await;
        // union: None → socket_addr 是目标端已登记的 UDP 映射。
        signal_server.set_punch_response(peer_addr, None);
        let transport = signal_server.make_transport().await;

        let established = transport
            .establish(
                dummy_request(
                    "sess-1",
                    "222222222",
                    conn_id.to_be_bytes(),
                    b"HELLO".to_vec(),
                ),
                Role::Controller,
            )
            .await
            .unwrap();
        assert_eq!(established.path, TransportPath::Punch, "应走 UDP 打洞路径");
        assert!(
            established.reliable.is_some(),
            "打洞路径必须带可靠层指标句柄（A7 的唯一数据来源）"
        );
        let mut stream = established.stream;

        // 对端应收到建立阶段补写的 early（打洞路径没有中继帧可流水线）。
        let mut peer = peer_handle.await.unwrap().unwrap().stream;
        let mut hello = [0u8; 5];
        peer.read_exact(&mut hello).await.unwrap();
        assert_eq!(&hello, b"HELLO", "打洞路径也要补写 early（Hello）");

        // 双向字节真的通。
        peer.write_all(b"pong").await.unwrap();
        let mut back = [0u8; 4];
        stream.read_exact(&mut back).await.unwrap();
        assert_eq!(&back, b"pong", "对端 → 控制器方向应通");
        stream.write_all(b"ping").await.unwrap();
        let mut fwd = [0u8; 4];
        peer.read_exact(&mut fwd).await.unwrap();
        assert_eq!(&fwd, b"ping", "控制器 → 对端方向应通");
    }

    /// 被控端角色：假对端跑 `connect`，被控端 `establish` 走打洞 `accept`。
    #[tokio::test]
    async fn punch_succeeds_end_to_end_on_controlled_side() {
        let signal_server = FakeRendezvous::start().await;
        let conn_id = conn_id_from_token("token-controlled");
        let transport = signal_server.make_transport().await;
        let udp_addr = signal_server
            .client_udp()
            .expect("NAT 探测应已记录客户端 UDP 地址");
        let (_peer_addr, peer_handle) = spawn_fake_connector(conn_id, udp_addr).await;

        let established = transport
            .establish(
                dummy_request("sess-2", "", conn_id.to_be_bytes(), Vec::new()),
                Role::Controlled,
            )
            .await
            .unwrap();
        assert_eq!(
            established.path,
            TransportPath::Punch,
            "被控端应走 UDP 打洞"
        );
        assert!(established.reliable.is_some(), "被动侧同样必须带指标句柄");
        let mut stream = established.stream;
        let mut peer = peer_handle.await.unwrap().unwrap().stream;

        stream.write_all(b"from-controlled").await.unwrap();
        let mut buf = [0u8; 15];
        peer.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"from-controlled");
        peer.write_all(b"hi").await.unwrap();
        let mut reply = [0u8; 2];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"hi");
    }

    /// `IsLocal(true)` → 该地址是内网 TCP 监听地址 → 走 TCP 直连，**不是**打洞。
    #[tokio::test]
    async fn is_local_response_takes_tcp_direct_path() {
        let signal_server = FakeRendezvous::start().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_addr = listener.local_addr().unwrap();
        let accepted = tokio::spawn(async move { listener.accept().await.map(|(s, _)| s) });
        signal_server
            .set_punch_response(direct_addr, Some(punch_hole_response::Union::IsLocal(true)));
        let transport = signal_server.make_transport().await;

        let established = transport
            .establish(
                dummy_request(
                    "s",
                    "222222222",
                    conn_id_from_token("t").to_be_bytes(),
                    Vec::new(),
                ),
                Role::Controller,
            )
            .await
            .unwrap();
        assert_eq!(
            established.path,
            TransportPath::Direct,
            "IsLocal(true) 应走 TCP 直连而非打洞"
        );
        assert!(accepted.await.unwrap().is_ok(), "控制器应真的连上目标监听");
    }

    /// 局域网直连：响应同时带 IPv4/IPv6 内网监听地址时**优先连 IPv6**。
    #[tokio::test]
    async fn local_direct_prefers_ipv6_candidate() {
        let Ok(listener_v6) = TcpListener::bind("[::1]:0").await else {
            return;
        };
        let v6_addr = listener_v6.local_addr().unwrap();
        let accepted_v6 = tokio::spawn(async move { listener_v6.accept().await.is_ok() });
        let listener_v4 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let v4_addr = listener_v4.local_addr().unwrap();
        let mut accepted_v4 = tokio::spawn(async move { listener_v4.accept().await.is_ok() });

        let signal_server = FakeRendezvous::start().await;
        signal_server.set_punch_response_v6(
            Some(v4_addr),
            Some(v6_addr),
            Some(punch_hole_response::Union::IsLocal(true)),
        );
        let transport = signal_server.make_transport().await;
        let established = transport
            .establish(
                dummy_request(
                    "s-v6-direct",
                    "222222222",
                    conn_id_from_token("t-v6-direct").to_be_bytes(),
                    Vec::new(),
                ),
                Role::Controller,
            )
            .await
            .unwrap();
        assert_eq!(established.path, TransportPath::Direct);
        assert!(accepted_v6.await.unwrap(), "应优先连接 IPv6 直连监听");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut accepted_v4)
                .await
                .is_err(),
            "IPv6 直连成功时不应再去连 IPv4"
        );
        accepted_v4.abort();
    }

    /// IPv6 直连失败（端口关闭）→ 快速回退 IPv4 直连，不直接掉中继。
    #[tokio::test]
    async fn local_direct_falls_back_to_ipv4_when_ipv6_fails() {
        let Ok(closed_v6) = TcpListener::bind("[::1]:0").await else {
            return;
        };
        let dead_v6 = closed_v6.local_addr().unwrap();
        drop(closed_v6);
        let listener_v4 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let v4_addr = listener_v4.local_addr().unwrap();
        let accepted_v4 = tokio::spawn(async move { listener_v4.accept().await.is_ok() });

        let signal_server = FakeRendezvous::start().await;
        signal_server.set_punch_response_v6(
            Some(v4_addr),
            Some(dead_v6),
            Some(punch_hole_response::Union::IsLocal(true)),
        );
        let transport = signal_server.make_transport().await;
        let established = transport
            .establish(
                dummy_request(
                    "s-v6-fallback",
                    "222222222",
                    conn_id_from_token("t-v6-fallback").to_be_bytes(),
                    Vec::new(),
                ),
                Role::Controller,
            )
            .await
            .unwrap();
        assert_eq!(
            established.path,
            TransportPath::Direct,
            "IPv6 失败后应回退 IPv4 直连"
        );
        assert!(accepted_v4.await.unwrap(), "IPv4 监听应收到连接");
    }

    /// 跨网打洞：同时带 IPv4 与 IPv6 候选时**优先 IPv6**（IPv4 acceptor 收不到 SYN）。
    #[tokio::test]
    async fn punch_prefers_ipv6_candidate() {
        let signal_server = FakeRendezvous::start().await;
        let conn_id = conn_id_from_token("token-v6-punch");
        let Some((peer_v6, peer_handle)) = spawn_fake_acceptor_on("[::1]:0", conn_id).await else {
            return;
        };
        let (peer_v4, peer_v4_handle) = spawn_fake_acceptor(conn_id).await;
        signal_server.set_punch_response_v6(Some(peer_v4), Some(peer_v6), None);
        let transport = signal_server.make_transport().await;
        if transport.p2p_v6_addr.is_none() {
            // 运行环境没有全局 IPv6 地址：本端会直接跳过 IPv6 候选，用例不适用。
            peer_v4_handle.abort();
            return;
        }

        let established = transport
            .establish(
                dummy_request("s-v6-punch", "222222222", conn_id.to_be_bytes(), Vec::new()),
                Role::Controller,
            )
            .await
            .unwrap();
        assert_eq!(
            established.path,
            TransportPath::Punch,
            "IPv6 候选可用时应走 UDP 打洞"
        );
        let _peer = peer_handle.await.unwrap().unwrap();
        peer_v4_handle.abort();
    }

    /// 被控端回报的 `LocalAddr` / `PunchHoleSent` 必须携带 IPv6 候选字段（服务端据此透传）。
    #[tokio::test]
    async fn controlled_replies_carry_ipv6_candidates() {
        let signal_server = FakeRendezvous::start().await;
        let tcp_signal_server: SocketAddr = format!("127.0.0.1:{}", signal_server.main_port)
            .parse()
            .unwrap();
        let v6: SocketAddr = "[2001:db8::7]:40000".parse().unwrap();
        let requester: SocketAddr = "1.2.3.4:1234".parse().unwrap();

        reply_local_addr(
            tcp_signal_server,
            "111111111".into(),
            "192.168.1.5:5000".parse().unwrap(),
            Some(v6),
            FetchLocalAddr {
                socket_addr: addr::encode(requester),
                ..Default::default()
            },
        )
        .await;
        reply_punch_hole_sent(
            tcp_signal_server,
            "111111111".into(),
            Some(v6),
            PunchHole {
                socket_addr: addr::encode(requester),
                udp_port: 1234,
                ..Default::default()
            },
            Vec::new(),
        )
        .await;

        let got = wait_for(&|| {
            let received = signal_server.received();
            let local = received.iter().find_map(|m| match &m.union {
                Some(Union::LocalAddr(la)) => Some(la.socket_addr_v6.clone()),
                _ => None,
            });
            let sent = received.iter().find_map(|m| match &m.union {
                Some(Union::PunchHoleSent(s)) => Some(s.socket_addr_v6.clone()),
                _ => None,
            });
            local.zip(sent)
        })
        .await
        .expect("应收到 LocalAddr 与 PunchHoleSent");
        assert_eq!(got.0, addr::encode(v6), "LocalAddr 应带 IPv6 内网监听候选");
        assert_eq!(got.1, addr::encode(v6), "PunchHoleSent 应带 IPv6 打洞候选");
    }

    /// 打洞失败必须在预算内**如实**回退中继（不谎报 `Punch`，也不拖到更久/报错）。
    #[tokio::test]
    async fn punch_failure_falls_back_to_relay_within_budget() {
        let signal_server = FakeRendezvous::start().await;
        // 一个没人回应的 UDP 地址（绑住但不读不回，避免 ICMP 干扰）。
        let dead = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead.local_addr().unwrap();
        signal_server.set_punch_response(dead_addr, None);
        let transport = signal_server.make_transport().await;

        let started = Instant::now();
        let established = transport
            .establish(
                dummy_request(
                    "s",
                    "222222222",
                    conn_id_from_token("t").to_be_bytes(),
                    Vec::new(),
                ),
                Role::Controller,
            )
            .await
            .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(
            established.path,
            TransportPath::Relay,
            "打洞失败必须如实回退中继"
        );
        assert!(
            elapsed < PUNCH_BUDGET + Duration::from_secs(2),
            "应在打洞预算 + 余量内回退，实测 {elapsed:?}"
        );
        drop(dead);
    }

    // ───────────────────────────── 反向打洞 ─────────────────────────────

    /// 收到 `PunchHole` 必须：① 回 `PunchHoleSent`（地址原样回显、id = 本端 self_name）；
    /// ② 向请求方地址反向发裸探测段（27 字节、magic `RTP1`、`conn_id == 0`）。
    #[tokio::test]
    async fn punch_hole_triggers_reverse_punch_and_punch_hole_sent() {
        let signal_server = FakeRendezvous::start().await;
        let _transport = signal_server.make_transport().await;
        let client_udp = signal_server.client_udp().expect("应记录客户端 UDP 地址");

        // 假请求方：一个 UDP 套接字（收反向探测）。
        let requester = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let requester_addr = requester.local_addr().unwrap();
        let ph_socket_addr = addr::encode(requester_addr);

        // 往 transport 的 UDP 套接字推一条 PunchHole。
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ph = encode_datagram(&RendezvousMessage::with(Union::PunchHole(PunchHole {
            socket_addr: ph_socket_addr.clone(),
            udp_port: i32::from(requester_addr.port()),
            ..Default::default()
        })));
        sender.send_to(&ph, client_udp).await.unwrap();

        // (a) 假 signal_server 应收到 PunchHoleSent。
        let sent = wait_for(&|| {
            signal_server
                .received()
                .iter()
                .find_map(|m| match &m.union {
                    Some(Union::PunchHoleSent(s)) => Some(s.clone()),
                    _ => None,
                })
        })
        .await
        .expect("收到 PunchHole 后应回 PunchHoleSent");
        assert_eq!(
            sent.socket_addr, ph_socket_addr,
            "socket_addr 必须原样回显请求方地址"
        );
        assert_eq!(sent.id, "111111111", "id 必须是本端 self_name");
        assert!(
            !sent.candidates.is_empty(),
            "PunchHoleSent 应携带本端多候选列表（srflx/host 等）"
        );

        // (b) 假请求方应收到反向探测。
        let mut buf = vec![0u8; 64];
        let (len, _from) =
            tokio::time::timeout(Duration::from_secs(2), requester.recv_from(&mut buf))
                .await
                .expect("假请求方应在预算内收到反向探测")
                .unwrap();
        assert_eq!(len, SEGMENT_HEADER_LEN, "反向探测应是 27 字节裸段");
        assert_eq!(&buf[..4], b"RTP1", "magic 必须正确");
        assert_eq!(
            peek_conn_id(&buf[..len]),
            Some(0),
            "反向探测 conn_id 必须是 0 哨兵"
        );
    }

    /// `udp_port == 0`（老请求方没报端口）时**不**反向打洞（仍回 `PunchHoleSent`）。
    #[tokio::test]
    async fn punch_hole_with_zero_udp_port_does_not_reverse_punch() {
        let signal_server = FakeRendezvous::start().await;
        let _transport = signal_server.make_transport().await;
        let client_udp = signal_server.client_udp().unwrap();
        let requester = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let requester_addr = requester.local_addr().unwrap();

        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ph = encode_datagram(&RendezvousMessage::with(Union::PunchHole(PunchHole {
            socket_addr: addr::encode(requester_addr),
            udp_port: 0,
            ..Default::default()
        })));
        sender.send_to(&ph, client_udp).await.unwrap();

        assert!(
            wait_for(&|| {
                signal_server
                    .received()
                    .iter()
                    .any(|m| matches!(m.union, Some(Union::PunchHoleSent(_))))
                    .then_some(())
            })
            .await
            .is_some(),
            "仍应回 PunchHoleSent"
        );

        let mut buf = vec![0u8; 64];
        assert!(
            tokio::time::timeout(Duration::from_millis(600), requester.recv_from(&mut buf))
                .await
                .is_err(),
            "udp_port == 0 时不应反向打洞"
        );
    }

    /// 服务端给出请求方**登记映射**（`requester_udp_addr`）时：反向打洞必须打到该权威地址；
    /// 自报 `udp_port` 与登记端口不同时两者都打（老服务端没有新字段时旧路径仍生效）。
    #[tokio::test]
    async fn punch_hole_reverse_punches_registered_requester_udp_addr() {
        let signal_server = FakeRendezvous::start().await;
        let _transport = signal_server.make_transport().await;
        let client_udp = signal_server.client_udp().expect("应记录客户端 UDP 地址");

        // 自报端口（旧）与登记映射（新）各占一个套接字，端口必然不同。
        let legacy = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let legacy_addr = legacy.local_addr().unwrap();
        let registered = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let registered_addr = registered.local_addr().unwrap();

        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ph = encode_datagram(&RendezvousMessage::with(Union::PunchHole(PunchHole {
            socket_addr: addr::encode(legacy_addr),
            udp_port: i32::from(legacy_addr.port()),
            requester_udp_addr: addr::encode(registered_addr),
            ..Default::default()
        })));
        sender.send_to(&ph, client_udp).await.unwrap();

        for (label, target) in [("登记映射", &registered), ("自报端口", &legacy)] {
            let mut buf = vec![0u8; 64];
            let (len, _from) =
                tokio::time::timeout(Duration::from_secs(2), target.recv_from(&mut buf))
                    .await
                    .unwrap_or_else(|_| panic!("{label} 应在预算内收到反向探测"))
                    .unwrap();
            assert_eq!(len, SEGMENT_HEADER_LEN, "{label} 应是 27 字节裸段");
            assert_eq!(&buf[..4], b"RTP1", "{label} magic 必须正确");
            assert_eq!(
                peek_conn_id(&buf[..len]),
                Some(0),
                "{label} 的 conn_id 必须是 0 哨兵"
            );
        }
        assert!(
            wait_for(&|| {
                signal_server
                    .received()
                    .iter()
                    .any(|m| matches!(m.union, Some(Union::PunchHoleSent(_))))
                    .then_some(())
            })
            .await
            .is_some(),
            "仍应回 PunchHoleSent"
        );
    }

    /// **反反射**：合法格式但 `conn_id` 未登记的段，必须静默丢弃、绝不回复。
    #[tokio::test]
    async fn unregistered_conn_id_never_gets_a_reply() {
        let signal_server = FakeRendezvous::start().await;
        let _transport = signal_server.make_transport().await;
        let client_udp = signal_server.client_udp().unwrap();

        let attacker = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let seg = reliable::SegmentHeader {
            conn_id: 0xDEAD_BEEF_DEAD_BEEF,
            seq: 0,
            ack: 0,
            ack_bits: 0,
            flags: reliable::SegmentHeader::SYN,
            window: 64,
            len: 0,
        }
        .encode();
        attacker.send_to(&seg, client_udp).await.unwrap();

        let mut buf = vec![0u8; 64];
        assert!(
            tokio::time::timeout(Duration::from_millis(600), attacker.recv_from(&mut buf))
                .await
                .is_err(),
            "未命中登记表的数据报必须静默丢弃、绝不回复"
        );
    }

    // ───────────────────────────── NAT 预判 ─────────────────────────────

    /// 两个目的端口观测到**相同**源端口 → `Cone`，且记下公网观测端口并填进 `PunchHoleRequest`。
    #[tokio::test]
    async fn nat_probe_classifies_cone_and_fills_observed_port() {
        let signal_server = FakeRendezvous::start().await;
        let transport = signal_server.make_transport().await;
        assert_eq!(
            transport.nat_class_for_test(),
            NatClass::Cone,
            "两个目的端口观测一致应判为 cone"
        );
        let observed = signal_server.client_udp().unwrap().port();
        assert_eq!(
            transport.public_udp_port_for_test(),
            Some(observed),
            "应记下服务端观测到的源端口"
        );

        signal_server.set_punch_response(
            "127.0.0.1:1".parse().unwrap(),
            Some(punch_hole_response::Union::IsLocal(true)),
        );
        let _ = transport.signal_punch("222222222").await;
        let req = wait_for(&|| {
            signal_server
                .received()
                .iter()
                .find_map(|m| match &m.union {
                    Some(Union::PunchHoleRequest(r)) => Some(r.clone()),
                    _ => None,
                })
        })
        .await
        .expect("应收到 PunchHoleRequest");
        assert_eq!(
            req.udp_port,
            i32::from(observed),
            "udp_port 必须填公网观测端口"
        );
    }

    /// 两个目的端口观测到**不同**源端口 → `Symmetric`（打洞无望）。
    #[tokio::test]
    async fn nat_probe_detects_symmetric_nat() {
        let signal_server = FakeRendezvous::start().await;
        signal_server
            .state
            .symmetric_nat
            .store(true, Ordering::SeqCst);
        let transport = signal_server.make_transport().await;
        assert_eq!(
            transport.nat_class_for_test(),
            NatClass::Symmetric,
            "两个目的端口观测不同应判为对称 NAT"
        );

        signal_server.set_punch_response(
            "127.0.0.1:1".parse().unwrap(),
            Some(punch_hole_response::Union::IsLocal(true)),
        );
        let _ = transport.signal_punch("222222222").await;
        let req = wait_for(&|| {
            signal_server
                .received()
                .iter()
                .find_map(|m| match &m.union {
                    Some(Union::PunchHoleRequest(r)) => Some(r.clone()),
                    _ => None,
                })
        })
        .await
        .expect("应收到 PunchHoleRequest");
        // 本机无 NAT：观测端口 == 本地端口，故此处等价于「兜底本地端口」。
        let local = signal_server.client_udp().unwrap().port();
        assert_eq!(req.udp_port, i32::from(local));
    }

    /// 探测**无应答** → `Unknown`（fail-open），`udp_port` 兜底本地端口。
    #[tokio::test]
    async fn nat_probe_is_unknown_without_response() {
        let signal_server = FakeRendezvous::start().await;
        signal_server.state.silent_nat.store(true, Ordering::SeqCst);
        let transport = signal_server.make_transport().await;
        assert_eq!(
            transport.nat_class_for_test(),
            NatClass::Unknown,
            "无应答应判为未知（fail-open）"
        );
        assert_eq!(transport.public_udp_port_for_test(), None, "无观测值");

        signal_server.set_punch_response(
            "127.0.0.1:1".parse().unwrap(),
            Some(punch_hole_response::Union::IsLocal(true)),
        );
        let _ = transport.signal_punch("222222222").await;
        let req = wait_for(&|| {
            signal_server
                .received()
                .iter()
                .find_map(|m| match &m.union {
                    Some(Union::PunchHoleRequest(r)) => Some(r.clone()),
                    _ => None,
                })
        })
        .await
        .expect("应收到 PunchHoleRequest");
        let local = signal_server.client_udp().unwrap().port();
        assert_eq!(
            req.udp_port,
            i32::from(local),
            "无观测值时 udp_port 兜底本地端口"
        );
    }

    /// 回归：NAT 重绑后（休眠唤醒/换网）公网观测端口会变，控制器填进 `PunchHoleRequest`
    /// 的 `udp_port` 必须跟着刷新，不能钉在构造期的旧值上。
    #[tokio::test]
    async fn public_udp_port_refreshes_after_nat_rebinding() {
        let signal_server = FakeRendezvous::start().await;
        let transport = signal_server.make_transport().await;
        let first = transport
            .public_udp_port_for_test()
            .expect("构造期应有观测值");
        assert_eq!(first, signal_server.client_udp().unwrap().port());

        // 模拟 NAT 端口重绑：signal_server 此后观测到的源端口整体偏移 +7。
        signal_server.state.main_bump.store(7, Ordering::SeqCst);
        let refreshed = wait_for(&|| {
            transport
                .public_udp_port_for_test()
                .filter(|port| *port == first.wrapping_add(7))
        })
        .await;
        assert_eq!(
            refreshed,
            Some(first.wrapping_add(7)),
            "周期刷新应把 PunchHoleRequest.udp_port 更新到新映射端口"
        );

        signal_server.set_punch_response(
            "127.0.0.1:1".parse().unwrap(),
            Some(punch_hole_response::Union::IsLocal(true)),
        );
        let _ = transport.signal_punch("222222222").await;
        let req = wait_for(&|| {
            signal_server
                .received()
                .iter()
                .find_map(|m| match &m.union {
                    Some(Union::PunchHoleRequest(r)) => Some(r.clone()),
                    _ => None,
                })
        })
        .await
        .expect("应收到 PunchHoleRequest");
        assert_eq!(
            req.udp_port,
            i32::from(first.wrapping_add(7)),
            "打洞请求应使用刷新后的端口"
        );
    }

    /// 构造期探测无应答（端口被墙/服务端刚重启）时兜底本地端口；之后探测恢复应自动纠正为
    /// 服务端真正观测到的公网端口。
    #[tokio::test]
    async fn public_udp_port_recovers_after_silent_startup_probe() {
        let signal_server = FakeRendezvous::start().await;
        signal_server.state.silent_nat.store(true, Ordering::SeqCst);
        let transport = signal_server.make_transport().await;
        assert_eq!(transport.public_udp_port_for_test(), None);

        signal_server
            .state
            .silent_nat
            .store(false, Ordering::SeqCst);
        let local = signal_server.client_udp().unwrap().port();
        let recovered = wait_for(&|| transport.public_udp_port_for_test()).await;
        assert_eq!(
            recovered,
            Some(local),
            "探测恢复后应补上观测端口，而不是永远用本地端口"
        );
    }

    // ───────────────────────────── always_use_relay（两侧） ─────────────────────────────

    /// `always_use_relay` 控制器侧：直接走中继，**不**发 `PunchHoleRequest`。
    #[tokio::test]
    async fn always_use_relay_skips_punch_on_controller_side() {
        let signal_server = FakeRendezvous::start().await;
        signal_server.set_punch_response("127.0.0.1:1".parse().unwrap(), None);
        let transport = signal_server.make_transport_with(true).await;

        let established = transport
            .establish(
                dummy_request(
                    "s",
                    "222222222",
                    conn_id_from_token("t").to_be_bytes(),
                    Vec::new(),
                ),
                Role::Controller,
            )
            .await
            .unwrap();
        assert_eq!(
            established.path,
            TransportPath::Relay,
            "always_use_relay 应直接走中继"
        );
        assert!(
            !signal_server
                .received()
                .iter()
                .any(|m| matches!(m.union, Some(Union::PunchHoleRequest(_)))),
            "强制中继时不应发出 PunchHoleRequest"
        );
    }

    // ───────────────────────────── 会话内迁移（v12） ─────────────────────────────

    fn dummy_migrate_request(peer_name: &str, timeout: Duration) -> MigrateRequest {
        MigrateRequest {
            session_id: "sess-migrate".to_owned(),
            local_name: "111111111".to_owned(),
            peer_name: peer_name.to_owned(),
            params: RemoteParams {
                rendezvous_host: "127.0.0.1".into(),
                rendezvous_port: 21116,
                relay_port: 21117,
                relay_server: String::new(),
                always_use_relay: false,
            },
            punch_cookie: conn_id_from_token("migrate-token").to_be_bytes(),
            attempt: 1,
            hello_key: crate::punch::migration_hello_key("migrate-token"),
            timeout,
        }
    }

    /// `migration_supported` 只受强制中继（kill switch）约束；对称 NAT 不再一票否决。
    #[tokio::test]
    async fn migration_supported_only_gated_by_always_use_relay() {
        let signal_server = FakeRendezvous::start().await;

        let normal = signal_server.make_transport().await;
        assert!(normal.migration_supported(), "默认（cone NAT）应支持迁移");

        let forced_relay = signal_server.make_transport_with(true).await;
        assert!(
            !forced_relay.migration_supported(),
            "always_use_relay 时不应尝试迁移（两侧 kill switch）"
        );

        // 对称 NAT 由构造期的 `probe_nat` 判定，故必须在 `make_transport` 之前设置。
        signal_server
            .state
            .symmetric_nat
            .store(true, Ordering::SeqCst);
        let symmetric = signal_server.make_transport().await;
        assert_eq!(
            symmetric.nat_class_for_test(),
            NatClass::Symmetric,
            "前置条件：假 signal_server 应让本端被判为对称 NAT"
        );
        assert!(
            symmetric.migration_supported(),
            "对称 NAT 下直连迁移仍可能成功，不应一票否决"
        );
    }

    /// 直连迁移前导：合法帧通过，attempt / 角色 / 密钥不符或截断一律拒绝。
    #[test]
    fn migration_hello_frame_verifies_and_rejects_tampering() {
        let key = crate::punch::migration_hello_key("migrate-token");
        let frame = migration_hello_frame(&key, Role::Controller, 3);
        assert_eq!(frame.len(), MIGRATION_HELLO_LEN, "前导帧长度是线上契约");
        assert_eq!(&frame[..4], b"RTMG");
        assert!(
            verify_migration_hello(&frame, &key, 3, Role::Controller),
            "合法帧必须通过"
        );

        // attempt 不符（陈旧/重放的连接）。
        assert!(
            !verify_migration_hello(&frame, &key, 4, Role::Controller),
            "attempt 不符必须拒绝"
        );
        // 角色不符（两端都发同方向的前导 = 有人在冒充）。
        assert!(
            !verify_migration_hello(&frame, &key, 3, Role::Controlled),
            "角色不符必须拒绝"
        );
        // 密钥不符（不持有会话 token 的第三方）。
        let other = crate::punch::migration_hello_key("other-token");
        assert!(
            !verify_migration_hello(&frame, &other, 3, Role::Controller),
            "密钥不符必须拒绝"
        );

        // 篡改被 MAC 覆盖的字段：即使把期望值一起改成新值也必须拒绝。
        let mut tampered = frame;
        tampered[6..10].copy_from_slice(&4u32.to_be_bytes());
        assert!(
            !verify_migration_hello(&tampered, &key, 4, Role::Controller),
            "MAC 必须覆盖 attempt 字段"
        );
        let mut tampered = frame;
        tampered[4] = 2;
        assert!(
            !verify_migration_hello(&tampered, &key, 3, Role::Controller),
            "版本不符必须拒绝（且 MAC 覆盖版本）"
        );

        // 截断 / 空帧。
        assert!(!verify_migration_hello(
            &frame[..MIGRATION_HELLO_LEN - 1],
            &key,
            3,
            Role::Controller
        ));
        assert!(!verify_migration_hello(&[], &key, 3, Role::Controller));

        // 对端角色：被控端发的是 role=1，控制器侧应期望它。
        let peer = migration_hello_frame(&key, Role::Controlled, 3);
        assert!(verify_migration_hello(&peer, &key, 3, Role::Controlled));
        assert!(!verify_migration_hello(&peer, &key, 3, Role::Controller));
    }

    /// 假 signal_server **永不回** `PunchHoleResponse` 时，迁移必须在有界时间内失败，且**绝不**回退到
    /// 中继（不消费 `wait_relay_push`、不发 `RequestRelay`）。
    #[tokio::test]
    async fn migrate_controller_without_punch_signal_fails_fast() {
        let signal_server = FakeRendezvous::start().await;
        // 默认 `punch_response = None` → 假 signal_server 对 `PunchHoleRequest` 保持沉默。
        let transport = signal_server.make_transport().await;

        let started = Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(6),
            transport.migrate(
                dummy_migrate_request("222222222", Duration::from_secs(1)),
                Role::Controller,
            ),
        )
        .await
        .expect("迁移不应拖到中继等待窗口");
        let elapsed = started.elapsed();

        let err = result.expect_err("无打洞信令时迁移必须失败，而不是回退中继");
        assert!(
            matches!(err, RemoteError::Signaling(_)),
            "应是信令类错误，实际 {err:?}"
        );
        assert!(
            elapsed < Duration::from_secs(6),
            "必须在有界时间内失败，实测 {elapsed:?}"
        );
        assert!(
            elapsed < RELAY_WAIT,
            "绝不能等满中继窗口 RELAY_WAIT({RELAY_WAIT:?})，实测 {elapsed:?}"
        );
        assert!(
            !signal_server
                .received()
                .iter()
                .any(|m| matches!(m.union, Some(Union::RequestRelay(_)))),
            "迁移失败不得发出中继请求"
        );
    }

    /// `always_use_relay` 被控端侧：也直接走中继（旧实现忽略它，规则不对称）。
    #[tokio::test]
    async fn always_use_relay_skips_punch_on_controlled_side() {
        let signal_server = FakeRendezvous::start().await;
        let transport = signal_server.make_transport_with(true).await;
        let client_udp = signal_server.client_udp().unwrap();
        let session_id = "sess-relay";

        // 并发：establish 等中继推送；从旁发一条 UDP RequestRelay 把它唤醒。
        let est = transport.establish(
            dummy_request(session_id, "", [0u8; 8], Vec::new()),
            Role::Controlled,
        );
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let push = encode_datagram(&RendezvousMessage::with(Union::RequestRelay(
            RequestRelay {
                id: "111111111".into(),
                uuid: session_id.into(),
                ..Default::default()
            },
        )));
        tokio::time::sleep(Duration::from_millis(100)).await;
        sender.send_to(&push, client_udp).await.unwrap();

        let established = tokio::time::timeout(Duration::from_secs(5), est)
            .await
            .expect("应在预算内完成")
            .unwrap();
        assert_eq!(established.path, TransportPath::Relay);
    }

    /// 中继先行：打洞目标不可达（会耗满打洞预算）时，控制器应在 RELAY_HEAD_START 附近就
    /// 经中继建立会话，而不是等满 3s 打洞预算才回退中继（P1）。
    #[tokio::test]
    async fn relay_starts_within_head_start_while_direct_is_still_pending() {
        let signal_server = FakeRendezvous::start().await;
        // 绑住但不读不回的 UDP 地址：打洞握手必然耗满 PUNCH_BUDGET。
        let dead = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead.local_addr().unwrap();
        signal_server.set_punch_response(dead_addr, None);
        let transport = signal_server.make_transport().await;

        let started = Instant::now();
        let established = transport
            .establish(
                dummy_request(
                    "sess-relay-first",
                    "222222222",
                    conn_id_from_token("relay-first-token").to_be_bytes(),
                    Vec::new(),
                ),
                Role::Controller,
            )
            .await
            .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(
            established.path,
            TransportPath::Relay,
            "直连仍挂起时应由中继先行"
        );
        assert!(
            elapsed < Duration::from_millis(900),
            "中继应在 HEAD_START(400ms) 附近接管首帧，实测 {elapsed:?}"
        );
        drop(dead);
    }

    /// 多套接字 accept（P2）：被控端在第二条 IPv4 套接字上收到 SYN 时应能建立打洞流
    /// （回复也必须来自该套接字，否则 NAT 映射对不上）。
    #[tokio::test]
    async fn multi_socket_accept_uses_secondary_socket() {
        let signal_server = FakeRendezvous::start().await;
        let cfg = signal_server.make_config(false);
        let transport = RemoteAccessTransport::new_with_udp_count(cfg, 2)
            .await
            .unwrap();
        let addrs = transport
            .candidate_state
            .v4_public_addrs
            .lock()
            .unwrap()
            .clone();
        let primary = addrs
            .first()
            .and_then(|addr| *addr)
            .expect("主套接字应有观测地址");
        let secondary = addrs
            .get(1)
            .and_then(|addr| *addr)
            .expect("第二条套接字应有观测地址");
        assert_ne!(primary, secondary, "两条套接字应有不同映射地址");

        let conn_id = conn_id_from_token("multi-socket-token");
        let (_peer_addr, peer_handle) = spawn_fake_connector(conn_id, secondary).await;
        let established = tokio::time::timeout(
            Duration::from_secs(3),
            transport.establish(
                dummy_request("sess-multi", "", conn_id.to_be_bytes(), Vec::new()),
                Role::Controlled,
            ),
        )
        .await
        .expect("多套接字 accept 应在预算内成功")
        .unwrap();
        assert_eq!(
            established.path,
            TransportPath::Punch,
            "经第二条套接字收到 SYN 也应建立 UDP 打洞流"
        );
        let mut stream = established.stream;
        let mut peer = peer_handle.await.unwrap().unwrap().stream;
        peer.write_all(b"hi").await.unwrap();
        let mut buf = [0u8; 2];
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hi");
    }

    /// 打洞请求必须带上多候选列表与 force_punch 标志（P2/P4 协议扩展）。
    #[tokio::test]
    async fn punch_request_carries_candidates_and_force_flag() {
        let signal_server = FakeRendezvous::start().await;
        signal_server.set_punch_response("127.0.0.1:9".parse().unwrap(), None);
        let transport = signal_server.make_transport().await;
        let _ = transport.signal_punch_ex("222222222", true).await;
        let request = signal_server
            .received()
            .into_iter()
            .find_map(|msg| match msg.union {
                Some(Union::PunchHoleRequest(req)) => Some(req),
                _ => None,
            })
            .expect("应收到 PunchHoleRequest");
        assert!(request.force_punch, "force_punch 应随请求上线");
        assert!(!request.candidates.is_empty(), "请求应携带本端候选列表");
        assert!(
            request
                .candidates
                .iter()
                .any(|c| c.kind == 1 && c.proto == 0 && !c.addr.is_empty()),
            "候选列表应包含 server-reflexive UDP 候选"
        );
    }

    /// 线上候选编解码：v4/v6/TCP 都能还原，非法条目丢弃并按优先级排序（P2/P4）。
    #[test]
    fn candidate_wire_roundtrip_filters_invalid_entries() {
        let v4: SocketAddr = "203.0.113.5:40000".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::9]:40001".parse().unwrap();
        let tcp: SocketAddr = "203.0.113.5:41000".parse().unwrap();
        let local = vec![
            LocalCandidate {
                socket: 1,
                kind: CandidateKind::ServerReflexive,
                proto: CandidateProto::Udp,
                addr: v4,
                priority: candidate::PRIORITY_REFLEXIVE,
            },
            LocalCandidate {
                socket: V6_SOCKET,
                kind: CandidateKind::ServerReflexive,
                proto: CandidateProto::Udp,
                addr: v6,
                priority: candidate::PRIORITY_V6,
            },
            LocalCandidate {
                socket: 0,
                kind: CandidateKind::ServerReflexive,
                proto: CandidateProto::Tcp,
                addr: tcp,
                priority: candidate::PRIORITY_TCP,
            },
        ];
        let mut wire = encode_candidates(&local);
        // 塞一条坏 kind 与一条坏地址：解码时都必须被丢弃。
        wire.push(WireCandidate {
            id: 99,
            kind: 999,
            proto: 0,
            addr: addr::encode(v4),
            priority: 1,
            generation: 0,
        });
        wire.push(WireCandidate {
            id: 100,
            kind: 1,
            proto: 0,
            addr: vec![1, 2, 3],
            priority: 1,
            generation: 0,
        });
        let decoded = decode_candidates(&wire);
        assert_eq!(decoded.len(), 3, "应保留 3 条合法候选并丢弃坏条目");
        assert_eq!(decoded[0].addr, v6, "IPv6 候选（优先级最低数值）应排最前");
        assert!(decoded
            .iter()
            .any(|c| c.proto == CandidateProto::Tcp && c.addr == tcp));
    }
}
