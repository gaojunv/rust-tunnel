//! TCP P2P（TCP 同时打开 / simultaneous open）基础模块。
//!
//! # 定位
//!
//! 当 UDP 被企业防火墙拦截、或双方 NAT 都是对称型时，UDP 打洞往往无解；TCP 同时打开提供了
//! 另一条直连路径（对标 ToDesk 的「P2P TCP」）。本模块只负责**在本地固定 TCP 端口 `L` 上
//! 建立一条已完成三次握手的裸 TCP 流**，不做端点登记、不做鉴权、不接会话层：
//!
//! - 端点登记（用同一个本地端口 `L` 向会合服务发起 TCP 连接，让服务端观测公网映射）由
//!   signaling 层负责，通过 [`TcpPuncher::local_port`] 取端口；
//! - 裸流上的 token 鉴权前导由调用方负责。**本模块返回的任何流都未经鉴权**：固定端口是
//!   公开可探测的，任何知道该端口的人都能连进来，调用方必须在握手前导里校验 token 并丢弃
//!   不匹配的流；
//! - 并发的多个 [`TcpPuncher::connect`] 调用会各自等待 listener 的 `accept`，竞态下一条
//!   入站连接可能被不相干的调用取走——同样由调用方的前导鉴权兜底，本模块保持简单。
//!
//! # 同时打开的结构
//!
//! 一次 `connect(peer, budget)` 并行等待三件事，先成功者胜出：
//!
//! 1. 本端 listener（绑定 `0.0.0.0:L`）收到外部入站连接（对端可能同时向我们的公网映射发起
//!    连接）；
//! 2. 用一条同样绑定本地 `0.0.0.0:L` 的出站套接字向 `peer` 发起 `connect`（出站 SYN 打开
//!    本端 NAT 的过滤窗口，并期望与对端的入站 SYN 在公网上交叉）；
//! 3. `budget` 超时计时器。
//!
//! 任一出站连接成功也返回该流（普通三次握手，如对方 listener 接受）；入站 `accept` 成功
//! 同样返回。`budget` 耗尽返回 [`std::io::ErrorKind::TimedOut`]。
//!
//! # 平台差异与降级
//!
//! - 监听套接字与出站套接字都先 `SO_REUSEADDR` 再 `bind`。Windows 上监听与出站共用同一
//!   本地端口依赖该选项（且要求两个套接字都设置）；Windows 的 `SO_REUSEADDR` 语义较宽松，
//!   同端口上新绑定的套接字可能分走后续入站连接，这是平台固有限制，调用方需容忍偶发失败。
//! - Linux 等平台通常不允许第二条套接字仅凭 `SO_REUSEADDR` 绑定到已有 listener 的
//!   `0.0.0.0:L`。此时出站 `bind` 失败会记录 `debug` 日志并**降级**为不绑定本地端口的普通
//!   `TcpStream::connect(peer)`：这不再是严格意义的「同时打开」，但仍保留 listener 的被动
//!   入站方向，可覆盖「对端已能直连我们」或「双方可直连」的场景。
//! - listener 固定为 IPv4 通配地址。`peer` 是 IPv6 时无法与 IPv4 listener 配对，只做出站
//!   普通直连尝试（不参与同时打开）；入站分支仍会等待（通常会由超时结束）。
//!
//! 本模块**不关闭**监听套接字：`TcpPuncher` 设计为长期持有、在多次 `connect` 之间复用。

use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpSocket, TcpStream};

/// listener 的 `listen` backlog。
const LISTEN_BACKLOG: u32 = 128;

/// 本地固定的 TCP 打洞端点（同时打开用）。
///
/// 持有绑定在 `0.0.0.0:L` 的监听套接字，供后续所有 [`Self::connect`] 尝试接受入站连接。
/// 构造后端口 `L` 保持不变，直到本结构被丢弃（进程内建议长期持有）。
pub(crate) struct TcpPuncher {
    /// 固定本地端口上的监听套接字（被动方向，同时用于端口复用）。
    listener: TcpListener,
    /// 本端固定 TCP 端口 `L`（非 0）。
    local_port: u16,
}

