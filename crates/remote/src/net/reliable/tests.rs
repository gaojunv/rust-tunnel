use super::*;
use crate::punch::PUNCH_BUDGET;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex as StdMutex;

/// 确定性 xorshift64（与 `tests/remote_access_server.rs` 的 `next_rand` 同款，保持一致）。
fn next_rand(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

/// 链路损伤参数（全部按百分比、确定性随机）。
#[derive(Clone, Copy, Default)]
struct Impairment {
    /// 丢包率（%）。
    loss_pct: u64,
    /// 乱序率（%，与下一条数据报互换）。
    reorder_pct: u64,
    /// 重复率（%）。
    dup_pct: u64,
    /// 每条数据报的延迟。
    delay: Option<Duration>,
}

/// 内存链路共享状态：把发送端的 `send_datagram` 接到接收端的 `rx` 上，并施加损伤。
struct Net {
    endpoints: StdMutex<HashMap<SocketAddr, mpsc::Sender<(SocketAddr, Bytes)>>>,
    log: StdMutex<Vec<(SocketAddr, SocketAddr, Vec<u8>)>>,
    cfg: StdMutex<Impairment>,
    held: StdMutex<Option<(SocketAddr, SocketAddr, Vec<u8>)>>,
    rng: StdMutex<u64>,
    blackhole: AtomicBool,
    blocked_target: StdMutex<Option<SocketAddr>>,
}

impl Net {
    fn new(seed: u64) -> Arc<Self> {
        Arc::new(Self {
            endpoints: StdMutex::new(HashMap::new()),
            log: StdMutex::new(Vec::new()),
            cfg: StdMutex::new(Impairment::default()),
            held: StdMutex::new(None),
            rng: StdMutex::new(seed | 1),
            blackhole: AtomicBool::new(false),
            blocked_target: StdMutex::new(None),
        })
    }

    fn register(&self, addr: SocketAddr) -> DatagramRx {
        let (tx, rx) = mpsc::channel(8192);
        self.endpoints.lock().unwrap().insert(addr, tx);
        rx
    }

    fn set_cfg(&self, cfg: Impairment) {
        *self.cfg.lock().unwrap() = cfg;
    }

    fn set_blackhole(&self, on: bool) {
        self.blackhole.store(on, Ordering::SeqCst);
    }

    fn block_target(&self, addr: SocketAddr) {
        *self.blocked_target.lock().unwrap() = Some(addr);
    }

    fn clear_log(&self) {
        self.log.lock().unwrap().clear();
    }

    /// 某个地址发出的全部数据报字节。
    fn sent_by(&self, from: SocketAddr) -> Vec<Vec<u8>> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|(f, _, _)| *f == from)
            .map(|(_, _, b)| b.clone())
            .collect()
    }

    /// 全部数据报字节（MTU 断言用）。
    fn all_datagrams(&self) -> Vec<Vec<u8>> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .map(|(_, _, b)| b.clone())
            .collect()
    }

    async fn forward(&self, from: SocketAddr, target: SocketAddr, buf: &[u8]) {
        self.log.lock().unwrap().push((from, target, buf.to_vec()));
        if self.blackhole.load(Ordering::SeqCst) {
            return;
        }
        if let Some(blocked) = *self.blocked_target.lock().unwrap() {
            if blocked == target {
                return;
            }
        }
        let cfg = *self.cfg.lock().unwrap();
        let r = {
            let mut g = self.rng.lock().unwrap();
            next_rand(&mut g)
        };
        if cfg.loss_pct > 0 && (r % 100) < cfg.loss_pct {
            return;
        }
        let dup = cfg.dup_pct > 0 && (r % 100) < cfg.dup_pct;
        let reorder = cfg.reorder_pct > 0 && (r % 100) < cfg.reorder_pct;

        // 相邻互换：先把上一条被压后的包投出去，再把当前这条压后。
        let held = self.held.lock().unwrap().take();
        if let Some((f, t, b)) = held {
            self.deliver(f, t, &b, cfg.delay).await;
        }
        if reorder {
            *self.held.lock().unwrap() = Some((from, target, buf.to_vec()));
            return;
        }
        self.deliver(from, target, buf, cfg.delay).await;
        if dup {
            self.deliver(from, target, buf, cfg.delay).await;
        }
    }

    async fn deliver(
        &self,
        from: SocketAddr,
        target: SocketAddr,
        buf: &[u8],
        delay: Option<Duration>,
    ) {
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
        let tx = self.endpoints.lock().unwrap().get(&target).cloned();
        if let Some(tx) = tx {
            // `try_send`：链路绝不阻塞发送方；容量足够时不会丢。
            let _ = tx.try_send((from, Bytes::copy_from_slice(buf)));
        }
    }

    /// 直接注入一个数据报（绕过损伤，模拟第三方/伪造报文）。
    fn inject(&self, from: SocketAddr, target: SocketAddr, bytes: Vec<u8>) {
        let tx = self.endpoints.lock().unwrap().get(&target).cloned();
        if let Some(tx) = tx {
            let _ = tx.try_send((from, Bytes::from(bytes)));
        }
    }
}

/// 一个端点：实现 [`DatagramSender`]，把自己的地址作为源。
struct Endpoint {
    net: Arc<Net>,
    local: SocketAddr,
}

#[async_trait]
impl DatagramSender for Endpoint {
    async fn send_datagram(&self, buf: &[u8], target: SocketAddr) -> std::io::Result<usize> {
        self.net.forward(self.local, target, buf).await;
        Ok(buf.len())
    }
}

/// 造一个端点（发送端 + 接收端 + 本地址）。
fn endpoint(net: &Arc<Net>, addr: &str) -> (Arc<dyn DatagramSender>, DatagramRx, SocketAddr) {
    let local: SocketAddr = addr.parse().unwrap();
    let rx = net.register(local);
    let sender: Arc<dyn DatagramSender> = Arc::new(Endpoint {
        net: Arc::clone(net),
        local,
    });
    (sender, rx, local)
}

/// 起一对已连通的端点（好链路），返回 (主动方应用侧, 被动方应用侧)。
async fn connected_pair(net: &Arc<Net>) -> (DuplexStream, DuplexStream) {
    let (link_a, rx_a, _addr_a) = endpoint(net, "10.0.0.1:1111");
    let (link_b, rx_b, addr_b) = endpoint(net, "10.0.0.2:2222");
    let conn_id = 0xABCD_1234_5678_9ABC;
    let a = connect(link_a, conn_id, rx_a, addr_b, PUNCH_BUDGET);
    let b = accept(link_b, conn_id, rx_b, PUNCH_BUDGET);
    let (ra, rb) = tokio::join!(a, b);
    (ra.unwrap().stream, rb.unwrap().stream)
}

/// 指标句柄必须跟随协议任务推进：写入数据后 `sent_segments` / `acked_segments` 增长。
///
/// 这是 A7（重传/乱序角标）的数据来源——若 `Conn` 忘了把 `ConnStats` 同步进
/// [`ReliableMetrics`]，控制器永远显示 0，看上去就像一条完美链路。
#[tokio::test(start_paused = true)]
async fn metrics_snapshot_tracks_progress() {
    let net = Net::new(21);
    let (link_a, rx_a, _addr_a) = endpoint(&net, "10.0.0.1:1111");
    let (link_b, rx_b, addr_b) = endpoint(&net, "10.0.0.2:2222");
    let conn_id = 7;
    let (ra, rb) = tokio::join!(
        connect(link_a, conn_id, rx_a, addr_b, PUNCH_BUDGET),
        accept(link_b, conn_id, rx_b, PUNCH_BUDGET)
    );
    let ra = ra.expect("主动方应建立成功");
    // 被动方那一半必须活着：drop 会让对端读到 EOF 并发 FIN。
    let _b = rb.expect("被动方应建立成功");
    let ReliableStream {
        mut stream,
        metrics,
    } = ra;
    assert_eq!(
        (
            metrics.snapshot().sent_segments,
            metrics.snapshot().acked_segments,
            metrics.snapshot().rto_timeouts,
        ),
        (0, 0, 0),
        "握手期还没有数据段"
    );
    let handshake = metrics.snapshot();
    assert_eq!(handshake.peer_addr, Some(addr_b), "建连后应锁定对端地址");
    stream.write_all(&pattern(4096)).await.unwrap();
    // 虚拟时钟前进：协议任务有机会把数据发出去、收 ACK 并同步计数。
    tokio::time::sleep(Duration::from_millis(500)).await;
    let snap = metrics.snapshot();
    assert!(
        snap.sent_segments > 0,
        "发送后应有数据段计数，实得 {snap:?}"
    );
    assert!(snap.acked_segments > 0, "对端应确认这些段，实得 {snap:?}");
    assert_eq!(snap.rto_timeouts, 0, "好链路上不应有 RTO");
}

/// 造一段确定性图案。
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect()
}

/// 断言链路里没有超过 MTU 预算的数据报。
fn assert_within_mtu(net: &Arc<Net>) {
    for d in net.all_datagrams() {
        assert!(
            d.len() <= SEGMENT_HEADER_LEN + MAX_PAYLOAD,
            "数据报 {} 字节超过 MTU 预算 {}",
            d.len(),
            SEGMENT_HEADER_LEN + MAX_PAYLOAD
        );
    }
}

// ───────────────────────── 段头与布局 ─────────────────────────

#[test]
fn segment_header_layout_is_frozen() {
    // 锁的不变量：段头**恰好 27 字节**，`conn_id` 在偏移 4、magic 在偏移 0，
    // 所有多字节字段**大端序**。demux 的快速路径只读前 12 字节就要路由，
    // 任何挪动字段的改动都会悄悄破坏它，故在此逐字节钉死。
    let hdr = SegmentHeader {
        conn_id: 0x0102_0304_0506_0708,
        seq: 0x1112_1314,
        ack: 0x2122_2324,
        ack_bits: 0x3132,
        flags: SegmentHeader::SYN | SegmentHeader::ACK,
        window: 0x4142,
        len: 0x0400,
    };
    let bytes = hdr.encode();
    assert_eq!(bytes.len(), SEGMENT_HEADER_LEN, "段头必须恰好 27 字节");
    assert_eq!(&bytes[0..4], b"RTP1", "magic 必须在偏移 0");
    assert_eq!(
        &bytes[4..12],
        &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08],
        "conn_id 必须在偏移 4、大端"
    );
    assert_eq!(&bytes[12..16], &[0x11, 0x12, 0x13, 0x14], "seq 大端");
    assert_eq!(&bytes[16..20], &[0x21, 0x22, 0x23, 0x24], "ack 大端");
    assert_eq!(&bytes[20..22], &[0x31, 0x32], "ack_bits 大端");
    assert_eq!(bytes[22], 0x03, "flags 在偏移 22");
    assert_eq!(&bytes[23..25], &[0x41, 0x42], "window 大端");
    assert_eq!(&bytes[25..27], &[0x04, 0x00], "len 大端");

    // 往返一致。
    assert_eq!(SegmentHeader::parse(&bytes), Some(hdr));
    // 常量自洽：MAGIC 就是 b"RTP1"，偏移 4 起 8 字节是 conn_id。
    assert_eq!(MAGIC, *b"RTP1");
}

