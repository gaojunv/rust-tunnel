//! 远程接入会合服务器的在线对端登记表。
//!
//! 每个客户端名一条记录，保存它在**控制通道上的可达地址**与最近一次心跳时间。
//! 会合服务器本身不转发任何会话数据，它的全部价值就是回答：
//!
//! - 「客户端 `x` 现在在线吗？它的公网地址是什么？」——打洞与中继寻址要用
//!   （[`PeerRegistry::lookup`]）。
//!
//! 对端身份就是客户端名（与 `RemoteCapability` / `RemoteConnectRequest` 一致），
//! 不再有独立的数字 ID。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

/// 超过这个时长没有心跳就视为离线。
pub const REG_TIMEOUT: Duration = Duration::from_secs(30);

/// 客户端名长度上限。
pub const MAX_PEER_ID_LEN: usize = 253;

/// 对端在登记表里的状态。
#[derive(Debug)]
struct Peer {
    /// 最近一次心跳/注册的来源地址；`port == 0` 表示还没有可用地址。
    socket_addr: SocketAddr,
    /// 最近一次心跳时间；`None` 表示从未心跳过。
    last_reg_time: Option<Instant>,
}

impl Default for Peer {
    fn default() -> Self {
        Self {
            socket_addr: SocketAddr::from(([0, 0, 0, 0], 0)),
            last_reg_time: None,
        }
    }
}

impl Peer {
    fn elapsed(&self) -> Duration {
        self.last_reg_time.map_or(REG_TIMEOUT, |t| t.elapsed())
    }

    fn is_online(&self) -> bool {
        self.elapsed() < REG_TIMEOUT
    }
}

/// 对端的对外只读视图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerView {
    /// 最近一次心跳/注册的来源地址。
    pub socket_addr: SocketAddr,
    /// 距最近一次心跳的时长。
    pub elapsed: Duration,
}

impl PeerView {
    /// 是否仍在 [`REG_TIMEOUT`] 内。
    #[must_use]
    pub fn is_online(&self) -> bool {
        self.elapsed < REG_TIMEOUT
    }
}

/// TCP 打洞端点登记：客户端经 TCP 信令连接自报客户端名，服务端记下这条连接的源地址。
///
/// 与 UDP 登记表（`peers`）分开存放：这里记的是**信令连接的公网 TCP 地址**，只用于
/// TCP 同时打开的候选交换，不参与 UDP 打洞地址的任何查询。
#[derive(Debug, Clone, Copy)]
struct TcpEndpoint {
    /// 最近一次登记时观测到的 TCP 源地址。
    addr: SocketAddr,
    /// 最近一次登记时间。
    last_reg: Instant,
}

/// 对端登记表（全部状态在内存里；进程重启后由客户端重新登记）。
#[derive(Debug, Default)]
pub struct PeerRegistry {
    peers: RwLock<HashMap<String, Peer>>,
    /// TCP 打洞端点表：客户端名 → 信令连接源地址；与 `peers` 相互独立。
    tcp_endpoints: RwLock<HashMap<String, TcpEndpoint>>,
}

impl PeerRegistry {
    /// 建一张空登记表。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 处理一次心跳登记：刷新客户端名的来源地址与最近心跳时间。
    ///
    /// 名字为空或超长时忽略。
    pub async fn register_peer(&self, name: &str, addr: SocketAddr) {
        if name.is_empty() || name.len() > MAX_PEER_ID_LEN {
            return;
        }
        let mut peers = self.peers.write().await;
        let peer = peers.entry(name.to_owned()).or_default();
        peer.socket_addr = addr;
        peer.last_reg_time = Some(Instant::now());
    }

    /// 查一个客户端名的在线情况；未知名字返回 `None`。
    pub async fn lookup(&self, name: &str) -> Option<PeerView> {
        self.peers.read().await.get(name).map(|p| PeerView {
            socket_addr: p.socket_addr,
            elapsed: p.elapsed(),
        })
    }

    /// 按来源 IP 反查「唯一在线对端」的登记 UDP 映射地址。
    ///
    /// 老客户端发 `PunchHoleRequest` 时不带自己的客户端名；同一出口 NAT 后通常只登记着它
    /// 自己这一条心跳记录，于是按 IP 可以唯一命中。同一 IP 下有多个在线对端时**有歧义、
    /// 不猜**（返回 `None`，调用方回退客户端自报端口）。
    pub async fn unique_online_by_ip(&self, ip: IpAddr) -> Option<SocketAddr> {
        let peers = self.peers.read().await;
        let mut found: Option<SocketAddr> = None;
        for p in peers.values() {
            if p.is_online() && p.socket_addr.port() != 0 && p.socket_addr.ip() == ip {
                if found.is_some() {
                    return None;
                }
                found = Some(p.socket_addr);
            }
        }
        found
    }

