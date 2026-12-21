use super::hello::*;
use super::udp::*;
use super::*;
use crate::candidate::{self, CandidateKind, CandidateProto, LocalCandidate, V6_SOCKET};
use crate::nat::NatClass;
use crate::punch::{conn_id_from_token, peek_conn_id, PUNCH_BUDGET};
use crate::reliable::{self, DatagramRx, DatagramSender, ReliableStream, SEGMENT_HEADER_LEN};
use crate::transport::TransportPath;
use bytes::Bytes;
use rust_tunnel_remote_access::addr;
use rust_tunnel_remote_access::proto::punch_hole_response;
use rust_tunnel_remote_access::proto::rendezvous_message::Union;
use rust_tunnel_remote_access::proto::{
    decode_datagram, encode_datagram, Candidate as WireCandidate, FetchLocalAddr, PunchHole,
    PunchHoleResponse, RegisterPeer, RequestRelay, TestNatResponse,
};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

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