#[test]
fn segment_header_parse_rejects_bad_input() {
    let good = SegmentHeader {
        conn_id: 1,
        seq: 1,
        ack: 0,
        ack_bits: 0,
        flags: SegmentHeader::ACK,
        window: 8,
        len: 4,
    }
    .encode();

    // 长度不足 27。
    for n in 0..SEGMENT_HEADER_LEN {
        assert_eq!(SegmentHeader::parse(&good[..n]), None, "长度 {n} 应被拒绝");
    }
    // magic 不符。
    let mut bad_magic = good;
    bad_magic[3] = b'X';
    assert_eq!(SegmentHeader::parse(&bad_magic), None);
    // len > MAX_PAYLOAD。
    let mut bad_len = good;
    bad_len[25..27].copy_from_slice(&(u16::try_from(MAX_PAYLOAD + 1).unwrap()).to_be_bytes());
    assert_eq!(SegmentHeader::parse(&bad_len), None);
    // 边界：len == MAX_PAYLOAD 合法。
    let mut max_len = good;
    max_len[25..27].copy_from_slice(&(u16::try_from(MAX_PAYLOAD).unwrap()).to_be_bytes());
    assert!(SegmentHeader::parse(&max_len).is_some());
}

#[test]
fn mtu_budget_is_respected() {
    // 反推：段头 + 满载荷必须塞进「不触发 IP 分片」的保守预算。
    // IPv6 最小 MTU 1500 − 40（IPv6 头）− 8（UDP 头）= 1452，再留余量。
    let ipv6_min_mtu = 1500usize;
    let ipv6_header = 40usize;
    let udp_header = 8usize;
    let budget = ipv6_min_mtu - ipv6_header - udp_header - 225; // 1452 - 225 = 1227
    assert!(budget == 1227, "预算常量自洽（27 + 1200）");

    // 满载荷段的真实长度必须 ≤ 预算。
    let full = encode_segment(0, 1, 0, 0, SegmentHeader::ACK, 64, &vec![0u8; MAX_PAYLOAD]);
    assert!(
        full.len() <= budget,
        "满载荷段 {} 字节超过 MTU 预算 {budget}，会触发 IP 分片",
        full.len()
    );
}

#[test]
fn seq_after_wraps_correctly() {
    assert!(seq_after(2, 1));
    assert!(!seq_after(1, 2));
    assert!(!seq_after(5, 5));
    // 回绕：0 在 u32::MAX 之后。
    assert!(seq_after(0, u32::MAX));
    assert!(!seq_after(u32::MAX, 0));
}

// ───────────────────────── 可靠层（Conn 单元） ─────────────────────────

fn bare_conn(net: &Arc<Net>, conn_id: u64) -> Conn {
    let (link, _rx, _addr) = endpoint(net, "10.0.0.1:1000");
    Conn::new(link, conn_id, "10.0.0.2:2000".parse().unwrap())
}

/// 造一个对端段（默认窗口 64、ACK 标志）。
fn peer_seg(conn_id: u64, seq: u32, ack: u32, len: u16) -> SegmentHeader {
    SegmentHeader {
        conn_id,
        seq,
        ack,
        ack_bits: 0,
        flags: SegmentHeader::ACK,
        window: 64,
        len,
    }
}

#[tokio::test(start_paused = true)]
async fn rto_backs_off_exponentially() {
    let net = Net::new(1);
    let mut conn = bare_conn(&net, 42);
    let base = Instant::now();
    conn.push_app_data(&[7u8; 100]);
    conn.pump(base);
    assert_eq!(conn.unacked.len(), 1, "应发出一段");

    let mut times = Vec::new();
    for _ in 0..5 {
        let d = conn.rto_deadline.expect("应有 RTO 定时器");
        let before = conn.outgoing.len();
        conn.on_timeout(d);
        if conn.outgoing.len() > before {
            times.push(u64::try_from(d.saturating_duration_since(base).as_millis()).unwrap());
        }
    }
    // 间隔：200、400、800、800、800（上限 800ms）→ 累计 200、600、1400、2200、3000。
    assert_eq!(
        times,
        vec![200, 600, 1400, 2200, 3000],
        "RTO 应指数退避并封顶 800ms（旧 2s 上限在实时流上会造成秒级停顿）"
    );
}

#[tokio::test(start_paused = true)]
async fn fast_retransmit_precedes_rto() {
    let net = Net::new(2);
    let mut conn = bare_conn(&net, 7);
    let base = Instant::now();
    conn.push_app_data(&[1u8; 100]);
    conn.pump(base);
    assert_eq!(conn.unacked.len(), 1);
    let before = conn.outgoing.len();

    // 三个重复 ACK（ack == send_base），都发生在 RTO 到期之前。
    for _ in 0..3 {
        conn.on_segment(peer_seg(7, 0, 1, 0), &[], base + Duration::from_millis(10));
    }
    assert_eq!(
        conn.stats.fast_retransmits, 1,
        "3 个重复 ACK 应触发快速重传"
    );
    assert_eq!(conn.stats.rto_timeouts, 0, "快速重传必须早于 RTO");
    assert!(conn.outgoing.len() > before, "应重发了一段");
}

#[tokio::test(start_paused = true)]
async fn rto_retransmit_reaches_peer_and_clears() {
    // 一段数据被丢一次：重传后应被确认、unacked 清空、且不再超时。
    let net = Net::new(3);
    let mut conn = bare_conn(&net, 11);
    let base = Instant::now();
    conn.push_app_data(&[5u8; 50]);
    conn.pump(base);
    let d = conn.rto_deadline.unwrap();
    conn.on_timeout(d);
    assert_eq!(conn.stats.rto_timeouts, 1);
    // 对端确认 seq 2（即 ack 了 seq 1）。
    conn.on_segment(peer_seg(11, 0, 2, 0), &[], d + Duration::from_millis(5));
    assert!(conn.unacked.is_empty(), "确认后应清空未确认队列");
    assert_eq!(conn.rto_deadline, None, "无未确认段则无 RTO 定时器");
}

#[tokio::test(start_paused = true)]
async fn blackhole_after_retransmit_limit_becomes_fatal() {
    let net = Net::new(4);
    let mut conn = bare_conn(&net, 13);
    let base = Instant::now();
    conn.push_app_data(&[9u8; 30]);
    conn.pump(base);
    // 一直超时直到致命（有界，不无限重传）。
    let mut guard = 0;
    while !conn.fatal && guard < 100 {
        let d = conn.rto_deadline.expect("应有 RTO");
        conn.on_timeout(d);
        guard += 1;
    }
    assert!(conn.fatal, "超过重传上限应判链路死亡");
    assert!(
        guard <= MAX_RETRANSMITS + 2,
        "应在有界次数内退出，实为 {guard}"
    );
}

#[tokio::test(start_paused = true)]
async fn out_of_window_segments_are_dropped_and_counted() {
    let net = Net::new(5);
    let mut conn = bare_conn(&net, 9);
    let now = Instant::now();

    // 远超窗口的段：丢弃并计数。
    let far = 1 + u32::try_from(MAX_RECV_WINDOW).unwrap() + 5;
    conn.on_segment(peer_seg(9, far, 0, 4), &[1, 2, 3, 4], now);
    assert_eq!(conn.stats.out_of_window_drops, 1);
    assert!(conn.recv_ooo.is_empty());

    // 灌入超过整窗上限的窗口内乱序段：乱序缓冲必须有硬上界（掉出窗口的部分计入丢弃）。
    for i in 0..u32::try_from(MAX_RECV_WINDOW + 200).unwrap() {
        let seq = 2 + i;
        conn.on_segment(peer_seg(9, seq, 0, 1), &[9], now);
    }
    assert_eq!(
        conn.recv_ooo.len(),
        MAX_RECV_WINDOW - 1,
        "乱序缓冲硬上界应为 {MAX_RECV_WINDOW} 段（seq 1 未注入，窗口内只放得下 {} 个乱序段）",
        MAX_RECV_WINDOW - 1
    );
    assert!(
        conn.recv_deliver.len() + conn.recv_ooo.len() <= MAX_RECV_WINDOW,
        "待交付 + 乱序缓冲合计不得超过窗口上限"
    );
    assert!(
        conn.stats.out_of_window_drops > 1,
        "超出窗口的段应被计数丢弃"
    );
}

#[tokio::test(start_paused = true)]
async fn receive_window_shrinks_to_zero_when_app_stalls() {
    // 应用不消费时，接收窗口必须收缩到 0（发送方据此停发）——这是内存上界的来源。
    let net = Net::new(6);
    let mut conn = bare_conn(&net, 21);
    let now = Instant::now();
    for i in 1..=u32::try_from(MAX_RECV_WINDOW).unwrap() {
        conn.on_segment(peer_seg(21, i, 0, 1), &[1], now);
    }
    assert_eq!(conn.window(), 0, "缓冲满后窗口应为 0");
    // 应用读走一段 → 窗口重新打开。
    conn.consume_delivered(1);
    assert!(conn.window() > 0, "应用消费后窗口应恢复");
}

/// 接收窗口上限抬到 1024 段（≈1.23 MB）：握手/常规 ACK 里通告的就是这个值。
///
/// 锁的是「窗口不再是 200/400 ms RTT 下 ~12.3/~6.1 Mbps 的天花板」这一改动本身——把常量
/// 改回 256 会让这条断言失败。
#[tokio::test(start_paused = true)]
async fn advertised_receive_window_is_1024_segments() {
    assert_eq!(MAX_RECV_WINDOW, 1024);
    let net = Net::new(22);
    let conn = bare_conn(&net, 23);
    assert_eq!(conn.window(), 1024, "空闲连接的窗口应通告满额 1024 段");
    assert_eq!(recv_window_max(), 1024, "握手段通告的窗口同样应是 1024");
    assert!(recv_window_max() >= 1024, "u16 窗口字段足以表达 1024 段");
}

/// 对端窗口允许时，在途段数可远超旧 256 段窗口——接收窗口常量不参与发送侧的额外截断。
///
/// 发送侧只看 `min(cwnd, peer_window_bytes)`；把两者都放到 1024 段后灌满数据，未确认队列
/// 应超过 256 段。这证明簇射能力确实随窗口抬升，而不是仅在段头里写了个更大的数字。
#[tokio::test(start_paused = true)]
async fn sender_may_have_more_than_256_segments_in_flight() {
    let net = Net::new(24);
    let mut conn = bare_conn(&net, 25);
    // 直接摆上「窗口与拥塞窗口都是 1024 段」的条件（`pump` 的判定只读这两个字段）。
    conn.peer_window = recv_window_max();
    conn.cwnd = MAX_RECV_WINDOW * MAX_PAYLOAD;
    conn.push_app_data(&vec![0x5Au8; MAX_RECV_WINDOW * MAX_PAYLOAD]);
    let t0 = Instant::now();
    conn.pump(t0);
    assert_eq!(
        conn.unacked.len(),
        MAX_BURST_SEGMENTS,
        "无 SRTT 时单次 pump 受突发上限约束（16 段），不得一次把整窗灌进链路"
    );
    // 每 1 ms 放行一批（BURST_STEP），窗口允许时在途可以远超旧 256 段窗口。
    for step in 1..=80u32 {
        conn.pump(t0 + Duration::from_millis(u64::from(step)));
    }
    assert!(
        conn.unacked.len() > 256,
        "对端窗口允许时应能发出超过旧上限 256 段在途，实为 {}",
        conn.unacked.len()
    );
    assert_eq!(
        conn.unacked.len(),
        MAX_RECV_WINDOW,
        "仍在途段数应以接收窗口上限 1024 段封顶"
    );
    assert!(conn.send_buf.is_empty(), "整窗数据都应已发出");
}

