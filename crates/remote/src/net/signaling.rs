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

mod hello;
mod session_net;
mod transport;
mod udp;

pub use transport::RemoteAccessTransport;

use crate::error::{RemoteError, RemoteResult};
use crate::transport::{
    EstablishRequest, EstablishedStream, MigrateRequest, Role, TransportEstablisher,
};
use async_trait::async_trait;
use bytes::BytesMut;
use rust_tunnel_common::protocol::RemoteParams;
use rust_tunnel_remote_access::frame::{frame, FrameCodec};
use rust_tunnel_remote_access::proto::{ProstMessage, RendezvousMessage};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Mutex;
use tokio_util::codec::Decoder as _;
use tracing::debug;

/// 客户端版本串（非空即可；服务端据此决定是否对 `ID ‖ 公钥` 签名）。
pub(super) const CLIENT_VERSION: &str = "1.2.2";

/// 心跳间隔；必须小于 signal_server 的 `REG_TIMEOUT`（30s）。
pub(super) const REGISTER_INTERVAL: Duration = Duration::from_secs(15);

/// 刷新「服务端观测到的公网 UDP 端口」的间隔。
///
/// 构造期只探测一次；但 NAT 映射会随 **休眠唤醒 / 换网 / 路由器重拨 / NAT 超时** 变化。
/// 被控端自己的地址由 signal_server 的 `RegisterPeer` 心跳每 15s 刷新，控制器填进
/// `PunchHoleRequest.udp_port` 的却不能用启动时的旧值——否则对端会往一个已经不存在的
/// NAT 映射端口反向打洞，本端过滤窗口也只对错误端口开放，打洞必失败（典型现象：同一台
/// 机器做被控端能 P2P、做控制器就不行，直到重启客户端）。故每 5s 从同一个套接字发一次
/// `TestNatRequest`，用 `TestNatResponse` 刷新下面这个共享端口。
#[cfg(not(test))]
pub(super) const PUBLIC_PORT_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// 测试里缩短刷新间隔，避免单测等 5 秒。
#[cfg(test)]
pub(super) const PUBLIC_PORT_REFRESH_INTERVAL: Duration = Duration::from_millis(150);

/// 等待中继信令推送的最长时间（略小于中继的 `pair_window`）。
pub(super) const RELAY_WAIT: Duration = Duration::from_secs(25);

/// 直连尝试的连接超时。
pub(super) const DIRECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);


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
pub(super) const DIRECT_SIGNAL_TIMEOUT: Duration = Duration::from_secs(3);

/// 打洞用 IPv4 UDP 套接字条数（主套接字 + 端口预测/多映射兄弟套接字）。
///
/// 测试里固定 1 条，避免既有假会合服务端用例被多条探测干扰；生产 3 条：多组独立 NAT 映射
/// 既是多一次命中机会，也为端口预测提供样本（移动端可后续按功耗调成 2）。
pub(super) const UDP_SOCKET_COUNT: usize = if cfg!(test) { 1 } else { 3 };

/// 中继先行的"起跑延迟"：直连路径先独跑这么久，中继信令才发出。
///
/// 直连能在这个窗口内成功就直接用直连；否则中继立刻接管首帧，直连转为后台迁移尝试。
/// 既不让首帧等满打洞预算，也给低延迟直连留出赢面。
pub(super) const RELAY_HEAD_START: Duration = Duration::from_millis(400);

/// 被控端收到中继推送后，给正在进行的直连/打洞留的短宽限。
pub(super) const RELAY_DIRECT_GRACE: Duration = Duration::from_millis(600);

/// 被控端收到 `PunchHole` 后反向打洞（开 NAT 过滤窗）的总窗口。
///
/// 覆盖控制器并行检查 + 迁移的完整时间窗，不能像旧实现那样只持续一个
/// [`PUNCH_BUDGET`](3s)——否则控制器晚一点发出的 SYN 会落在已关闭的窗口外。
pub(super) const PUNCH_BACK_WINDOW: Duration = Duration::from_secs(8);

/// 有 IPv6 候选时它先独跑的时间（保持"v6 优先"），失败或超时后再与 v4 并行。
pub(super) const V6_HEAD_START: Duration = Duration::from_millis(350);

/// 线上候选列表上限（服务端同样按 16 截断）。
pub(super) const MAX_WIRE_CANDIDATES: usize = 16;

/// 端口映射（UPnP/PCP）后台申请的总预算。
pub(super) const MAP_PORT_TIMEOUT: Duration = Duration::from_millis(1500);

/// TCP P2P 同时打开的单次预算。
pub(super) const TCP_PUNCH_BUDGET: Duration = Duration::from_secs(3);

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
pub(super) fn encode_message(msg: &RendezvousMessage) -> RemoteResult<BytesMut> {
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
pub(super) fn strip_port(host: &str) -> &str {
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
pub(super) fn prefer_ipv4(mut addrs: Vec<SocketAddr>) -> Option<SocketAddr> {
    if let Some(pos) = addrs.iter().position(SocketAddr::is_ipv4) {
        return Some(addrs.swap_remove(pos));
    }
    addrs.into_iter().next()
}

/// 解析主机 + 端口为套接字地址。
///
/// `host` 允许带端口（见 [`strip_port`]），带的端口会被忽略，以 `port` 为准。
pub(super) async fn resolve(host: &str, port: u16) -> RemoteResult<SocketAddr> {
    let host = strip_port(host);
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|err| RemoteError::Signaling(format!("无法解析 {host}:{port}: {err}")))?
        .collect();
    prefer_ipv4(addrs).ok_or_else(|| RemoteError::Signaling(format!("{host}:{port} 无可用地址")))
}

/// 读一条带长度前缀帧的会合消息（复用 `remote_access::frame::FrameCodec` 的可变长头部解析）。
pub(super) async fn read_message<R: AsyncRead + Unpin>(reader: &mut R) -> RemoteResult<RendezvousMessage> {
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
mod tests;