impl TcpPuncher {
    /// 尝试在通配地址上绑定一个可复用的 TCP 监听端口作为固定打洞端口。
    ///
    /// 流程：`TcpSocket::new_v4()` → 设置 `SO_REUSEADDR` → `bind(0.0.0.0:0)` 取系统分配的
    /// 非 0 端口 `L` → `listen`。绑定失败、系统不支持 `SO_REUSEADDR` 或拿不到非 0 端口时
    /// 返回 `None`（调用方视为关闭 TCP P2P）。
    pub(crate) fn bind() -> Option<Arc<Self>> {
        let socket = match TcpSocket::new_v4() {
            Ok(socket) => socket,
            Err(error) => {
                tracing::debug!(%error, "TCP 打洞：创建 IPv4 套接字失败，关闭 TCP P2P");
                return None;
            }
        };
        if let Err(error) = socket.set_reuseaddr(true) {
            tracing::debug!(%error, "TCP 打洞：监听套接字设置 SO_REUSEADDR 失败，关闭 TCP P2P");
            return None;
        }
        let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
        if let Err(error) = socket.bind(bind_addr) {
            tracing::debug!(%error, "TCP 打洞：监听套接字绑定通配地址失败，关闭 TCP P2P");
            return None;
        }
        let local_port = match socket.local_addr() {
            Ok(addr) if addr.port() != 0 => addr.port(),
            Ok(_) => {
                tracing::debug!("TCP 打洞：系统分配的监听端口为 0，关闭 TCP P2P");
                return None;
            }
            Err(error) => {
                tracing::debug!(%error, "TCP 打洞：读取监听端口失败，关闭 TCP P2P");
                return None;
            }
        };
        let listener = match socket.listen(LISTEN_BACKLOG) {
            Ok(listener) => listener,
            Err(error) => {
                tracing::debug!(%error, port = local_port, "TCP 打洞：listen 失败，关闭 TCP P2P");
                return None;
            }
        };
        tracing::debug!(port = local_port, "TCP 打洞：固定打洞端点已就绪");
        Some(Arc::new(Self {
            listener,
            local_port,
        }))
    }

    /// 本端固定 TCP 端口 `L`。
    ///
    /// 上层（signaling）用同一端口向会合服务器做 TCP 端点登记；本模块不做登记。
    pub(crate) fn local_port(&self) -> u16 {
        self.local_port
    }