// ───────────────────────── 端到端（内存链路） ─────────────────────────

#[tokio::test(start_paused = true)]
async fn end_to_end_punch_connects_both_sides_and_moves_data() {
    let net = Net::new(10);
    let (mut a, mut b) = connected_pair(&net).await;
    // 双向数据。
    a.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    b.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ping");
    b.write_all(b"pong").await.unwrap();
    a.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"pong");
}

#[tokio::test(start_paused = true)]
async fn connect_times_out_when_syn_ack_never_returns() {
    let net = Net::new(11);
    let (link_a, rx_a, addr_a) = endpoint(&net, "10.0.0.1:1111");
    let (link_b, rx_b, addr_b) = endpoint(&net, "10.0.0.2:2222");
    // 阻断 B→A：被动方能收到 SYN，但回不去（单向打洞）。
    net.block_target(addr_a);
    let conn_id = 1;
    let a = connect(link_a, conn_id, rx_a, addr_b, PUNCH_BUDGET);
    let b = accept(link_b, conn_id, rx_b, PUNCH_BUDGET);
    let (ra, rb) = tokio::join!(a, b);
    assert!(
        ra.is_err(),
        "只在收到匹配的 SYN|ACK 时才提交；单向可达必须超时"
    );
    assert!(
        rb.is_ok(),
        "被动方收到 SYN 即成功（它只等 SYN，不回等 ACK）"
    );
}

/// 多候选并行握手：同时向多个目标发裸 SYN，任一目标回 SYN|ACK 即成功并锁存该来源。
#[tokio::test(start_paused = true)]
async fn connect_multi_succeeds_from_any_target() {
    let net = Net::new(37);
    let (link_a, rx_a, _addr_a) = endpoint(&net, "10.0.0.1:1111");
    let (link_b, rx_b, addr_b) = endpoint(&net, "10.0.0.2:2222");
    // 第一个候选没人监听（模拟预测端口/已过期映射），第二个才是真目标。
    let dead: SocketAddr = "10.0.0.9:9999".parse().unwrap();
    let targets = [dead, addr_b];
    let a = connect_multi(link_a, 7, rx_a, &targets, PUNCH_BUDGET, DUPLEX_CAPACITY);
    let b = accept(link_b, 7, rx_b, PUNCH_BUDGET);
    let (ra, rb) = tokio::join!(a, b);
    let ra = ra.expect("任一候选命中即应建立成功");
    let _b = rb.expect("被动方应建立成功");
    assert_eq!(
        ra.metrics.snapshot().peer_addr,
        Some(addr_b),
        "必须锁存真正回 SYN|ACK 的候选地址，而不是盲信第一个目标"
    );

    // 空候选直接失败，不空转预算。
    let (_tx, rx) = mpsc::channel(1);
    let empty = connect_multi(
        Arc::new(DatagramSenderStub),
        1,
        rx,
        &[],
        PUNCH_BUDGET,
        DUPLEX_CAPACITY,
    )
    .await;
    assert!(empty.is_err(), "无候选目标应立即报错");
}

/// 只记发送、不投递的发送端（空候选测试用）。
struct DatagramSenderStub;

#[async_trait]
impl DatagramSender for DatagramSenderStub {
    async fn send_datagram(&self, _buf: &[u8], _target: SocketAddr) -> std::io::Result<usize> {
        Ok(0)
    }
}

/// 被动方那条 `SYN|ACK` 丢一次**不能**让握手失败：它不在 `unacked` 里、`arm_rto` 对空队列
/// 返回 `None`，所以**没有任何定时重传**——唯一的补救是「对端重发裸 `SYN` 时补发一次」。
///
/// 丢包链路上单丢一条 `SYN|ACK` 的概率并不低，而它一旦成为单点故障就等于按丢包率线性拉低
/// 打洞成功率（打洞失败会回落中继，功能不受损，但打洞的收益全被吃掉）。
#[tokio::test(start_paused = true)]
async fn duplicate_syn_recovers_a_dropped_syn_ack() {
    let net = Net::new(19);
    let (link_a, rx_a, addr_a) = endpoint(&net, "10.0.0.1:1111");
    let (link_b, rx_b, addr_b) = endpoint(&net, "10.0.0.2:2222");
    // 挡住 B→A 的一切：被动方的 `SYN|ACK` 发得出去但到不了（等价于链路丢它）。
    net.block_target(addr_a);
    let conn_id = 5;

    let a = connect(link_a, conn_id, rx_a, addr_b, PUNCH_BUDGET);
    let b = accept(link_b, conn_id, rx_b, PUNCH_BUDGET);
    // 两个 `PROBE_INTERVAL` 之后放行：此时被动方已发过 `SYN|ACK`（被丢），主动方也已重发过
    // 至少一次裸 `SYN`，因此**补救只能来自「收到裸 SYN 时补发」**这条路。
    let unblock = async {
        tokio::time::sleep(PROBE_INTERVAL * 2).await;
        *net.blocked_target.lock().unwrap() = None;
    };
    let (ra, rb, ()) = tokio::join!(a, b, unblock);
    assert!(rb.is_ok(), "被动方收到 SYN 即成功");
    assert!(
        ra.is_ok(),
        "丢掉一条 SYN|ACK 后仍应在预算内建立（靠对端重发的裸 SYN 触发补发），实得 {ra:?}"
    );
}

/// 补发只由**裸 `SYN`** 触发；收到 `SYN|ACK` 不触发。
///
/// 这条锁的是**回环**：ISN 恒为 0 ⇒ 两端的 `SYN|ACK` 形状完全对称、无法区分谁是谁的。若
/// `SYN|ACK` 也触发补发，两端会互相触发，形成每 RTT 一包的无限 `SYN|ACK` 回声。
#[tokio::test(start_paused = true)]
async fn syn_ack_does_not_trigger_a_resend() {
    let net = Net::new(20);
    let mut conn = bare_conn(&net, 0x00AB_CDEF);
    let now = Instant::now();

    // 裸 SYN（主动方重发：`connect` 里 `encode_segment(..., SYN, ...)` 只带 SYN 标志）。
    let mut bare_syn = peer_seg(0x00AB_CDEF, 0, 0, 0);
    bare_syn.flags = SegmentHeader::SYN;
    let before = conn.outgoing.len();
    conn.on_segment(bare_syn, &[], now);
    assert_eq!(
        conn.outgoing.len(),
        before + 1,
        "裸 SYN 应触发一次 SYN|ACK 补发"
    );
    let resend = SegmentHeader::parse(&conn.outgoing[before]).expect("补发的必须是合法段");
    assert_eq!(resend.conn_id, 0x00AB_CDEF, "补发的 conn_id 必须一致");
    assert!(resend.has(SegmentHeader::SYN) && resend.has(SegmentHeader::ACK));
    assert_eq!(
        (resend.seq, resend.ack),
        (0, 1),
        "补发的仍是握手段（seq 0 / ack 1）"
    );

    // 对称的 `SYN|ACK`（对端也在握手）**不得**触发补发——否则两端无限回声。
    let before = conn.outgoing.len();
    let mut syn_ack = peer_seg(0x00AB_CDEF, 0, 1, 0);
    syn_ack.flags = SegmentHeader::SYN | SegmentHeader::ACK;
    conn.on_segment(syn_ack, &[], now);
    assert_eq!(
        conn.outgoing.len(),
        before,
        "收到 SYN|ACK 不得补发（否则会与对端互相触发）"
    );
}

#[tokio::test(start_paused = true)]
async fn connect_times_out_in_blackhole() {
    let net = Net::new(12);
    net.set_blackhole(true);
    let (link_a, rx_a, _) = endpoint(&net, "10.0.0.1:1111");
    let addr_b: SocketAddr = "10.0.0.2:2222".parse().unwrap();
    let r = connect(link_a, 2, rx_a, addr_b, PUNCH_BUDGET).await;
    assert!(r.is_err(), "黑洞下 connect 必须在预算内报错");
}

#[tokio::test(start_paused = true)]
async fn accept_times_out_without_syn() {
    let net = Net::new(13);
    let (link_b, rx_b, _) = endpoint(&net, "10.0.0.2:2222");
    let r = accept(link_b, 3, rx_b, PUNCH_BUDGET).await;
    assert!(r.is_err(), "无 SYN 时 accept 必须在预算内报错");
}

#[tokio::test(start_paused = true)]
async fn accept_ignores_unmatched_conn_id_and_never_replies() {
    let net = Net::new(14);
    let (link_b, rx_b, addr_b) = endpoint(&net, "10.0.0.2:2222");
    net.clear_log();
    // 注入一个 conn_id 不符的 SYN（来自某个第三方地址）。
    let intruder: SocketAddr = "203.0.113.5:3333".parse().unwrap();
    let bad = encode_segment(0xDEAD_BEEF, 0, 0, 0, SegmentHeader::SYN, 64, &[]);
    net.inject(intruder, addr_b, bad);

    // 在短窗口内跑 accept：既没有匹配的 SYN，也**不得**回复任何数据报。
    let r = tokio::time::timeout(
        Duration::from_millis(500),
        accept(link_b, 5, rx_b, PUNCH_BUDGET),
    )
    .await;
    assert!(r.is_err(), "无匹配 SYN 应超时");
    assert!(net.sent_by(addr_b).is_empty(), "未匹配的数据报绝不回复");
}

#[tokio::test(start_paused = true)]
async fn two_mib_survives_five_percent_loss() {
    let net = Net::new(0x5EED_0001);
    net.set_cfg(Impairment {
        loss_pct: 5,
        ..Impairment::default()
    });
    let (a, b) = connected_pair(&net).await;
    let payload = pattern(2 * 1024 * 1024);
    let expect = payload.clone();
    let writer = tokio::spawn(async move {
        let mut a = a;
        a.write_all(&payload).await.unwrap();
        a.shutdown().await.unwrap();
    });
    let mut got = Vec::new();
    let mut b = b;
    tokio::time::timeout(Duration::from_secs(600), b.read_to_end(&mut got))
        .await
        .expect("2 MiB 应在预算内传完")
        .unwrap();
    writer.await.unwrap();
    assert_eq!(got, expect, "5% 丢包下必须逐字节相同");
    assert_within_mtu(&net);
}

#[tokio::test(start_paused = true)]
async fn data_survives_reorder_and_duplication() {
    let net = Net::new(0x5EED_0002);
    net.set_cfg(Impairment {
        reorder_pct: 20,
        dup_pct: 15,
        ..Impairment::default()
    });
    let (a, b) = connected_pair(&net).await;
    let payload = pattern(512 * 1024);
    let expect = payload.clone();
    let writer = tokio::spawn(async move {
        let mut a = a;
        a.write_all(&payload).await.unwrap();
        a.shutdown().await.unwrap();
    });
    let mut got = Vec::new();
    let mut b = b;
    tokio::time::timeout(Duration::from_secs(600), b.read_to_end(&mut got))
        .await
        .expect("乱序+重复下应在预算内传完")
        .unwrap();
    writer.await.unwrap();
    assert_eq!(got, expect, "乱序+重复注入下必须逐字节相同（去重正确）");
}