    /// 登记（或刷新）一个客户端名的 TCP 打洞端点。
    ///
    /// `addr` 应是服务端观测到的信令连接源地址，而不是客户端自报值。名字为空或超长时忽略。
    pub async fn register_tcp_endpoint(&self, name: &str, addr: SocketAddr) {
        if name.is_empty() || name.len() > MAX_PEER_ID_LEN {
            return;
        }
        let mut endpoints = self.tcp_endpoints.write().await;
        endpoints.insert(
            name.to_owned(),
            TcpEndpoint {
                addr,
                last_reg: Instant::now(),
            },
        );
    }

    /// 查一个客户端名的 TCP 打洞端点。
    ///
    /// 仅在最近一次登记不超过 [`REG_TIMEOUT`] 且端口非零时返回 `Some`；否则视为已过期。
    pub async fn lookup_tcp_endpoint(&self, name: &str) -> Option<SocketAddr> {
        let endpoints = self.tcp_endpoints.read().await;
        let ep = endpoints.get(name)?;
        if ep.last_reg.elapsed() > REG_TIMEOUT || ep.addr.port() == 0 {
            return None;
        }
        Some(ep.addr)
    }

    /// 把一组客户端名的在线状态写成 `OnlineResponse.states` 位图（每字节高位在前）。
    pub async fn online_bitmap(&self, names: &[String]) -> Vec<u8> {
        let peers = self.peers.read().await;
        let mut states = vec![0u8; names.len().div_ceil(8)];
        for (i, name) in names.iter().enumerate() {
            if peers.get(name).is_some_and(Peer::is_online) {
                states[i / 8] |= 0x80 >> (i % 8);
            }
        }
        states
    }

    /// 当前在线（[`REG_TIMEOUT`] 内有心跳）的对端数。
    pub async fn online_count(&self) -> usize {
        self.peers
            .read()
            .await
            .values()
            .filter(|p| p.is_online())
            .count()
    }

    /// 登记过的对端总数（含已离线）。
    pub async fn len(&self) -> usize {
        self.peers.read().await.len()
    }

    /// 登记表是否为空。
    pub async fn is_empty(&self) -> bool {
        self.peers.read().await.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TCP 端点登记后可查到；名字非法、端口为 0 或未登记时查不到，且不污染 UDP 登记表。
    #[tokio::test]
    async fn tcp_endpoint_register_and_lookup() {
        let reg = PeerRegistry::new();
        let addr: SocketAddr = "203.0.113.7:40000".parse().expect("测试地址应可解析");
        reg.register_tcp_endpoint("home", addr).await;
        assert_eq!(reg.lookup_tcp_endpoint("home").await, Some(addr));
        assert_eq!(reg.lookup_tcp_endpoint("missing").await, None);

        // 空名与超长名忽略。
        reg.register_tcp_endpoint("", addr).await;
        assert_eq!(reg.lookup_tcp_endpoint("").await, None);
        let too_long = "x".repeat(MAX_PEER_ID_LEN + 1);
        reg.register_tcp_endpoint(&too_long, addr).await;
        assert_eq!(reg.lookup_tcp_endpoint(&too_long).await, None);

        // 端口 0 视为不可用。
        let zero: SocketAddr = "203.0.113.7:0".parse().expect("测试地址应可解析");
        reg.register_tcp_endpoint("zero", zero).await;
        assert_eq!(reg.lookup_tcp_endpoint("zero").await, None);

        // 不写入 UDP 登记表。
        assert!(reg.lookup("home").await.is_none());
    }

    /// 超过 [`REG_TIMEOUT`] 未刷新的 TCP 端点不再返回。
    #[tokio::test]
    async fn tcp_endpoint_expires_after_reg_timeout() {
        let reg = PeerRegistry::new();
        let addr: SocketAddr = "203.0.113.7:40000".parse().expect("测试地址应可解析");
        let stale = Instant::now()
            .checked_sub(REG_TIMEOUT + Duration::from_secs(1))
            .expect("系统运行时长应超过 REG_TIMEOUT");
        reg.tcp_endpoints.write().await.insert(
            "stale".to_owned(),
            TcpEndpoint {
                addr,
                last_reg: stale,
            },
        );
        assert_eq!(reg.lookup_tcp_endpoint("stale").await, None);
    }
}