    /// 面向 `peer` 做一次同时打开尝试，最多等 `budget`。
    ///
    /// 并发等待：listener 的入站 `accept`、绑定本地端口 `L` 的出站 `connect`、超时计时器。
    /// 任一方向成功建立 TCP 流（完成三次握手）即返回该流；超时返回
    /// [`io::ErrorKind::TimedOut`]（消息为 `TCP 同时打开超时`）；listener 本身 `accept`
    /// 出错则返回该错误。
    ///
    /// 返回的流**未经鉴权**，调用方必须自行校验对端前导。多个并发调用共享同一个 listener，
    /// 入站连接可能被任意一个等待中的调用取走，同样由调用方鉴权兜底。
    pub(crate) async fn connect(
        &self,
        peer: SocketAddr,
        budget: Duration,
    ) -> io::Result<TcpStream> {
        let deadline = tokio::time::Instant::now() + budget;
        let outbound = self.connect_outbound(peer);
        tokio::pin!(outbound);
        let mut outbound_pending = true;
        let timer = tokio::time::sleep_until(deadline);
        tokio::pin!(timer);

        loop {
            tokio::select! {
                // 优先处理入站方向：在 Windows 上出站套接字绑定同端口可能分走后续入站连接，
                // 已经排进 listener backlog 的连接应尽早取走。
                biased;
                accepted = self.listener.accept() => {
                    match accepted {
                        Ok((stream, from)) => {
                            tracing::debug!(
                                peer = %from,
                                local_port = self.local_port,
                                "TCP 打洞：入站方向建立连接"
                            );
                            return Ok(stream);
                        }
                        Err(error) => {
                            tracing::debug!(
                                %error,
                                local_port = self.local_port,
                                "TCP 打洞：accept 失败"
                            );
                            return Err(error);
                        }
                    }
                }
                result = &mut outbound, if outbound_pending => {
                    outbound_pending = false;
                    match result {
                        Ok(stream) => {
                            tracing::debug!(
                                %peer,
                                local_port = self.local_port,
                                "TCP 打洞：出站方向建立连接"
                            );
                            return Ok(stream);
                        }
                        Err(error) => {
                            // 出站失败（被拒绝、不可达、超时等）不终止尝试：继续等入站方向，
                            // 直到 budget 耗尽。
                            tracing::debug!(
                                %error,
                                %peer,
                                local_port = self.local_port,
                                "TCP 打洞：出站方向失败，继续等待入站方向"
                            );
                        }
                    }
                }
                () = &mut timer => {
                    tracing::debug!(
                        %peer,
                        local_port = self.local_port,
                        budget_ms = budget.as_millis(),
                        "TCP 打洞：同时打开超时"
                    );
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "TCP 同时打开超时"));
                }
            }
        }
    }

    /// 发起出站连接尝试。
    ///
    /// - IPv4 对端：新建套接字、设置 `SO_REUSEADDR`、绑定 `0.0.0.0:L` 后 `connect(peer)`，
    ///   使出站连接与 listener 共用本地端口 `L`（真正的同时打开）；
    /// - 若出站绑定本地端口失败（典型为 Linux 不允许第二条套接字以 `SO_REUSEADDR` 绑定到
    ///   已有 listener 的端口），降级为不绑定本地端口的 [`TcpStream::connect`]；
    /// - IPv6 对端：listener 为 IPv4，无法配对，仅做普通直连尝试。
    async fn connect_outbound(&self, peer: SocketAddr) -> io::Result<TcpStream> {
        match peer {
            SocketAddr::V4(_) => match Self::outbound_socket_v4(self.local_port) {
                Ok(socket) => socket.connect(peer).await,
                Err(error) => {
                    tracing::debug!(
                        %error,
                        local_port = self.local_port,
                        %peer,
                        "TCP 打洞：出站套接字绑定本地端口失败，降级为不绑定本地端口的普通直连"
                    );
                    TcpStream::connect(peer).await
                }
            },
            SocketAddr::V6(_) => {
                tracing::debug!(
                    %peer,
                    local_port = self.local_port,
                    "TCP 打洞：IPv6 对端无法与 IPv4 listener 同时打开，仅尝试普通出站直连"
                );
                TcpStream::connect(peer).await
            }
        }
    }

    /// 构造一条绑定到 `0.0.0.0:L` 的出站 IPv4 套接字（带 `SO_REUSEADDR`）。
    fn outbound_socket_v4(local_port: u16) -> io::Result<TcpSocket> {
        let socket = TcpSocket::new_v4()?;
        socket.set_reuseaddr(true)?;
        let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, local_port));
        socket.bind(bind_addr)?;
        Ok(socket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// 测试 1：`bind` 成功、端口非 0，两次绑定端口不同。
    #[tokio::test]
    async fn bind_assigns_distinct_nonzero_ports() {
        let first = TcpPuncher::bind().expect("首次 bind 应成功");
        let second = TcpPuncher::bind().expect("第二次 bind 应成功");
        assert_ne!(first.local_port(), 0, "端口不应为 0");
        assert_ne!(second.local_port(), 0, "端口不应为 0");
        assert_ne!(
            first.local_port(),
            second.local_port(),
            "两次 bind 应拿到不同端口"
        );
    }

    /// 测试 2（主断言）：外部主动连到 listener 并排在 backlog 里，`connect` 的入站分支
    /// 应在超时前接到这条连接并能双向收发。
    #[tokio::test]
    async fn connect_accepts_pending_inbound() {
        let puncher = TcpPuncher::bind().expect("bind 应成功");
        let port = puncher.local_port();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        let connector = tokio::spawn(async move {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .expect("外部连接应成功");
            // `connect` 返回时三次握手已完成，连接已排进 listener backlog。
            ready_tx.send(()).expect("通知就绪应成功");
            stream.write_all(b"ping").await.expect("写 ping 应成功");
            let mut buf = [0u8; 4];
            stream.read_exact(&mut buf).await.expect("读 pong 应成功");
            assert_eq!(&buf, b"pong");
        });
        // 等外部握手先排进 listener backlog，再触发同时打开（此时才会绑定出站套接字，
        // 避免 Windows 上同端口复用套接字分走这条入站连接）。
        ready_rx.await.expect("应收到就绪信号");

        let mut stream = puncher
            .connect(
                SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1)),
                Duration::from_secs(1),
            )
            .await
            .expect("应接到已排队的入站连接，而不是超时");
        let mut buf = [0u8; 4];
        stream.read_exact(&mut buf).await.expect("读 ping 应成功");
        assert_eq!(&buf, b"ping");
        stream.write_all(b"pong").await.expect("写 pong 应成功");
        connector.await.expect("连接任务不应 panic");
    }

    /// 测试 3：两个 puncher 互相向对方的固定端口发起同时打开尝试。
    ///
    /// 说明：两端各自绑定本机不同端口，并非严格意义「同一端口复用」的交叉，但覆盖了
    /// 双向出站 `connect` + listener `accept` 与并发超时控制。Windows 上出站套接字与
    /// listener 共用本地端口可能分走对方的入站 SYN（平台 `SO_REUSEADDR` 语义导致），
    /// 因此这里只断言「至少一端成功」；若任一端失败也不应挂起超过预算。
    #[tokio::test]
    async fn simultaneous_open_at_least_one_direction_succeeds() {
        let puncher_a = TcpPuncher::bind().expect("A bind 应成功");
        let puncher_b = TcpPuncher::bind().expect("B bind 应成功");
        let peer_a = SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::LOCALHOST,
            puncher_b.local_port(),
        ));
        let peer_b = SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::LOCALHOST,
            puncher_a.local_port(),
        ));
        let budget = Duration::from_secs(2);
        let started = tokio::time::Instant::now();

        let (result_a, result_b) = tokio::join!(
            puncher_a.connect(peer_a, budget),
            puncher_b.connect(peer_b, budget),
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(2800),
            "connect 应受预算约束，实际耗时 {elapsed:?}"
        );
        let succeeded = usize::from(result_a.is_ok()) + usize::from(result_b.is_ok());
        assert!(
            succeeded >= 1,
            "至少一端应建立连接：A={:?} B={:?}",
            result_a.as_ref().map(|_| ()),
            result_b.as_ref().map(|_| ())
        );
    }

    /// 测试 4：无对端时 `connect` 在预算附近返回 `TimedOut`，不长时间挂起。
    #[tokio::test]
    async fn connect_times_out_without_peer() {
        let puncher = TcpPuncher::bind().expect("bind 应成功");
        let started = tokio::time::Instant::now();
        let error = puncher
            .connect(
                SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1)),
                Duration::from_millis(300),
            )
            .await
            .expect_err("无对端应超时");
        let elapsed = started.elapsed();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(
            elapsed >= Duration::from_millis(250),
            "不应早于预算返回，实际耗时 {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(2500),
            "应受预算约束，实际耗时 {elapsed:?}"
        );
    }
}