#[tokio::test(start_paused = true)]
async fn fin_yields_eof_on_read() {
    let net = Net::new(15);
    let (mut a, mut b) = connected_pair(&net).await;
    a.write_all(b"hello-fin").await.unwrap();
    a.shutdown().await.unwrap();
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), b.read_to_end(&mut buf))
        .await
        .expect("FIN 后读端应到达 EOF")
        .unwrap();
    assert_eq!(&buf, b"hello-fin");
}

#[tokio::test(start_paused = true)]
async fn rst_closes_stream() {
    let net = Net::new(16);
    let (mut a, mut b) = connected_pair(&net).await;
    let a_addr: SocketAddr = "10.0.0.1:1111".parse().unwrap();
    let b_addr: SocketAddr = "10.0.0.2:2222".parse().unwrap();
    let conn_id = 0xABCD_1234_5678_9ABC;
    let rst = encode_segment(conn_id, 1, 0, 0, SegmentHeader::RST, 0, &[]);
    net.inject(a_addr, b_addr, rst);

    // 先读：RST 处理后读端 EOF（`DuplexStream` 的对端被丢弃）。
    let mut buf = [0u8; 8];
    let n = tokio::time::timeout(Duration::from_secs(30), b.read(&mut buf))
        .await
        .expect("RST 后读端应结束")
        .unwrap();
    assert_eq!(n, 0, "RST 后读端应为 EOF");
    // 再写：写端报错。
    let werr = tokio::time::timeout(Duration::from_secs(30), b.write_all(b"x"))
        .await
        .expect("写不应挂起");
    assert!(werr.is_err(), "RST 后写端应报错");
    let _ = &mut a;
}

#[tokio::test(start_paused = true)]
async fn blackhole_gives_up_within_budget() {
    let net = Net::new(17);
    let (mut a, _b) = connected_pair(&net).await;
    net.set_blackhole(true);
    // 写点数据后读：链路死亡应**有界**结束（EOF），不无限重传。
    a.write_all(b"stuck").await.unwrap();
    let mut buf = [0u8; 8];
    let n = tokio::time::timeout(Duration::from_secs(120), a.read(&mut buf))
        .await
        .expect("黑洞下应有界退出，而非无限重传")
        .unwrap();
    assert_eq!(n, 0, "链路死亡后读端应 EOF");
}

#[tokio::test(start_paused = true)]
async fn backpressure_bounds_sender_writes() {
    let net = Net::new(18);
    // `_b` 从不读：接收窗口收缩到 0，发送方必须有界阻塞。
    let (mut a, _b) = connected_pair(&net).await;
    let chunk = vec![0xAAu8; MAX_PAYLOAD];
    let mut written = 0usize;
    for _ in 0..4096 {
        match tokio::time::timeout(Duration::from_millis(200), a.write_all(&chunk)).await {
            Ok(Ok(())) => written += chunk.len(),
            _ => break,
        }
    }
    assert!(written > 0, "应先能写进去一些");
    assert!(
        written < 2 * 1024 * 1024,
        "接收方不读时发送方必须有界阻塞（上界 ≈ 接收窗口 1024 段 ≈1.23 MB + 桥接/发送缓冲余量），实写 {written} 字节"
    );
}

// ───────────────────────── 尾部丢包探测（TLP） ─────────────────────────

/// 尾部丢包：一帧的**最后一个**段丢失，后面没有段能产生重复 ACK，快速重传不可能触发。
///
/// 断言：`max(1.5 × SRTT, 15ms)`（这里是 1.5 × 40ms = 60ms）之后重传**最后一个**段，
/// 而不是等满 RTO。这条锁的正是 P1-2 的修复本身。
#[tokio::test(start_paused = true)]
async fn tail_loss_probe_retransmits_last_segment_before_rto() {
    let net = Net::new(31);
    let conn_id = 0x7A11_0BEE;
    let mut conn = bare_conn(&net, conn_id);
    // 40ms 的 RTT 样本 → SRTT=40ms、RTTVAR=20ms。
    // 自适应 RTO 地板 = clamp(2×40, 30, 200) = 80ms → RTO = clamp(40+4×20, 80, 2000) = 120ms
    // （旧版固定地板 200ms 会把它卡在 200ms）；TLP 间隔 = 1.5 × 40ms = 60ms。
    conn.update_rtt(Duration::from_millis(40));
    let t0 = Instant::now();
    conn.push_app_data(&vec![7u8; 3 * MAX_PAYLOAD]);
    // 段级 pacing：gap = SRTT / cwnd 段数 = 40ms / 10 = 4ms，三段分别在 t0、t0+4ms、t0+8ms 发出
    //（旧版一次 pump 全塞进链路的突发行为已被 pacing 取代）。
    let gap = Duration::from_millis(4);
    conn.step(t0);
    conn.step(t0 + gap);
    conn.step(t0 + 2 * gap);
    assert_eq!(
        conn.unacked.len(),
        3,
        "三段的帧应在三个 pacing 节拍内全部发出"
    );
    assert_eq!(
        conn.rto,
        Duration::from_millis(120),
        "RTO 应按自适应地板（80ms）算出 120ms，而不是被 200ms 卡死"
    );
    assert!(conn.rto < RTO_MIN, "低 RTT 链路的 RTO 应小于旧下限");
    conn.outgoing.clear();

    // 前两段到达、**最后一段丢失**：对端只 ACK 到 seq 3，之后再没有任何 ACK 能到达。
    // 采样值刻意取 40ms（与已有 SRTT 相同），让 SRTT / TLP 间隔可精确断言。
    let t_ack = t0 + Duration::from_millis(40);
    conn.on_segment(peer_seg(conn_id, 0, 3, 0), &[], t_ack);
    assert_eq!(conn.unacked.len(), 1, "只剩尾部那一段");
    assert_eq!(conn.stats.fast_retransmits, 0, "尾部丢包产生不了重复 ACK");
    conn.step(t_ack);

    let tlp = conn.tlp_deadline.expect("尾部探测应被 arm");
    let rto = conn.rto_deadline.expect("RTO 仍在");
    assert!(tlp < rto, "TLP 必须早于 RTO（tlp={tlp:?} rto={rto:?}）");
    assert_eq!(
        tlp.saturating_duration_since(t_ack),
        Duration::from_millis(60),
        "间隔应为 1.5 × SRTT"
    );

    // 到点：重传最后一段，且**不是** RTO。
    conn.on_timeout(tlp);
    assert_eq!(conn.stats.tlp_probes, 1, "应记一次尾部探测");
    assert_eq!(conn.stats.rto_timeouts, 0, "尾部丢包不该等 200ms RTO");
    assert_eq!(conn.outgoing.len(), 1, "一次探测只发一个段");
    let hdr = SegmentHeader::parse(&conn.outgoing[0]).expect("必须是合法段");
    assert_eq!(hdr.seq, 3, "重传的必须是最后一个段");
    assert_eq!(
        hdr.len,
        u16::try_from(MAX_PAYLOAD).unwrap(),
        "载荷应原样重发"
    );
    assert_eq!(
        hdr.ack, 1,
        "搭车确认通告的是本端已按序收到的对端序号（recv_next），不是自己的 send_base"
    );

    // 同一个 `send_base` 上**只探一次**：之后交给 RTO，不能每 1.5 RTT 打一个包。
    conn.outgoing.clear();
    conn.on_timeout(tlp + Duration::from_millis(1));
    assert_eq!(conn.stats.tlp_probes, 1, "同一 base 不得重复探测");
    assert!(conn.outgoing.is_empty(), "不应再发出任何段");
    assert_eq!(conn.stats.rto_timeouts, 0, "此时也还没到 RTO");
}

/// ACK 及时到达：尾部探测必须被取消，不能事后补发一个多余的重传。
#[tokio::test(start_paused = true)]
async fn timely_ack_cancels_tail_loss_probe() {
    let net = Net::new(32);
    let conn_id = 0x7A11_0BF0;
    let mut conn = bare_conn(&net, conn_id);
    conn.update_rtt(Duration::from_millis(40));
    let t0 = Instant::now();
    conn.push_app_data(&vec![3u8; MAX_PAYLOAD]);
    conn.step(t0);
    assert!(conn.tlp_deadline.is_some(), "发完数据应 arm 尾部探测");
    conn.outgoing.clear();

    // 一个 RTT 内（10ms）确认到达：队列清空，探测取消。
    conn.on_segment(
        peer_seg(conn_id, 0, 2, 0),
        &[],
        t0 + Duration::from_millis(10),
    );
    conn.step(t0 + Duration::from_millis(10));
    assert!(conn.unacked.is_empty());
    assert_eq!(conn.tlp_deadline, None, "确认前进必须取消 TLP");
    assert_eq!(conn.stats.tlp_probes, 0);

    // 即便时间越过原本的探测点，也不会有任何补发（没有计时器再被 arm）。
    conn.on_timeout(t0 + Duration::from_secs(1));
    assert_eq!(conn.stats.tlp_probes, 0, "健康链路不得触发尾部探测");
    assert!(conn.outgoing.is_empty(), "健康链路不得有多余重传");
}

/// RTO 与 TLP 同时到期时只能发**一次**，且 `MAX_RETRANSMITS` 的语义不变
/// （TLP 不计入 `consecutive_timeouts`、不动 `cwnd`/`rto`）。
#[tokio::test(start_paused = true)]
async fn rto_suppresses_tail_probe_and_sends_segment_once() {
    let net = Net::new(33);
    let conn_id = 0x7A11_0BF2;
    let mut conn = bare_conn(&net, conn_id);
    // 无 RTT 样本：TLP 间隔 = RTO_MIN/2 = 100ms，RTO = 200ms。
    let t0 = Instant::now();
    conn.push_app_data(&[4u8; 100]);
    conn.step(t0);
    assert_eq!(conn.unacked.len(), 1);
    assert_eq!(
        conn.tlp_deadline.map(|d| d.saturating_duration_since(t0)),
        Some(Duration::from_millis(100)),
        "无 SRTT 时取 RTO_MIN / 2"
    );
    conn.outgoing.clear();

    // 直接推进到 RTO 到期（此时 TLP 也早已到期）：RTO 优先，只发一次。
    conn.on_timeout(t0 + Duration::from_millis(200));
    assert_eq!(conn.stats.rto_timeouts, 1);
    assert_eq!(conn.stats.tlp_probes, 0, "RTO 到期时 TLP 必须让路");
    assert_eq!(
        conn.outgoing.len(),
        1,
        "同一段只能发一遍（不能 TLP + RTO 各发一次）"
    );
    assert_eq!(conn.tlp_deadline, None, "RTO 接管后 TLP 必须清掉");
    assert_eq!(conn.consecutive_timeouts, 1, "TLP 不得计入重传上限");

    // 之后也不再 arm：交给 RTO 的退避链，`MAX_RETRANSMITS` 的有界退出不被拖慢成无限探测。
    conn.step(t0 + Duration::from_millis(200));
    assert_eq!(conn.tlp_deadline, None, "RTO 已接管当前 base，不得重新 arm");
}

