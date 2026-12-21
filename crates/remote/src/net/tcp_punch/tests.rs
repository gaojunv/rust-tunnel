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