/// 只丢**一次**指定 `seq` 的载荷段：模拟「一帧的最后一个段丢失」。
struct DropPayloadSeqOnce {
    /// 真正的链路。
    inner: Arc<dyn DatagramSender>,
    /// 要丢弃的段序号（仅丢弃第一次）。
    seq: u32,
    /// 是否已经丢过。
    dropped: AtomicBool,
}

#[async_trait]
impl DatagramSender for DropPayloadSeqOnce {
    async fn send_datagram(&self, buf: &[u8], target: SocketAddr) -> std::io::Result<usize> {
        if let Some(hdr) = SegmentHeader::parse(buf) {
            if hdr.seq == self.seq && hdr.len > 0 && !self.dropped.swap(true, Ordering::SeqCst)
            {
                // 静默丢弃（UDP 语义），但谎报已发送——发送方必须靠自己的计时器发现。
                return Ok(buf.len());
            }
        }
        self.inner.send_datagram(buf, target).await
    }
}

/// 端到端：`run_conn` 的定时唤醒必须能驱动 TLP（只调 `on_timeout` 的单测覆盖不到
/// `next_deadline` 忘加 `tlp_deadline` 这种缺陷——那会让探测永远等不到唤醒）。
#[tokio::test(start_paused = true)]
async fn tail_loss_probe_is_driven_by_run_conn_timer() {
    let net = Net::new(34);
    let (link_a, rx_a, _addr_a) = endpoint(&net, "10.0.0.1:1111");
    let (link_b, rx_b, addr_b) = endpoint(&net, "10.0.0.2:2222");
    // 数据段 seq 1..=3（SYN 占 seq 0），丢最后一个。
    let link_a: Arc<dyn DatagramSender> = Arc::new(DropPayloadSeqOnce {
        inner: link_a,
        seq: 3,
        dropped: AtomicBool::new(false),
    });
    let conn_id = 0x7A11_0BF4;
    let (ra, rb) = tokio::join!(
        connect(link_a, conn_id, rx_a, addr_b, PUNCH_BUDGET),
        accept(link_b, conn_id, rx_b, PUNCH_BUDGET)
    );
    let ReliableStream {
        stream: mut a,
        metrics,
    } = ra.expect("主动方应建立成功");
    let mut b = rb.expect("被动方应建立成功").stream;

    let payload = pattern(3 * MAX_PAYLOAD);
    let expect = payload.clone();
    let started = Instant::now();
    let writer = tokio::spawn(async move {
        a.write_all(&payload).await.unwrap();
        a.shutdown().await.unwrap();
    });
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(60), b.read_to_end(&mut got))
        .await
        .expect("尾部丢包应被 TLP 快速恢复")
        .unwrap();
    let elapsed = started.elapsed();
    writer.await.unwrap();

    assert_eq!(got, expect, "TLP 重传后数据必须逐字节相同");
    let snap = metrics.snapshot();
    assert_eq!(
        snap.fast_retransmits, 0,
        "尾部段后面没有段可用乱序反证空洞，不可能走 3-dup-ack 快速重传"
    );
    assert_eq!(
        snap.rto_timeouts, 0,
        "尾部丢包必须由 TLP 恢复，而不是等 RTO"
    );
    assert!(
        elapsed < RTO_MIN,
        "应在 RTO（{RTO_MIN:?}）之前恢复，实际 {elapsed:?}"
    );
}

// ───────────── 即时 ACK / 自适应 RTO / SACK 空洞 / 段级 pacing ─────────────

/// 延迟确认上界：单个按序段最多等 `DELAYED_ACK`（5 ms，且必须 ≤ 10 ms）就 ACK；
/// 第 2 个按序段、乱序段、重复段都立即 ACK（不 arm 延迟定时器）。
///
/// 旧值 50 ms 对实时视频流太保守——帧尾孤立段会让对端多等一个 50 ms 才看到确认。
#[tokio::test(start_paused = true)]
async fn delayed_ack_bounded_by_five_ms_or_two_segments() {
    let net = Net::new(45);
    let conn_id = 0x0ACC_0001;
    let mut conn = bare_conn(&net, conn_id);
    let t0 = Instant::now();

    // ① 单个按序段：arm 延迟确认，上界 ≤ 10 ms；此刻还没发 ACK。
    conn.on_segment(peer_seg(conn_id, 1, 0, 1), &[1], t0);
    assert!(conn.outgoing.is_empty(), "单段按序到达不应立刻回 ACK");
    let deadline = conn.ack_deadline.expect("应 arm 延迟确认定时器");
    assert_eq!(
        deadline.saturating_duration_since(t0),
        DELAYED_ACK,
        "延迟确认时长应为常量 DELAYED_ACK"
    );
    assert!(
        deadline.saturating_duration_since(t0) <= Duration::from_millis(10),
        "延迟确认上界必须 ≤ 10 ms"
    );
    assert_eq!(
        conn.next_deadline(),
        Some(deadline),
        "run_conn 必须能按延迟确认定时器醒来"
    );
    // 到点由定时器冲刷出一条纯 ACK（ack = recv_next = 2）。
    conn.on_timeout(deadline);
    assert_eq!(conn.outgoing.len(), 1, "延迟确认到期应发出一条 ACK");
    let ack = SegmentHeader::parse(&conn.outgoing[0]).expect("必须是合法段");
    assert!(ack.has(SegmentHeader::ACK) && ack.len == 0);
    assert_eq!(ack.ack, 2, "应累计确认到 seq 2");
    conn.outgoing.clear();

    // ② 第 2 个按序段：达到 2 段阈值，立即 ACK（不 arm 延迟定时器）。
    conn.on_segment(peer_seg(conn_id, 2, 0, 1), &[2], t0);
    assert_eq!(
        conn.ack_deadline, None,
        "第 2 个按序段应立即 ACK，不等定时器"
    );
    assert_eq!(conn.in_order_since_ack, 0, "立即 ACK 后计数清零");
    conn.step(t0);
    assert_eq!(conn.outgoing.len(), 1, "第 2 个按序段应立刻发出 ACK");
    let ack = SegmentHeader::parse(&conn.outgoing[0]).expect("必须是合法段");
    assert_eq!(ack.ack, 3);
    conn.outgoing.clear();

    // ③ 乱序段：立即 ACK，并带上 SACK 位图（不延迟）。
    conn.on_segment(peer_seg(conn_id, 5, 0, 1), &[5], t0);
    assert_eq!(conn.ack_deadline, None, "乱序段必须立即 ACK");
    conn.step(t0);
    assert_eq!(conn.outgoing.len(), 1);
    let ack = SegmentHeader::parse(&conn.outgoing[0]).expect("必须是合法段");
    assert_eq!(ack.ack, 3, "累计确认点不变");
    assert_eq!(ack.ack_bits, 0b10, "bit1 = recv_next+2 = seq 5 已收到");
    conn.outgoing.clear();

    // ④ 重复段：立即 ACK（不延迟）。
    conn.on_segment(peer_seg(conn_id, 1, 0, 1), &[1], t0);
    assert_eq!(conn.ack_deadline, None, "重复段必须立即 ACK");
    conn.step(t0);
    assert_eq!(conn.outgoing.len(), 1);
    assert_eq!(conn.stats.duplicate_segments, 1);
}

/// 自适应 RTO 地板：`clamp(2 × SRTT, 30ms, 200ms)`，SRTT 未知时回落 200 ms。
///
/// 低 RTT 下 RTO < 旧下限且真的更早超时；高 RTT 下地板封顶 200 ms、200 ms 时不得误触发；
/// `RTO_MAX = 2s` 与指数退避语义不变。
#[tokio::test(start_paused = true)]
async fn adaptive_rto_floor_tracks_srtt_without_false_timeouts() {
    let net = Net::new(46);

    // 无 SRTT 样本：仍以 RTO_MIN = 200ms 兜底。
    let cold = bare_conn(&net, 0x0AD0_0001);
    assert_eq!(cold.srtt, None);
    assert_eq!(cold.rto, RTO_MIN, "SRTT 未知时 RTO 应为 200ms 兜底");
    assert_eq!(cold.rto_floor(), RTO_MIN);

    // 低 RTT（10ms）：floor = clamp(20ms, 30ms, 200ms) = 30ms；
    // RTO = clamp(10 + 4×5, 30ms, 2s) = 30ms < 200ms。
    let mut low = bare_conn(&net, 0x0AD0_0002);
    low.update_rtt(Duration::from_millis(10));
    assert_eq!(low.srtt, Some(Duration::from_millis(10)));
    assert_eq!(low.rto_floor(), RTO_FLOOR_MIN);
    assert_eq!(low.rto, RTO_FLOOR_MIN);
    assert!(low.rto < RTO_MIN, "低 RTT 链路 RTO 必须小于旧下限 200ms");
    let t0 = Instant::now();
    low.push_app_data(&[1u8; 64]);
    low.pump(t0);
    let d = low.rto_deadline.expect("应有 RTO 定时器");
    assert_eq!(
        d.saturating_duration_since(t0),
        RTO_FLOOR_MIN,
        "低 RTT 下单次丢包应在 30ms 而非 200ms 被恢复"
    );
    low.on_timeout(d);
    assert_eq!(low.stats.rto_timeouts, 1, "到自适应 RTO 应重传");

    // 中等 RTT（40ms）：floor = 80ms，RTO = clamp(40+80, 80, 2s) = 120ms。
    let mut mid = bare_conn(&net, 0x0AD0_0003);
    mid.update_rtt(Duration::from_millis(40));
    assert_eq!(mid.rto_floor(), Duration::from_millis(80));
    assert_eq!(mid.rto, Duration::from_millis(120));
    assert!(mid.rto < RTO_MIN);

    // 高 RTT（150ms）：floor = clamp(300ms, 30ms, 200ms) = 200ms（封顶回旧下限）；
    // RTO = clamp(150+300, 200, 2000) = 450ms；200ms 时不得误触发。
    let mut high = bare_conn(&net, 0x0AD0_0004);
    high.update_rtt(Duration::from_millis(150));
    assert_eq!(high.rto_floor(), RTO_MIN, "高 RTT 下地板应封顶 200ms");
    assert_eq!(high.rto, Duration::from_millis(450));
    let t0 = Instant::now();
    high.push_app_data(&[2u8; 64]);
    high.pump(t0);
    let d = high.rto_deadline.expect("应有 RTO 定时器");
    assert_eq!(d.saturating_duration_since(t0), Duration::from_millis(450));
    high.on_timeout(t0 + Duration::from_millis(200));
    assert_eq!(
        high.stats.rto_timeouts, 0,
        "高 RTT 链路不得在旧下限 200ms 误触发 RTO"
    );
    high.on_timeout(d);
    assert_eq!(high.stats.rto_timeouts, 1);

    // RTO_MAX 仍封顶 2s。
    let mut huge = bare_conn(&net, 0x0AD0_0005);
    huge.update_rtt(Duration::from_secs(5));
    assert_eq!(huge.rto, RTO_MAX, "RTO 上限仍应为 2s");
}

/// SACK 空洞快速重传：`ack_bits` 显示「更高段已到、最低未确认段未到」时，不等 3 个重复
/// ACK、也不等 RTO/TLP，立即重传最低空洞段；同一 `send_base` 至多一次——后续重复 ACK
/// 凑满阈值也不再重发/不收第二次拥塞窗口；TLP 被抑制，RTO 基准随重传前移。
#[tokio::test(start_paused = true)]
async fn sack_hole_fast_retransmit_fires_once_before_rto() {
    let net = Net::new(47);
    let conn_id = 0x5ACC_0001;
    let mut conn = bare_conn(&net, conn_id);
    let t0 = Instant::now();
    // 先按无 SRTT 的旧行为把 4 段一次发出（避免 pacing 干扰本用例）。
    conn.push_app_data(&vec![0xA5u8; 4 * MAX_PAYLOAD]);
    conn.pump(t0);
    assert_eq!(conn.unacked.len(), 4, "四段应全部在途");
    conn.update_rtt(Duration::from_millis(40)); // floor 80ms → RTO 120ms
    conn.arm_rto();
    conn.outgoing.clear();

    // 对端收到 seq 1、3、4，丢 seq 2：累计确认 ack=2（部分确认前进），
    // ack_bits 的 bit0（seq 3）/ bit1（seq 4）置位 → 新的 send_base=2 是最低空洞。
    let mut ack = peer_seg(conn_id, 0, 2, 0);
    ack.ack_bits = 0b11;
    let t_ack = t0 + Duration::from_millis(20);
    conn.on_segment(ack, &[], t_ack);

    assert_eq!(conn.send_base, 2, "累计确认应前进到空洞段");
    assert_eq!(
        conn.stats.fast_retransmits, 1,
        "SACK 空洞应在第 1 个带位图的 ACK 上立即触发快速重传"
    );
    assert_eq!(conn.stats.rto_timeouts, 0, "不得等 RTO");
    assert_eq!(conn.stats.tlp_probes, 0, "不得等 TLP");
    assert_eq!(
        conn.tlp_deadline, None,
        "SACK 快速重传必须抑制同一 base 的 TLP"
    );
    assert_eq!(conn.outgoing.len(), 1, "一次只重传最低空洞段");
    let retx = SegmentHeader::parse(&conn.outgoing[0]).expect("必须是合法段");
    assert_eq!(retx.seq, 2, "重传的应是最低空洞段 seq 2");
    assert_eq!(usize::from(retx.len), MAX_PAYLOAD, "载荷应原样重发");
    conn.outgoing.clear();

    // 第 2 个重复 ACK（同一 base 已重传过、未满 3 个 dup-ack）：不得再发。
    conn.on_segment(ack, &[], t_ack + Duration::from_millis(1));
    assert!(
        conn.outgoing.is_empty(),
        "同一 send_base 已重传过、未满 3 个 dup-ack 时不得重复重传"
    );
    assert_eq!(conn.stats.fast_retransmits, 1);
    assert_eq!(conn.dup_acks, 1);
    conn.on_segment(ack, &[], t_ack + Duration::from_millis(2));
    assert_eq!(conn.dup_acks, 2);
    assert!(conn.outgoing.is_empty(), "未满 3 个 dup-ack 不得重发");

    // 第 3 个重复 ACK：每 DUP_ACK_THRESHOLD 个 dup-ack 允许同一 base 再快重传一次
    // （上限 MAX_FAST_RETX_PER_BASE）。旧实现每 base 永久一次，副本再丢只能等 RTO。
    conn.on_segment(ack, &[], t_ack + Duration::from_millis(3));
    assert_eq!(conn.dup_acks, DUP_ACK_THRESHOLD);
    assert_eq!(
        conn.stats.fast_retransmits, 2,
        "每 3 个 dup-ack 应允许同一 base 再次快速重传"
    );
    assert_eq!(conn.outgoing.len(), 1, "3-dup-ack 应重发最低空洞段");
    let retx2 = SegmentHeader::parse(&conn.outgoing[0]).expect("必须是合法段");
    assert_eq!(retx2.seq, 2, "再次重传的仍应是最低空洞段 seq 2");
    conn.outgoing.clear();

    // RTO 基准随最后一次快速重传前移（t_ack+3ms）到 t_ack+3ms+120ms，之前不会再发。
    let rto_at = conn.rto_deadline.expect("应有 RTO 定时器");
    assert_eq!(
        rto_at,
        t_ack + Duration::from_millis(3) + conn.rto,
        "RTO 基准应随最后一次重传前移到 t_ack+3ms（rto 用最新 RTT 样本重算）"
    );
    assert!(
        conn.rto < RTO_MIN,
        "40ms RTT 下自适应 RTO 应小于旧下限 200ms，实为 {:?}",
        conn.rto
    );
    conn.on_timeout(t_ack + Duration::from_millis(60));
    assert!(
        conn.outgoing.is_empty(),
        "SACK 重传后的 RTO 基准已前移，TLP/RTO 都不应提前再发"
    );
    assert_eq!(conn.stats.rto_timeouts, 0);
    // 重传副本也丢了时，最终仍由 RTO 兜底（有界、只发一段）。
    conn.on_timeout(rto_at);
    assert_eq!(conn.stats.rto_timeouts, 1, "SACK 副本丢失时仍由 RTO 兜底");
    assert_eq!(conn.outgoing.len(), 1);

    // 对照 ①：没有 SACK 证据的部分确认（ack 前进但 ack_bits=0）不得立即重传。
    let mut plain = bare_conn(&net, 0x5ACC_0002);
    plain.push_app_data(&vec![0x11u8; 4 * MAX_PAYLOAD]);
    plain.pump(t0);
    plain.outgoing.clear();
    let ack_plain = peer_seg(0x5ACC_0002, 0, 2, 0);
    plain.on_segment(ack_plain, &[], t0 + Duration::from_millis(5));
    assert_eq!(plain.send_base, 2);
    assert_eq!(plain.stats.fast_retransmits, 0, "无 SACK 证据不得立即重传");
    assert!(plain.outgoing.is_empty(), "无 SACK 证据不得立即重传");

    // 对照 ②：重复 ACK（ack 未前进）上带 SACK 位图同样立即重传 send_base。
    let mut dup_sack = bare_conn(&net, 0x5ACC_0003);
    dup_sack.push_app_data(&vec![0x22u8; 4 * MAX_PAYLOAD]);
    dup_sack.pump(t0);
    dup_sack.outgoing.clear();
    let mut ack_dup = peer_seg(0x5ACC_0003, 0, 1, 0);
    ack_dup.ack_bits = 0b1; // seq 2 已收到、seq 1（send_base）未到
    dup_sack.on_segment(ack_dup, &[], t0 + Duration::from_millis(5));
    assert_eq!(
        dup_sack.stats.fast_retransmits, 1,
        "重复 ACK 上的 SACK 空洞同样应立即重传"
    );
    assert_eq!(dup_sack.dup_acks, 1, "不需要等满 3 个 dup ack");
    let h = SegmentHeader::parse(&dup_sack.outgoing[0]).expect("必须是合法段");
    assert_eq!(h.seq, 1, "重传的应是 send_base");
}

/// 段级 pacing：一次 `pump` 不再把整个 cwnd 塞成突发，而是按 `SRTT / cwnd 段数` 每拍
/// 放一段；一个 SRTT 内放完一个 cwnd（吞吐 = cwnd/SRTT 不降）、数据不丢不滞留；
/// `next_deadline` 必须包含 `next_send_at`（否则 `run_conn` 不会按时醒来）。
#[tokio::test(start_paused = true)]
async fn pacing_spreads_burst_without_losing_throughput() {
    let net = Net::new(48);
    let mut conn = bare_conn(&net, 0x9AC0_0001);
    conn.update_rtt(Duration::from_millis(40));
    conn.peer_window = recv_window_max();
    let cwnd_segs = conn.cwnd / MAX_PAYLOAD;
    assert_eq!(cwnd_segs, INITIAL_CWND_SEGMENTS, "初始 cwnd 应为 10 段");
    let segs_u32 = u32::try_from(cwnd_segs).unwrap();
    let gap = Duration::from_millis(40) / segs_u32;
    assert_eq!(gap, Duration::from_millis(4), "gap = SRTT / cwnd 段数");

    conn.push_app_data(&vec![0x3Cu8; cwnd_segs * MAX_PAYLOAD]);
    let t0 = Instant::now();
    conn.pump(t0);
    assert_eq!(conn.unacked.len(), 1, "单次 pump 只放行 1 段（突发被摊开）");
    assert_eq!(
        conn.next_send_at,
        Some(t0 + gap),
        "下一段放行时刻 = now + gap"
    );
    assert_eq!(
        conn.next_deadline(),
        Some(t0 + gap),
        "next_deadline 必须包含 pacing 时刻（且早于 RTO）"
    );

    // 未到 gap：不提前发。
    conn.pump(t0 + gap - Duration::from_micros(1));
    assert_eq!(conn.unacked.len(), 1, "gap 之前不得提前发送");

    // 每到一个 gap 放一段：第 i 段在 t0 + (i-1)×gap 发出。
    for i in 2..=cwnd_segs {
        let at = t0 + gap * u32::try_from(i - 1).unwrap();
        conn.pump(at);
        assert_eq!(conn.unacked.len(), i, "第 {i} 段应在 {at:?} 发出");
        assert_eq!(
            conn.send_buf.len(),
            (cwnd_segs - i) * MAX_PAYLOAD,
            "数据只能来自 send_buf、不得丢失"
        );
    }
    assert!(conn.send_buf.is_empty(), "一个 cwnd 的数据应全部发出");
    assert_eq!(conn.stats.sent_segments, u64::try_from(cwnd_segs).unwrap());
    // 吞吐不降：整窗在 1 个 SRTT 内发完（最后一段 t0+(N-1)gap < t0+SRTT）。
    let last = t0 + gap * (segs_u32 - 1);
    assert!(
        last.saturating_duration_since(t0) < Duration::from_millis(40),
        "一个 SRTT 内应能放行整个 cwnd（速率 cwnd/SRTT 不变）"
    );

    // 序号连续、载荷完整（无重复无遗漏）。
    for (idx, u) in conn.unacked.iter().enumerate() {
        assert_eq!(u.seq, 1 + u32::try_from(idx).unwrap());
        assert_eq!(u.data.len(), MAX_PAYLOAD);
    }
    // 队列未清空（没 ACK）：到点后窗口已满发不出去，过期的 pacing 时刻必须被清掉，
    // 否则 `next_deadline` 返回过去时刻会让 `select!` 空转。
    conn.pump(t0 + Duration::from_millis(100));
    assert_eq!(conn.unacked.len(), cwnd_segs, "cwnd 已满：不能再发");
    assert_eq!(
        conn.next_send_at, None,
        "被窗口挡住时清掉过期的 pacing 时刻，避免空转"
    );
    assert_eq!(
        conn.next_deadline(),
        conn.rto_deadline,
        "pacing 清掉后下一个唤醒应回到 RTO"
    );
}

/// 端到端（带延迟链路，SRTT 已知 → pacing 生效）：证明 `run_conn` 的 `select!` 会被
/// `next_send_at` 定时唤醒（漏掉它整条流会卡在首段之后），且数据逐字节一致、不超预算。
#[tokio::test(start_paused = true)]
async fn pacing_is_driven_by_run_conn_timer_on_delayed_link() {
    let net = Net::new(49);
    net.set_cfg(Impairment {
        delay: Some(Duration::from_millis(20)),
        ..Impairment::default()
    });
    let (mut a, mut b) = connected_pair(&net).await;
    let payload = pattern(16 * MAX_PAYLOAD); // 14 段：跨多个 pacing 节拍与多个 RTT
    let expect = payload.clone();
    let writer = tokio::spawn(async move {
        a.write_all(&payload).await.unwrap();
        a.shutdown().await.unwrap();
    });
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), b.read_to_end(&mut got))
        .await
        .expect("pacing 下流必须在预算内传完（next_deadline 漏掉 next_send_at 会卡死）")
        .unwrap();
    writer.await.unwrap();
    assert_eq!(got, expect, "pacing 不得丢数据或篡改数据");
    assert_within_mtu(&net);
}

/// RTO 批量重传：一次超时补发丢包簇里多个未确认段，**跳过 SACK 已证明收到的段**。
#[tokio::test(start_paused = true)]
async fn rto_retransmits_lost_cluster_and_skips_sacked_segments() {
    let net = Net::new(0x5EED_0011);
    let conn_id = 0x5ACC_0101;
    let mut conn = bare_conn(&net, conn_id);
    let t0 = Instant::now();
    conn.push_app_data(&vec![0x77u8; 8 * MAX_PAYLOAD]);
    conn.pump(t0);
    assert_eq!(conn.unacked.len(), 8, "8 段应全部在途");
    conn.outgoing.clear();

    // 对端收到 seq 2、4，其余（1、3、5、6、7、8）丢失：ack=1（未前进），
    // 位图 bit0=seq2、bit2=seq4 → 0b0000_0101。
    let mut dup = peer_seg(conn_id, 0, 1, 0);
    dup.ack_bits = 0b101;
    conn.on_segment(dup, &[], t0 + Duration::from_millis(1));
    conn.outgoing.clear();

    let rto_at = conn.rto_deadline.expect("应有 RTO 定时器");
    conn.on_timeout(rto_at);
    assert_eq!(conn.stats.rto_timeouts, 1, "应记一次 RTO");
    let mut seqs: Vec<u32> = conn
        .outgoing
        .iter()
        .map(|bytes| SegmentHeader::parse(bytes).expect("合法段").seq)
        .collect();
    seqs.sort_unstable();
    assert_eq!(
        seqs,
        vec![1, 3, 5, 6, 7, 8],
        "一次 RTO 应补发全部丢失段并跳过 SACK 已收到的 seq 2 / 4"
    );
}

/// ACK 前进后 RTO 必须从退避值复原：否则丢包簇里每次确认一小步，后续每段仍按退避
/// 上限计时，逐段叠加成秒级停顿（实测 2.5–3.4 秒）。
#[tokio::test(start_paused = true)]
async fn rto_backoff_resets_after_ack_progress() {
    let net = Net::new(0x5EED_0012);
    let conn_id = 0x5ACC_0102;
    let mut conn = bare_conn(&net, conn_id);
    let t0 = Instant::now();
    conn.push_app_data(&[9u8; 100]);
    conn.pump(t0);

    let d1 = conn.rto_deadline.expect("应有 RTO 定时器");
    conn.on_timeout(d1);
    assert!(conn.rto > RTO_MIN, "一次 RTO 后应退避");
    assert_eq!(conn.rto, RTO_MIN * 2);
    assert_eq!(conn.consecutive_timeouts, 1);

    // 确认前进（ack=2）：退避立刻复原到基础 RTO，不再等下一个非重传 RTT 样本。
    conn.on_segment(
        peer_seg(conn_id, 0, 2, 0),
        &[],
        d1 + Duration::from_millis(5),
    );
    assert_eq!(conn.consecutive_timeouts, 0);
    assert_eq!(
        conn.rto, RTO_MIN,
        "确认前进后 RTO 必须复原到基础值（无 SRTT 时为 200ms）"
    );
}

/// 低 RTT 链路（pacing gap < 1ms）时也不得整窗突发：单次 pump 最多 16 段，
/// 其余 1ms 后继续；`next_deadline` 必须包含这个时刻（否则 run_conn 不会醒来续发）。
#[tokio::test(start_paused = true)]
async fn burst_is_capped_when_pacing_gap_is_sub_millisecond() {
    let net = Net::new(0x5EED_0013);
    let mut conn = bare_conn(&net, 0x5ACC_0103);
    conn.update_rtt(Duration::from_millis(1)); // gap = 1ms / cwnd 段数 ≪ 1ms
    conn.peer_window = recv_window_max();
    conn.cwnd = 64 * MAX_PAYLOAD;
    conn.push_app_data(&vec![0xABu8; 40 * MAX_PAYLOAD]);
    let t0 = Instant::now();
    conn.pump(t0);
    assert_eq!(
        conn.unacked.len(),
        MAX_BURST_SEGMENTS,
        "一次 pump 最多放行 MAX_BURST_SEGMENTS 段"
    );
    assert_eq!(
        conn.next_send_at,
        Some(t0 + BURST_STEP),
        "余下数据应在 BURST_STEP 后继续放行"
    );
    assert_eq!(conn.next_deadline(), Some(t0 + BURST_STEP));

    // 未到步进不提前发；到点再放一批。
    conn.pump(t0 + BURST_STEP - Duration::from_micros(10));
    assert_eq!(conn.unacked.len(), MAX_BURST_SEGMENTS);
    conn.pump(t0 + BURST_STEP);
    assert_eq!(conn.unacked.len(), 2 * MAX_BURST_SEGMENTS);
}

/// 单个 `send_base` 上允许第二次尾部探测（上限 `MAX_TLP_PER_BASE = 2`），之后交给 RTO。
#[tokio::test(start_paused = true)]
async fn tail_probe_may_retry_once_more_on_same_base() {
    let net = Net::new(0x5EED_0014);
    let conn_id = 0x5ACC_0104;
    let mut conn = bare_conn(&net, conn_id);
    conn.update_rtt(Duration::from_millis(40)); // TLP 间隔 60ms、RTO 120ms
    let t0 = Instant::now();
    conn.push_app_data(&vec![5u8; MAX_PAYLOAD]);
    conn.step(t0);
    conn.outgoing.clear();

    let tlp1 = conn.tlp_deadline.expect("应 arm 尾部探测");
    assert_eq!(
        tlp1.saturating_duration_since(t0),
        Duration::from_millis(60)
    );
    conn.on_timeout(tlp1);
    assert_eq!(conn.stats.tlp_probes, 1);
    assert_eq!(conn.stats.rto_timeouts, 0);
    conn.outgoing.clear();

    // step 之后重新 arm 第二次探测：从上一次探测时刻起算一个 TLP 间隔。
    conn.step(tlp1);
    let tlp2 = conn.tlp_deadline.expect("允许同一 base 的第二次尾部探测");
    assert_eq!(
        tlp2.saturating_duration_since(tlp1),
        Duration::from_millis(60),
        "第二次探测应从上一次探测时刻起算，不得立刻到期"
    );
    conn.on_timeout(tlp2);
    assert_eq!(conn.stats.tlp_probes, 2);
    assert_eq!(conn.stats.rto_timeouts, 0, "第二次探测仍早于 RTO");
    conn.outgoing.clear();

    // 已探满 MAX_TLP_PER_BASE：不再 arm，不再发任何段，交给 RTO。
    conn.step(tlp2);
    assert_eq!(conn.tlp_deadline, None);
    conn.on_timeout(tlp2 + Duration::from_millis(1));
    assert_eq!(conn.stats.tlp_probes, 2);
    assert_eq!(conn.outgoing.len(), 0);
}

/// 组合回归：延迟 + 丢包 + 乱序 + 重复同时存在（同时压到自适应 RTO、SACK 空洞快速
/// 重传、TLP 与段级 pacing），数据必须逐字节一致、在预算内结束。
#[tokio::test(start_paused = true)]
async fn data_survives_loss_reorder_and_delay() {
    let net = Net::new(0x5EED_0003);
    net.set_cfg(Impairment {
        loss_pct: 4,
        reorder_pct: 12,
        dup_pct: 8,
        delay: Some(Duration::from_millis(6)),
    });
    let (a, b) = connected_pair(&net).await;
    let payload = pattern(96 * 1024);
    let expect = payload.clone();
    let writer = tokio::spawn(async move {
        let mut a = a;
        a.write_all(&payload).await.unwrap();
        a.shutdown().await.unwrap();
    });
    let mut got = Vec::new();
    let mut b = b;
    tokio::time::timeout(Duration::from_secs(180), b.read_to_end(&mut got))
        .await
        .expect("延迟+丢包+乱序+重复下应在预算内传完")
        .unwrap();
    writer.await.unwrap();
    assert_eq!(got, expect, "恶劣链路下必须逐字节相同");
    assert_within_mtu(&net);
}

// ───────────────── 分级降窗与高 BDP 接收窗口（P0-1 / P0-3） ─────────────────

/// 稳定 RTT 样本驱动的裸连接（`samples` 次 `rtt` 样本，min_rtt == SRTT == rtt）。
fn conn_with_steady_rtt(net: &Arc<Net>, conn_id: u64, rtt: Duration, samples: usize) -> Conn {
    let mut conn = bare_conn(net, conn_id);
    for _ in 0..samples {
        conn.update_rtt(rtt);
    }
    conn
}

/// 首次 RTO 且无排队拥塞证据（SRTT 未相对 min_rtt 抬升）：只减半、不低于 4 段地板，
/// 不得像旧实现那样塌到 2 段。指数退避、批量重传语义不变。
#[tokio::test(start_paused = true)]
async fn first_rto_without_rtt_inflation_halves_cwnd_above_floor() {
    let net = Net::new(50);
    let mut conn = conn_with_steady_rtt(&net, 0x5ACC_0201, Duration::from_millis(40), 4);
    assert_eq!(conn.min_rtt, Some(Duration::from_millis(40)));
    assert_eq!(conn.srtt, Some(Duration::from_millis(40)));
    assert!(!conn.rtt_indicates_congestion(), "稳定 RTT 不是拥塞证据");
    let before = conn.cwnd;
    assert_eq!(before, INITIAL_CWND_SEGMENTS * MAX_PAYLOAD, "初始 10 段");
    let t0 = Instant::now();
    conn.push_app_data(&vec![0x11u8; before]);
    // pacing：gap = 40ms / 10 段 = 4ms，一整个 cwnd 在一个 RTT 内发完。
    for step in 0..u64::try_from(INITIAL_CWND_SEGMENTS).unwrap() {
        conn.pump(t0 + Duration::from_millis(4 * step));
    }
    assert_eq!(conn.unacked.len(), INITIAL_CWND_SEGMENTS, "10 段应全部在途");
    conn.outgoing.clear();
    let rto_before = conn.rto;
    let d = conn.rto_deadline.expect("应有 RTO 定时器");
    conn.on_timeout(d);
    assert_eq!(conn.stats.rto_timeouts, 1);
    assert_eq!(conn.consecutive_timeouts, 1);
    assert_eq!(
        conn.cwnd,
        before / 2,
        "首次无拥塞证据的 RTO 只减半：10 段 → 5 段"
    );
    assert_eq!(conn.ssthresh, conn.cwnd, "ssthresh 与 cwnd 同步减半");
    assert!(conn.cwnd >= MIN_CWND_FLOOR_BYTES, "不得低于 4 段地板");
    assert!(conn.cwnd > MIN_CWND_BYTES, "不得塌回旧 2 段地板");
    assert_eq!(conn.rto, (rto_before * 2).min(RTO_MAX), "指数退避语义不变");
    assert_eq!(
        conn.outgoing.len(),
        INITIAL_CWND_SEGMENTS,
        "批量重传语义不变：无 SACK 时一次超时补发整簇 10 段"
    );

    // cwnd 已经在地板（4 段）时，保守减窗不得把窗口压到地板以下。
    let mut small = conn_with_steady_rtt(&net, 0x5ACC_0202, Duration::from_millis(40), 4);
    small.cwnd = MIN_CWND_FLOOR_BYTES;
    let t0 = Instant::now();
    small.push_app_data(&vec![0x22u8; MIN_CWND_FLOOR_BYTES]);
    // gap = 40ms / 4 段 = 10ms。
    for step in 0..u64::try_from(MIN_CWND_FLOOR_SEGMENTS).unwrap() {
        small.pump(t0 + Duration::from_millis(10 * step));
    }
    assert_eq!(
        small.unacked.len(),
        MIN_CWND_FLOOR_SEGMENTS,
        "4 段应全部在途"
    );
    let d = small.rto_deadline.expect("应有 RTO 定时器");
    small.on_timeout(d);
    assert_eq!(
        small.cwnd, MIN_CWND_FLOOR_BYTES,
        "cwnd 已在地板时首次 RTO 不得跌破 4 段"
    );
}

/// 连续超时（`consecutive_timeouts >= 2`）或 SRTT 明显大于 min_rtt（排队拥塞）时，
/// 仍保持旧的激进退让：cwnd 退回 2 段地板 + RTO 指数退避。
#[tokio::test(start_paused = true)]
async fn repeated_or_congested_rto_still_falls_back_to_floor() {
    let net = Net::new(51);

    // ① 连续第二次超时：第一次保守减半，第二次必须退回 2 段地板。
    let mut conn = conn_with_steady_rtt(&net, 0x5ACC_0211, Duration::from_millis(40), 4);
    let t0 = Instant::now();
    conn.push_app_data(&vec![0x33u8; INITIAL_CWND_SEGMENTS * MAX_PAYLOAD]);
    for step in 0..u64::try_from(INITIAL_CWND_SEGMENTS).unwrap() {
        conn.pump(t0 + Duration::from_millis(4 * step));
    }
    assert_eq!(conn.unacked.len(), INITIAL_CWND_SEGMENTS);
    let d1 = conn.rto_deadline.expect("应有 RTO 定时器");
    conn.on_timeout(d1);
    assert_eq!(conn.consecutive_timeouts, 1);
    assert!(conn.cwnd > MIN_CWND_BYTES, "首次无拥塞证据应保守减窗");
    let before_second = conn.cwnd;
    let d2 = conn.rto_deadline.expect("超时后应重新 arm RTO");
    assert!(d2 > d1);
    conn.on_timeout(d2);
    assert_eq!(conn.consecutive_timeouts, 2);
    assert_eq!(conn.cwnd, MIN_CWND_BYTES, "连续第二次超时必须退回 2 段地板");
    assert_eq!(
        conn.ssthresh,
        (before_second / 2).max(MIN_CWND_BYTES),
        "ssthresh 保持旧的 max(cwnd/2, 2 段)"
    );

    // ② 首次超时但 SRTT 已明显抬升（SRTT > 1.5 × min_rtt 且绝对抬升 > 5 ms）：
    //    排队拥塞证据成立 → 同样退回 2 段地板。
    let mut congested = bare_conn(&net, 0x5ACC_0212);
    congested.update_rtt(Duration::from_millis(20)); // min_rtt = 20ms
    for _ in 0..12 {
        congested.update_rtt(Duration::from_millis(60));
    }
    let srtt = congested.srtt.expect("应有 SRTT 样本");
    assert_eq!(congested.min_rtt, Some(Duration::from_millis(20)));
    assert!(
        srtt > Duration::from_millis(30),
        "12 个 60ms 样本后 SRTT 应超过 1.5 × 20ms，实为 {srtt:?}"
    );
    assert!(
        congested.rtt_indicates_congestion(),
        "RTT 抬升应判为拥塞证据"
    );
    let before = congested.cwnd;
    let t0 = Instant::now();
    congested.push_app_data(&vec![0x44u8; before]);
    // gap = SRTT / 10 段，约 6ms；每 6ms 放行一段，整窗尽快在途。
    for step in 0..u64::try_from(INITIAL_CWND_SEGMENTS).unwrap() {
        congested.pump(t0 + Duration::from_millis(6 * step));
    }
    assert_eq!(congested.unacked.len(), INITIAL_CWND_SEGMENTS);
    let d = congested.rto_deadline.expect("应有 RTO 定时器");
    let rto_before = congested.rto;
    congested.on_timeout(d);
    assert_eq!(congested.consecutive_timeouts, 1);
    assert_eq!(
        congested.cwnd, MIN_CWND_BYTES,
        "有排队拥塞证据时首次 RTO 仍退回 2 段地板"
    );
    assert_eq!(congested.ssthresh, before / 2, "ssthresh = 原 cwnd 的一半");
    assert_eq!(
        congested.rto,
        (rto_before * 2).min(RTO_MAX),
        "拥塞路径同样指数退避"
    );
}

/// 保守减窗后的恢复速度：ACK 时钟（拥塞避免每 RTT +1 段左右）下，cwnd 在 4 个 RTT 内
/// 回到原值的 90% 以上、5 个 RTT 内回到原值（10 段）；旧实现塌到 2 段后 3 个 RTT 才到
/// 8 段出头，且每 RTT 都落后于保守减窗。
#[tokio::test(start_paused = true)]
async fn conservative_rto_recovers_cwnd_within_a_few_rtts() {
    let net = Net::new(52);
    let conn_id = 0x5ACC_0221;
    let rtt = Duration::from_millis(40);
    let mut conn = conn_with_steady_rtt(&net, conn_id, rtt, 4);
    let original = conn.cwnd;
    assert_eq!(original, INITIAL_CWND_SEGMENTS * MAX_PAYLOAD);
    let t0 = Instant::now();
    conn.push_app_data(&vec![0x55u8; 64 * MAX_PAYLOAD]);
    for step in 0..u64::try_from(INITIAL_CWND_SEGMENTS).unwrap() {
        conn.pump(t0 + Duration::from_millis(4 * step));
    }
    assert_eq!(conn.unacked.len(), INITIAL_CWND_SEGMENTS);
    let d = conn.rto_deadline.expect("应有 RTO 定时器");
    conn.on_timeout(d);
    assert_eq!(conn.cwnd, original / 2, "首次 RTO 后 cwnd = 5 段");
    assert_eq!(conn.ssthresh, conn.cwnd, "ssthresh = cwnd → 进入拥塞避免");

    // 模拟 ACK 时钟：每个 RTT 内按 pacing 放行 cwnd 允许的新段，RTT 末把在途全部累计确认。
    let mut now = d;
    let mut after_rounds = Vec::new();
    for _round in 0..5 {
        let round_end = now + rtt;
        let mut cursor = now;
        while cursor < round_end {
            conn.pump(cursor);
            cursor += Duration::from_millis(1);
        }
        let Some(front) = conn.unacked.front() else {
            break;
        };
        let ack = conn
            .unacked
            .back()
            .map_or(front.seq, |u| u.seq.wrapping_add(1));
        conn.on_segment(peer_seg(conn_id, 0, ack, 0), &[], round_end);
        after_rounds.push(conn.cwnd);
        now = round_end;
    }
    assert_eq!(after_rounds.len(), 5, "每轮都应有在途段可确认");
    let segs: Vec<usize> = after_rounds.iter().map(|c| c / MAX_PAYLOAD).collect();
    assert!(
        after_rounds.windows(2).all(|pair| pair[1] > pair[0]),
        "ACK 时钟推进下 cwnd 必须每 RTT 增长：{segs:?}"
    );
    assert!(
        after_rounds[1] >= 7 * MAX_PAYLOAD,
        "2 个 RTT 后 cwnd 应回到 ≥7 段，实为 {segs:?}"
    );
    assert!(
        after_rounds[3] >= 9 * MAX_PAYLOAD,
        "4 个 RTT 后 cwnd 应回到原值的 90% 以上（≥9 段），实为 {segs:?}"
    );
    assert!(
        after_rounds[4] >= original,
        "5 个 RTT 后 cwnd 应回到原值（≥10 段），实为 {segs:?}"
    );
}

/// 高 RTT 链路的窗口上限：RTT 200 ms / 400 ms 下，1024 段接收窗口允许发送方在 1 个 RTT
/// 内把整窗发满——吞吐上限 `1024 × 1200 × 8 / RTT` ≈ 49.2 / 24.6 Mbps，不再被旧 256 段
/// 窗口卡在 12.3 / 6.1 Mbps。
#[tokio::test(start_paused = true)]
async fn receive_window_1024_lifts_high_rtt_throughput_ceiling() {
    let net = Net::new(53);
    for (index, (rtt_ms, min_kbps)) in [(200u64, 48_000u64), (400u64, 24_000u64)]
        .into_iter()
        .enumerate()
    {
        let rtt = Duration::from_millis(rtt_ms);
        let conn_id = 0x5ACC_0230 + u64::try_from(index).unwrap();
        let mut conn = conn_with_steady_rtt(&net, conn_id, rtt, 4);
        // 握手/ACK 通告满额窗口；发送侧以满窗 cwnd 模拟稳定态（窗口受限而非慢启动）。
        conn.peer_window = recv_window_max();
        assert_eq!(conn.peer_window, 1024, "对端通告窗口应为 1024 段");
        conn.cwnd = MAX_RECV_WINDOW * MAX_PAYLOAD;
        conn.push_app_data(&vec![0x66u8; MAX_RECV_WINDOW * MAX_PAYLOAD]);
        let t0 = Instant::now();
        let mut t = t0;
        while conn.unacked.len() < MAX_RECV_WINDOW && t < t0 + rtt {
            conn.pump(t);
            t += Duration::from_millis(1);
        }
        let elapsed = t.saturating_duration_since(t0);
        assert_eq!(
            conn.unacked.len(),
            MAX_RECV_WINDOW,
            "RTT {rtt_ms} ms 下应在 1 个 RTT 内把整窗 1024 段发满（实发 {} 段，耗时 {elapsed:?}）",
            conn.unacked.len()
        );
        assert!(conn.send_buf.is_empty(), "整窗数据应全部发出");
        assert!(
            conn.unacked.len() > 256,
            "发送方在途量必须能超过旧 256 段窗口"
        );
        assert!(
            elapsed < rtt,
            "整窗应在一个 RTT 内放行：elapsed={elapsed:?} rtt={rtt:?}"
        );
        // 窗口 / RTT 吞吐上限（kbps = 8 × 字节 / 毫秒）。
        let window_bits_per_ms =
            (u64::try_from(MAX_RECV_WINDOW * MAX_PAYLOAD * 8).unwrap()) / rtt_ms;
        assert!(
            window_bits_per_ms >= min_kbps,
            "RTT {rtt_ms} ms 下窗口吞吐上限应 ≥ {min_kbps} kbps（≈ 48/24 Mbps 量级），实为 {window_bits_per_ms} kbps"
        );
    }
}
