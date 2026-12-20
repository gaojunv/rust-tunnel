//! 可靠层受损网络压测矩阵（Phase 0 G2/G3 基础；方案 W7-3 / 第 6 节的可靠层部分）。
//!
//! 本模块用**独立于 `reliable.rs` 单测替身**的受损网络模拟器（纯 tokio、固定种子的
//! splitmix64 伪随机），通过 [`crate::reliable`] 的 `pub(crate)` 接口（[`DatagramSender`] /
//! [`DatagramRx`] / [`connect_multi`] / [`accept_with_capacity`]）把可靠层放进典型链路里跑
//! 端到端字节流传输：双向灌入确定性数据，逐字节校验，并断言宽松但防回归的完成时间/有效吞吐/
//! 重传计数阈值。
//!
//! # 模拟器能力
//!
//! - 单向基础延迟 + 均匀抖动（`delay + U(0, jitter)`）；
//! - 随机丢包（`loss_permille`，千分比，可表达 0.2% 这类亚百分点丢包）；
//! - 突发丢包：Gilbert–Elliott 双状态（时间驱动的好/坏状态切换，坏态按 `bad_loss_permille`
//!   丢包）或固定周期突发（`elapsed % period < burst_len` 全丢），由 [`BurstCfg`] 选择；
//! - 乱序：按 `reorder_permille` 给数据报追加 `1..=reorder_extra` 的额外延迟，后发先至；
//! - 重复包：按 `dup_permille` 让同一数据报在 `dup_extra` 内再投递一次；
//! - 每方向带宽上限：串行化队列（按包长占链路时间）+ 队列上限尾丢；
//! - 定时投递：`send_datagram` 只做入堆（不阻塞可靠层），由一个 wire 任务按 `sleep_until`
//!   把到期数据报投进对端 `DatagramRx`。
//!
//! 全部场景跑在 `start_paused` 虚拟时钟上（秒级虚拟时间在毫秒级真实时间内完成）。
//!
//! # 范围说明
//!
//! 这里是**可靠层**矩阵：字节流完整性、完成时间、有效吞吐、`ReliableSnapshot` 的重传/乱序/
//! 重复计数。**会话级**矩阵（端到端延迟 E2E、帧级延迟抖动、QoS 闭环、迁移/断连）不在本文件，
//! 留待后续阶段。
//!
//! # 方向模式
//!
//! 场景默认跑 [`MATRIX_MODE`] = `LinkMode::Both`：A→B 与 B→A 同时灌数据并各自逐字节校验；
//! 也可切 `LinkMode::OneWay` 做单向对照。这个双向矩阵在落地过程中先后暴露并推动修复过
//! `reliable.rs` 的三处双向问题（数据段/FIN 的 `ack` 填 `send_base` 而非 `recv_next`；
//! 搭车确认被误计为 dup-ack 触发虚假快重传；`run_conn` 在本端写完+FIN 被确认后不等对端
//! FIN 就退出导致先收尾一侧提前 EOF/对端 RTO 耗尽）。

use crate::reliable::{
    accept_with_capacity, connect_multi, DatagramRx, DatagramSender, ReliableSnapshot,
    ReliableStream, DUPLEX_CAPACITY, MAX_PAYLOAD, SEGMENT_HEADER_LEN,
};
use async_trait::async_trait;
use bytes::Bytes;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::mpsc;
use tokio::time::Instant;

// ───────────────────────── 伪随机（splitmix64） ─────────────────────────

/// splitmix64：固定种子、可复现。
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// `[0, upper_exclusive)` 的确定性随机数。
fn rand_below(state: &mut u64, upper_exclusive: u64) -> u64 {
    if upper_exclusive <= 1 {
        0
    } else {
        splitmix64(state) % upper_exclusive
    }
}

fn dur_nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

fn dur_micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

// ───────────────────────── 受损网络模拟器 ─────────────────────────

/// 千分比满刻度（100% = 1000）。
const PER_MILLE: u64 = 1000;

/// 突发丢包模型（时间驱动）。
#[derive(Clone, Copy, Debug)]
enum BurstCfg {
    /// Gilbert–Elliott 双状态：好→坏的平均停留 `mean_good`，坏→好的平均停留 `mean_bad`；
    /// 处于坏态时每个数据报按 `bad_loss_permille` 丢包。状态按包间隔时间以线性风险率
    /// `min(dt, mean) / mean` 迁移（整数运算、无浮点）。
    GilbertElliott {
        mean_good: Duration,
        mean_bad: Duration,
        bad_loss_permille: u64,
    },
    /// 固定周期突发：距网络创建时刻 `elapsed % period < burst_len` 的数据报全部丢弃。
    Periodic {
        period: Duration,
        burst_len: Duration,
    },
}

/// 链路损伤配置（每个场景一份，创建后不变）。
#[derive(Clone, Copy, Debug)]
struct ImpairmentCfg {
    /// 随机种子。
    seed: u64,
    /// 单向基础延迟。
    delay: Duration,
    /// 均匀抖动上限：实际传播延迟 = `delay + U(0, jitter)`。
    jitter: Duration,
    /// 随机丢包率（千分比）。
    loss_permille: u64,
    /// 乱序率（千分比）：命中的数据报追加 `1..=reorder_extra` 的延迟。
    reorder_permille: u64,
    /// 乱序追加延迟上限。
    reorder_extra: Duration,
    /// 重复包率（千分比）。
    dup_permille: u64,
    /// 重复副本相对原包的追加延迟上限（`1..=dup_extra`）。
    dup_extra: Duration,
    /// 突发丢包模型。
    burst: Option<BurstCfg>,
    /// 每方向带宽上限（bit/s）；`None` = 不限速。
    bandwidth_bps: Option<u64>,
    /// 每方向队列上限（字节，含正在串行化发送的那一包）；超出即尾丢。
    queue_limit_bytes: usize,
}

impl ImpairmentCfg {
    /// 各场景共享的基线（1 ms 单向、零损伤）。
    fn base(seed: u64) -> Self {
        Self {
            seed,
            delay: Duration::from_millis(1),
            jitter: Duration::ZERO,
            loss_permille: 0,
            reorder_permille: 0,
            reorder_extra: Duration::from_millis(10),
            dup_permille: 0,
            dup_extra: Duration::from_millis(8),
            burst: None,
            bandwidth_bps: None,
            queue_limit_bytes: 64 * 1024,
        }
    }
}

/// 模拟器自己的计数（用来确认损伤真的施加了、MTU 没被突破）。
#[derive(Default)]
struct SimCountersAtomic {
    outbound: AtomicU64,
    delivered: AtomicU64,
    loss_drops: AtomicU64,
    burst_drops: AtomicU64,
    queue_drops: AtomicU64,
    reordered: AtomicU64,
    duplicated: AtomicU64,
    rx_drops: AtomicU64,
    oversize: AtomicU64,
}

impl SimCountersAtomic {
    fn bump(cell: &AtomicU64) {
        cell.fetch_add(1, Ordering::Relaxed);
    }

    fn load(&self) -> SimCounters {
        let get = |cell: &AtomicU64| cell.load(Ordering::Relaxed);
        SimCounters {
            outbound: get(&self.outbound),
            delivered: get(&self.delivered),
            loss_drops: get(&self.loss_drops),
            burst_drops: get(&self.burst_drops),
            queue_drops: get(&self.queue_drops),
            reordered: get(&self.reordered),
            duplicated: get(&self.duplicated),
            rx_drops: get(&self.rx_drops),
            oversize: get(&self.oversize),
        }
    }
}

/// [`SimCountersAtomic`] 的普通快照。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SimCounters {
    /// 进入模拟器的数据报数（含随后被丢弃的）。
    outbound: u64,
    /// 成功投进对端 `DatagramRx` 的数据报数（含重复副本）。
    delivered: u64,
    /// 随机丢包数。
    loss_drops: u64,
    /// 突发丢包数。
    burst_drops: u64,
    /// 带宽队列溢出尾丢数。
    queue_drops: u64,
    /// 被追加延迟（乱序）的数据报数。
    reordered: u64,
    /// 注入的重复副本数。
    duplicated: u64,
    /// 对端 `DatagramRx` 满/未注册导致的投递失败数。
    rx_drops: u64,
    /// 超过「段头 + MAX_PAYLOAD」MTU 预算的数据报数（必须恒为 0）。
    oversize: u64,
}

/// 定时投递堆元素：`(到期时刻, 单调序号, 源, 目的, 载荷)`，按字典序取最早。
type HeapItem = Reverse<(Instant, u64, SocketAddr, SocketAddr, Bytes)>;

/// 模拟器状态：随机数、单调序号、突发状态、每方向瓶颈队列。
struct NetState {
    rng: u64,
    order: u64,
    origin: Instant,
    ge_bad: bool,
    ge_last: Instant,
    link_free: HashMap<(SocketAddr, SocketAddr), Instant>,
}

impl NetState {
    fn new(seed: u64) -> Self {
        let now = Instant::now();
        Self {
            rng: seed | 1,
            order: 0,
            origin: now,
            ge_bad: false,
            ge_last: now,
            link_free: HashMap::new(),
        }
    }

    /// 当前时刻是否处于突发丢包窗口（会推进 GE 状态机）。
    fn burst_active(&mut self, cfg: &BurstCfg, now: Instant) -> bool {
        match *cfg {
            BurstCfg::Periodic { period, burst_len } => {
                let period_ns = dur_nanos(period).max(1);
                let burst_ns = dur_nanos(burst_len).min(period_ns);
                let elapsed_ns = dur_nanos(now.saturating_duration_since(self.origin));
                elapsed_ns % period_ns < burst_ns
            }
            BurstCfg::GilbertElliott {
                mean_good,
                mean_bad,
                bad_loss_permille,
            } => {
                let dt = now.saturating_duration_since(self.ge_last);
                self.ge_last = now;
                let mean = if self.ge_bad { mean_bad } else { mean_good };
                // 上限 2^31 µs（≈35 分钟）：`dt_us << 32` 不会溢出 u64。
                let mean_us = dur_micros(mean).clamp(1, 1 << 31);
                let dt_us = dur_micros(dt).min(mean_us);
                let threshold = (dt_us << 32) / mean_us;
                if (splitmix64(&mut self.rng) >> 32) < threshold {
                    self.ge_bad = !self.ge_bad;
                }
                self.ge_bad && rand_below(&mut self.rng, PER_MILLE) < bad_loss_permille
            }
        }
    }

    /// 把一包放进该方向的串行化队列：返回「发完该包的时刻」（`None` = 队列已满尾丢）。
    ///
    /// 队列占用按 `(link_free - now) × 速率` 折算成字节（含正在发送的包），因此模型同时
    /// 具备**带宽上限**（包长/速率 串行化）与**队列上限**（溢出尾丢）。
    fn enqueue_link(
        &mut self,
        from: SocketAddr,
        to: SocketAddr,
        len: usize,
        now: Instant,
        rate_bps: u64,
        queue_limit: usize,
    ) -> Option<Instant> {
        let rate = rate_bps.max(1);
        let link_free = *self.link_free.entry((from, to)).or_insert(now);
        let backlog_bytes = if link_free > now {
            let delta_ns = u128::from(dur_nanos(link_free.saturating_duration_since(now)));
            let bytes = delta_ns * u128::from(rate) / 8_000_000_000u128;
            usize::try_from(bytes).unwrap_or(usize::MAX)
        } else {
            0
        };
        if backlog_bytes.saturating_add(len) > queue_limit {
            return None;
        }
        let start = link_free.max(now);
        let len_u128 = u128::try_from(len).unwrap_or(u128::MAX);
        let ser_ns = len_u128 * 8 * 1_000_000_000u128 / u128::from(rate);
        let finish = start + Duration::from_nanos(u64::try_from(ser_ns).unwrap_or(u64::MAX));
        self.link_free.insert((from, to), finish);
        Some(finish)
    }
}

struct NetInner {
    cfg: ImpairmentCfg,
    endpoints: StdMutex<HashMap<SocketAddr, mpsc::Sender<(SocketAddr, Bytes)>>>,
    wire_tx: mpsc::UnboundedSender<HeapItem>,
    state: StdMutex<NetState>,
    stats: SimCountersAtomic,
}

impl NetInner {
    /// 发送一个数据报：施加突发/随机丢包、带宽队列、延迟+抖动、乱序、重复，然后交给 wire 任务定时投递。
    ///
    /// 完全不 `.await`（只入无界队列），与真实 `UdpSocket::send_to` 一样不会卡住可靠层。
    fn transmit(&self, from: SocketAddr, to: SocketAddr, buf: &[u8]) {
        let now = Instant::now();
        SimCountersAtomic::bump(&self.stats.outbound);
        if buf.len() > SEGMENT_HEADER_LEN + MAX_PAYLOAD {
            SimCountersAtomic::bump(&self.stats.oversize);
        }
        let len = buf.len();
        let mut st = self.state.lock().unwrap();

        // 1) 突发丢包。
        if let Some(burst) = self.cfg.burst.as_ref() {
            if st.burst_active(burst, now) {
                SimCountersAtomic::bump(&self.stats.burst_drops);
                return;
            }
        }
        // 2) 随机丢包。
        if self.cfg.loss_permille > 0 && rand_below(&mut st.rng, PER_MILLE) < self.cfg.loss_permille
        {
            SimCountersAtomic::bump(&self.stats.loss_drops);
            return;
        }
        // 3) 抖动（传播延迟的一部分）。
        let jitter_ns = dur_nanos(self.cfg.jitter);
        let prop = self.cfg.delay + Duration::from_nanos(rand_below(&mut st.rng, jitter_ns + 1));
        // 4) 带宽上限 + 队列上限。
        let link_done = if let Some(rate) = self.cfg.bandwidth_bps {
            let Some(done) = st.enqueue_link(from, to, len, now, rate, self.cfg.queue_limit_bytes)
            else {
                SimCountersAtomic::bump(&self.stats.queue_drops);
                return;
            };
            done
        } else {
            now
        };
        let mut due = link_done + prop;
        // 5) 乱序：追加 1..=reorder_extra。
        if self.cfg.reorder_permille > 0
            && rand_below(&mut st.rng, PER_MILLE) < self.cfg.reorder_permille
        {
            let extra_ns = dur_nanos(self.cfg.reorder_extra).max(1);
            due += Duration::from_nanos(1 + rand_below(&mut st.rng, extra_ns));
            SimCountersAtomic::bump(&self.stats.reordered);
        }
        let order = st.order;
        st.order = st.order.wrapping_add(1);
        // 6) 重复包。
        let dup_due = if self.cfg.dup_permille > 0
            && rand_below(&mut st.rng, PER_MILLE) < self.cfg.dup_permille
        {
            let extra_ns = dur_nanos(self.cfg.dup_extra).max(1);
            let dup_order = st.order;
            st.order = st.order.wrapping_add(1);
            let extra = 1 + rand_below(&mut st.rng, extra_ns);
            Some((due + Duration::from_nanos(extra), dup_order))
        } else {
            None
        };
        drop(st);

        let payload = Bytes::copy_from_slice(buf);
        let _ = self
            .wire_tx
            .send(Reverse((due, order, from, to, payload.clone())));
        if let Some((dup_due, dup_order)) = dup_due {
            SimCountersAtomic::bump(&self.stats.duplicated);
            let _ = self
                .wire_tx
                .send(Reverse((dup_due, dup_order, from, to, payload)));
        }
    }

    /// 投递到目的端 `DatagramRx`（不阻塞；通道满即丢）。
    fn deliver(&self, from: SocketAddr, to: SocketAddr, payload: Bytes) {
        let tx = {
            let map = self.endpoints.lock().unwrap();
            map.get(&to).cloned()
        };
        if let Some(tx) = tx {
            match tx.try_send((from, payload)) {
                Ok(()) => SimCountersAtomic::bump(&self.stats.delivered),
                // 对端会话已结束（run_conn 退出、DatagramRx 被 drop）后的迟到数据报：不算丢包。
                Err(mpsc::error::TrySendError::Closed(_)) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    SimCountersAtomic::bump(&self.stats.rx_drops);
                }
            }
        } else {
            SimCountersAtomic::bump(&self.stats.rx_drops);
        }
    }
}

/// wire 任务：按到期时刻顺序把在途数据报投出去（虚拟时钟下 `sleep_until` 自动推进）。
async fn wire_loop(inner: Arc<NetInner>, mut rx: mpsc::UnboundedReceiver<HeapItem>) {
    let mut heap: BinaryHeap<HeapItem> = BinaryHeap::new();
    loop {
        let next_due = heap.peek().map(|Reverse((due, _, _, _, _))| *due);
        if let Some(due) = next_due {
            if due <= Instant::now() {
                if let Some(Reverse((_, _, from, to, payload))) = heap.pop() {
                    inner.deliver(from, to, payload);
                }
                continue;
            }
        }
        let sleep = async {
            match next_due {
                Some(due) => tokio::time::sleep_until(due).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(sleep);
        tokio::select! {
            maybe = rx.recv() => match maybe {
                Some(item) => heap.push(item),
                None => break,
            },
            () = &mut sleep => {
                if let Some(Reverse((_, _, from, to, payload))) = heap.pop() {
                    inner.deliver(from, to, payload);
                }
            }
        }
    }
}

/// 受损网络模拟器句柄。
struct ImpairmentNet {
    inner: Arc<NetInner>,
}

impl ImpairmentNet {
    fn new(cfg: ImpairmentCfg) -> Self {
        let (wire_tx, wire_rx) = mpsc::unbounded_channel();
        let inner = Arc::new(NetInner {
            cfg,
            endpoints: StdMutex::new(HashMap::new()),
            wire_tx,
            state: StdMutex::new(NetState::new(cfg.seed)),
            stats: SimCountersAtomic::default(),
        });
        tokio::spawn(wire_loop(Arc::clone(&inner), wire_rx));
        Self { inner }
    }

    /// 注册一个端点：返回 `(发送端, 收包通道, 本端地址)`。
    fn endpoint(&self, addr: &str) -> (Arc<dyn DatagramSender>, DatagramRx, SocketAddr) {
        let local: SocketAddr = addr.parse().unwrap();
        let (tx, rx) = mpsc::channel(8192);
        self.inner.endpoints.lock().unwrap().insert(local, tx);
        let sender: Arc<dyn DatagramSender> = Arc::new(Endpoint {
            inner: Arc::clone(&self.inner),
            local,
        });
        (sender, rx, local)
    }

    fn counters(&self) -> SimCounters {
        self.inner.stats.load()
    }
}

/// 端点：实现 [`DatagramSender`]，把自己的地址当源地址交给模拟器转发。
struct Endpoint {
    inner: Arc<NetInner>,
    local: SocketAddr,
}

#[async_trait]
impl DatagramSender for Endpoint {
    async fn send_datagram(&self, buf: &[u8], target: SocketAddr) -> std::io::Result<usize> {
        self.inner.transmit(self.local, target, buf);
        Ok(buf.len())
    }
}

// ───────────────────────── 确定性载荷与分块写入 ─────────────────────────

/// 模拟视频帧大小不等的写模式：1–200 KB 交错（单位：字节）。
const CHUNK_PATTERN: [usize; 10] = [
    1536, 8_192, 45_000, 131_072, 204_800, 4_096, 999, 65_000, 200_000, 32_768,
];

/// 按绝对偏移与方向生成确定性字节（两个方向互相独立，能暴露串流/错位）。
fn pattern_byte(dir: u8, pos: usize) -> u8 {
    let p = u64::try_from(pos).unwrap_or(u64::MAX);
    let mut x =
        p.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ u64::from(dir).wrapping_mul(0xD1B5_4A32_D192_ED03);
    x = (x ^ (x >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 32;
    u8::try_from(x & 0xFF).unwrap_or(0) ^ dir.wrapping_mul(0x5A)
}

fn fill_pattern(buf: &mut [u8], dir: u8, offset: usize) {
    for (i, byte) in buf.iter_mut().enumerate() {
        *byte = pattern_byte(dir, offset + i);
    }
}

// ───────────────────────── 场景执行与汇总 ─────────────────────────

const CONN_ID: u64 = 0xABCD_1234_5678_9ABC;
const ADDR_A: &str = "10.0.0.1:1111";
const ADDR_B: &str = "10.0.0.2:2222";
const HANDSHAKE_BUDGET: Duration = Duration::from_secs(30);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(120);

/// 传输方向：`OneWay` 只 A→B；`Both` 双向并发。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkMode {
    OneWay,
    Both,
}

/// 当前场景矩阵使用的方向模式：双向并发（A→B 与 B→A 同时灌数据）。
///
/// 也可切到 `LinkMode::OneWay` 做单向对照；`assert_common` 与各场景阈值对两种模式都成立。
const MATRIX_MODE: LinkMode = LinkMode::Both;

/// 一个方向的传输结果。
#[derive(Clone, Copy, Debug)]
struct DirStat {
    bytes: usize,
    /// 从开始写入到读完 EOF（含 FIN 往返）的虚拟耗时。
    elapsed: Duration,
}

/// 一个场景的完整观测结果。
struct ScenarioOutcome {
    name: &'static str,
    mode: LinkMode,
    handshake: Duration,
    a2b: DirStat,
    b2a: DirStat,
    transfer_elapsed: Duration,
    snap_a: ReliableSnapshot,
    snap_b: ReliableSnapshot,
    sim: SimCounters,
}

impl ScenarioOutcome {
    /// 简洁汇总行（`--nocapture` 可见）：场景名、字节数、耗时、有效吞吐、重传/RTO 计数。
    fn print(&self) {
        let total_bytes = self.total_bytes();
        let kbps = throughput_bps(total_bytes, self.transfer_elapsed) / 1000;
        let hs_ms = self.handshake.as_millis();
        let ab_ms = self.a2b.elapsed.as_millis();
        let ba_ms = self.b2a.elapsed.as_millis();
        let mode_tag = match self.mode {
            LinkMode::OneWay => "one-way A->B",
            LinkMode::Both => "bidir",
        };
        let (sa, sb, sim) = (self.snap_a, self.snap_b, self.sim);
        println!(
            "[impair] {name} [{mode_tag}] | hs={hs_ms}ms | A->B={ab_bytes}B/{ab_ms}ms \
             B->A={ba_bytes}B/{ba_ms}ms | thr={kbps}kbps | A(send) sent={a_sent} rto={a_rto} \
             fast={a_fast} | B(send) sent={b_sent} rto={b_rto} fast={b_fast} | rx ooo \
             A={a_ooo}/B={b_ooo} dup A={a_dup}/B={b_dup} | sim out={s_out} drop={s_drop} \
             burst={s_burst} qdrop={s_qdrop} reord={s_reord} dup={s_dup} rxdrop={s_rxdrop}",
            name = self.name,
            ab_bytes = self.a2b.bytes,
            ba_bytes = self.b2a.bytes,
            a_sent = sa.sent_segments,
            a_rto = sa.rto_timeouts,
            a_fast = sa.fast_retransmits,
            a_ooo = sa.out_of_order_segments,
            a_dup = sa.duplicate_segments,
            b_sent = sb.sent_segments,
            b_rto = sb.rto_timeouts,
            b_fast = sb.fast_retransmits,
            b_ooo = sb.out_of_order_segments,
            b_dup = sb.duplicate_segments,
            s_out = sim.outbound,
            s_drop = sim.loss_drops + sim.burst_drops,
            s_burst = sim.burst_drops,
            s_qdrop = sim.queue_drops,
            s_reord = sim.reordered,
            s_dup = sim.duplicated,
            s_rxdrop = sim.rx_drops,
        );
    }

    /// 本场景实际传输的总字节数（A→B + B→A）。
    fn total_bytes(&self) -> usize {
        self.a2b.bytes + self.b2a.bytes
    }

    /// 两个方向合计的发送端重传计数（RTO + 快速重传；TLP 不对外暴露）。
    fn retransmits(&self) -> u64 {
        self.snap_a.rto_timeouts
            + self.snap_a.fast_retransmits
            + self.snap_b.rto_timeouts
            + self.snap_b.fast_retransmits
    }

    /// 两个方向合计的接收侧乱序段数。
    fn out_of_order(&self) -> u64 {
        self.snap_a.out_of_order_segments + self.snap_b.out_of_order_segments
    }

    /// 两个方向合计的接收侧重复段数。
    fn duplicate_segments(&self) -> u64 {
        self.snap_a.duplicate_segments + self.snap_b.duplicate_segments
    }

    /// 有效吞吐（bit/s）。
    fn throughput(&self) -> u64 {
        throughput_bps(self.total_bytes(), self.transfer_elapsed)
    }
}

/// 有效吞吐（bit/s），纯整数运算避免浮点精度 lint。
fn throughput_bps(bytes: usize, elapsed: Duration) -> u64 {
    let bits = u128::from(u64::try_from(bytes).unwrap_or(u64::MAX)) * 8;
    let nanos = u128::from(u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)).max(1);
    let bps = bits * 1_000_000_000u128 / nanos;
    u64::try_from(bps).unwrap_or(u64::MAX)
}

/// 场景入口：建网 → 握手 → 按方向模式灌数据 + 逐字节校验 → 采集指标。
async fn run_scenario(
    name: &'static str,
    cfg: &ImpairmentCfg,
    bytes_per_dir: usize,
    mode: LinkMode,
) -> Result<ScenarioOutcome, String> {
    let net = ImpairmentNet::new(*cfg);
    let (link_a, rx_a, _addr_a) = net.endpoint(ADDR_A);
    let (link_b, rx_b, addr_b) = net.endpoint(ADDR_B);

    let hs_start = Instant::now();
    let peers = [addr_b];
    let a = connect_multi(
        link_a,
        CONN_ID,
        rx_a,
        &peers,
        HANDSHAKE_BUDGET,
        DUPLEX_CAPACITY,
    );
    let b = accept_with_capacity(link_b, CONN_ID, rx_b, HANDSHAKE_BUDGET, DUPLEX_CAPACITY);
    let (ra, rb) = tokio::join!(a, b);
    let ra = ra.map_err(|e| format!("主动方握手失败: {e}"))?;
    let rb = rb.map_err(|e| format!("被动方握手失败: {e}"))?;
    let handshake = hs_start.elapsed();

    let ReliableStream {
        stream: stream_a,
        metrics: metrics_a,
    } = ra;
    let ReliableStream {
        stream: stream_b,
        metrics: metrics_b,
    } = rb;

    let timeout_secs = TRANSFER_TIMEOUT.as_secs();
    let result = tokio::time::timeout(
        TRANSFER_TIMEOUT,
        transfer(stream_a, stream_b, bytes_per_dir, mode),
    )
    .await
    .map_err(|_| format!("传输超时：{timeout_secs}s 虚拟时钟内未完成"))?;

    // 让收尾的 ACK / FIN 与指标同步再落地（虚拟时钟，代价可忽略）。
    tokio::time::sleep(Duration::from_millis(200)).await;

    let snap_a = metrics_a.snapshot();
    let snap_b = metrics_b.snapshot();
    let sim = net.counters();
    let dirs = result
        .map_err(|e| format!("{e}\n  snap_a={snap_a:?}\n  snap_b={snap_b:?}\n  sim={sim:?}"))?;
    Ok(ScenarioOutcome {
        name,
        mode,
        handshake,
        a2b: dirs.a2b,
        b2a: dirs.b2a,
        transfer_elapsed: dirs.a2b.elapsed.max(dirs.b2a.elapsed),
        snap_a,
        snap_b,
        sim,
    })
}

struct Dirs {
    a2b: DirStat,
    b2a: DirStat,
}

/// 按方向模式传输：每个方向一个写任务（按变长 chunk 灌入）→ `shutdown`，一个读任务校验到 EOF。
async fn transfer(
    stream_a: DuplexStream,
    stream_b: DuplexStream,
    bytes_per_dir: usize,
    mode: LinkMode,
) -> Result<Dirs, String> {
    let (read_a, write_a) = tokio::io::split(stream_a);
    let (read_b, write_b) = tokio::io::split(stream_b);
    let start = Instant::now();
    let w_ab = tokio::spawn(write_direction(write_a, 0, bytes_per_dir));
    let r_ab = tokio::spawn(read_direction(read_b, 0, bytes_per_dir, start));
    match mode {
        LinkMode::OneWay => {
            // 单向：保留 B 的写半端 / A 的读半端（不 shutdown、不 drop），避免反向 FIN 干扰。
            let _keep = (read_a, write_b);
            flatten(w_ab.await, "A->B 写")?;
            let dir_ab = flatten(r_ab.await, "A->B 读")?;
            Ok(Dirs {
                a2b: dir_ab,
                b2a: DirStat {
                    bytes: 0,
                    elapsed: Duration::ZERO,
                },
            })
        }
        LinkMode::Both => {
            let w_ba = tokio::spawn(write_direction(write_b, 1, bytes_per_dir));
            let r_ba = tokio::spawn(read_direction(read_a, 1, bytes_per_dir, start));
            let (w_ab, r_ab, w_ba, r_ba) = tokio::join!(w_ab, r_ab, w_ba, r_ba);
            flatten(w_ab, "A->B 写")?;
            let dir_ab = flatten(r_ab, "A->B 读")?;
            flatten(w_ba, "B->A 写")?;
            let dir_ba = flatten(r_ba, "B->A 读")?;
            Ok(Dirs {
                a2b: dir_ab,
                b2a: dir_ba,
            })
        }
    }
}

fn flatten<T>(
    res: Result<Result<T, String>, tokio::task::JoinError>,
    what: &str,
) -> Result<T, String> {
    match res {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(format!("{what}: {e}")),
        Err(e) => Err(format!("{what} 任务异常: {e}")),
    }
}

async fn write_direction(
    mut writer: WriteHalf<DuplexStream>,
    dir: u8,
    total: usize,
) -> Result<(), String> {
    let mut buf = Vec::new();
    let mut offset = 0usize;
    let mut chunk_idx = 0usize;
    while offset < total {
        let want = CHUNK_PATTERN[chunk_idx % CHUNK_PATTERN.len()];
        let chunk = want.min(total - offset);
        buf.resize(chunk, 0);
        fill_pattern(&mut buf, dir, offset);
        writer
            .write_all(&buf)
            .await
            .map_err(|e| format!("dir={dir} write_all 失败 @offset={offset}: {e}"))?;
        offset += chunk;
        chunk_idx += 1;
    }
    writer
        .shutdown()
        .await
        .map_err(|e| format!("dir={dir} shutdown 失败: {e}"))?;
    Ok(())
}

async fn read_direction(
    mut reader: ReadHalf<DuplexStream>,
    dir: u8,
    total: usize,
    start: Instant,
) -> Result<DirStat, String> {
    let mut buf = vec![0u8; 32 * 1024];
    let mut expected = vec![0u8; 32 * 1024];
    let mut got = 0usize;
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| format!("dir={dir} read 失败 @offset={got}: {e}"))?;
        if n == 0 {
            break;
        }
        if got + n > total {
            return Err(format!(
                "dir={dir} 收到超过预期的字节数: got={got} + n={n} > total={total}"
            ));
        }
        fill_pattern(&mut expected[..n], dir, got);
        if buf[..n] != expected[..n] {
            let first = buf[..n]
                .iter()
                .zip(&expected[..n])
                .position(|(a, b)| a != b)
                .unwrap_or(0);
            return Err(format!(
                "dir={dir} 字节不一致 @offset={}: 期望 {:#04x} 实得 {:#04x}",
                got + first,
                expected[first],
                buf[first]
            ));
        }
        got += n;
    }
    if got != total {
        return Err(format!(
            "dir={dir} EOF 时字节数不符: got={got}, total={total}"
        ));
    }
    Ok(DirStat {
        bytes: got,
        elapsed: start.elapsed(),
    })
}

/// 通用不变量：逐字节一致隐含在 `run_scenario` 成功返回中；这里再钉 MTU 与样本量。
fn assert_common(outcome: &ScenarioOutcome, bytes_per_dir: usize) {
    assert_eq!(outcome.sim.oversize, 0, "不得有超过 MTU 预算的数据报");
    assert_eq!(outcome.sim.rx_drops, 0, "模拟器投递不得因通道满而丢包");
    assert_eq!(outcome.a2b.bytes, bytes_per_dir, "A->B 字节数必须完整");
    let min_segments = u64::try_from(bytes_per_dir / MAX_PAYLOAD).unwrap_or(u64::MAX);
    match outcome.mode {
        LinkMode::OneWay => {
            assert_eq!(outcome.b2a.bytes, 0, "单向模式 B->A 应为 0 字节");
            assert_eq!(outcome.snap_b.sent_segments, 0, "单向模式 B 不应发数据段");
            assert!(
                outcome.snap_a.sent_segments >= min_segments,
                "发送数据段数不应少于 {min_segments}，实得 {}",
                outcome.snap_a.sent_segments
            );
        }
        LinkMode::Both => {
            assert_eq!(outcome.b2a.bytes, bytes_per_dir, "B->A 字节数必须完整");
            assert!(
                outcome.snap_a.sent_segments >= min_segments
                    && outcome.snap_b.sent_segments >= min_segments,
                "发送数据段数不应少于 {min_segments}，实得 A={} B={}",
                outcome.snap_a.sent_segments,
                outcome.snap_b.sent_segments
            );
        }
    }
}

const KIB: usize = 1024;
const MIB: usize = 1024 * 1024;

// ───────────────────────── 场景矩阵 ─────────────────────────

/// 场景 1：干净局域网（1 ms 单向、0 丢包、0 抖动）——基线，必须零重传/零乱序/零重复。
///
/// 实测（双向 512 KiB/方向）：约 18 ms、聚合约 466 Mbps（`gap = srtt / cwnd_segs` 小于 1 ms
/// 时不做 pacing，整窗突发；若 pacing 未被 1 ms 门限挡住，这里会退化到 ~9 Mbps 量级）。
#[tokio::test(start_paused = true)]
async fn clean_lan() {
    let cfg = ImpairmentCfg::base(0xC1EA_0001);
    let bytes = 512 * KIB;
    let out = run_scenario("clean_lan", &cfg, bytes, MATRIX_MODE)
        .await
        .expect("clean LAN 应完成且逐字节一致");
    out.print();
    assert_common(&out, bytes);

    assert_eq!(
        out.sim.loss_drops + out.sim.burst_drops + out.sim.queue_drops,
        0
    );
    assert_eq!(out.retransmits(), 0, "干净链路不应有 RTO/快速重传");
    assert_eq!(out.out_of_order(), 0, "干净链路不应有乱序段");
    assert_eq!(out.duplicate_segments(), 0, "干净链路不应有重复段");
    assert!(
        out.transfer_elapsed <= Duration::from_secs(2),
        "clean LAN 512 KiB 应在 2s（虚拟）内完成，实得 {:?}",
        out.transfer_elapsed
    );
    let thr = out.throughput();
    assert!(
        thr >= 50_000_000,
        "clean LAN 有效吞吐应 ≥ 50 Mbps（实测约 466 Mbps，防 pacing 粒度退化），实得 {thr} bps"
    );
}

/// 场景 2：广域网（30 ms 单向、5 ms 抖动、0.2% 随机丢包）——高 RTT + 偶发丢包。
#[tokio::test(start_paused = true)]
async fn wan_loss_jitter() {
    let cfg = ImpairmentCfg {
        delay: Duration::from_millis(30),
        jitter: Duration::from_millis(5),
        loss_permille: 2, // 0.2%
        ..ImpairmentCfg::base(0x00A1_0002)
    };
    let bytes = 512 * KIB;
    let out = run_scenario("wan", &cfg, bytes, MATRIX_MODE)
        .await
        .expect("WAN 应完成且逐字节一致");
    out.print();
    assert_common(&out, bytes);

    assert!(
        out.sim.loss_drops >= 1,
        "WAN 0.2% 丢包应至少命中一次（种子确定性），实得 {}",
        out.sim.loss_drops
    );
    assert_eq!(out.sim.burst_drops + out.sim.queue_drops, 0);
    assert!(
        out.retransmits() <= 80,
        "WAN 偶发丢包的重传次数应有界（≤ 80），实得 {}",
        out.retransmits()
    );
    assert!(
        out.transfer_elapsed <= Duration::from_secs(8),
        "WAN 512 KiB 应在 8s（虚拟）内完成，实得 {:?}",
        out.transfer_elapsed
    );
    let thr = out.throughput();
    assert!(thr >= 400_000, "WAN 有效吞吐应 ≥ 400 kbps，实得 {thr} bps");
}

/// 场景 3：5% 随机丢包（20 ms 单向、1 ms 抖动）。
#[tokio::test(start_paused = true)]
async fn random_loss_5pct() {
    let cfg = ImpairmentCfg {
        delay: Duration::from_millis(20),
        jitter: Duration::from_millis(1),
        loss_permille: 50, // 5%
        ..ImpairmentCfg::base(0x0050_0003)
    };
    let bytes = 256 * KIB;
    let out = run_scenario("loss_5pct", &cfg, bytes, MATRIX_MODE)
        .await
        .expect("5% 丢包场景应完成且逐字节一致");
    out.print();
    assert_common(&out, bytes);

    assert!(
        out.sim.loss_drops >= 10,
        "5% 丢包应有可观命中数（≥ 10），实得 {}",
        out.sim.loss_drops
    );
    assert!(
        out.retransmits() >= 1,
        "有丢包就应有可观测的 RTO/快速重传，实得 {}",
        out.retransmits()
    );
    assert!(
        out.transfer_elapsed <= Duration::from_secs(10),
        "5% 丢包 256 KiB 应在 10s（虚拟）内完成，实得 {:?}",
        out.transfer_elapsed
    );
    let thr = out.throughput();
    assert!(
        thr >= 250_000,
        "5% 丢包有效吞吐应 ≥ 250 kbps，实得 {thr} bps"
    );
}

/// 场景 4：10% 丢包 + 5% 乱序 + 2% 重复（20 ms 单向、2 ms 抖动）。
#[tokio::test(start_paused = true)]
async fn loss_reorder_dup_mix() {
    let cfg = ImpairmentCfg {
        delay: Duration::from_millis(20),
        jitter: Duration::from_millis(2),
        loss_permille: 100,   // 10%
        reorder_permille: 50, // 5%
        reorder_extra: Duration::from_millis(12),
        dup_permille: 20, // 2%
        dup_extra: Duration::from_millis(10),
        ..ImpairmentCfg::base(0x0BAD_0004)
    };
    let bytes = 256 * KIB;
    let out = run_scenario("loss_reorder_dup", &cfg, bytes, MATRIX_MODE)
        .await
        .expect("混合受损场景应完成且逐字节一致");
    out.print();
    assert_common(&out, bytes);

    assert!(
        out.sim.loss_drops >= 10,
        "10% 丢包应有可观命中数，实得 {}",
        out.sim.loss_drops
    );
    assert!(
        out.sim.reordered >= 1 && out.sim.duplicated >= 1,
        "乱序/重复应被施加：reord={} dup={}",
        out.sim.reordered,
        out.sim.duplicated
    );
    assert!(
        out.out_of_order() >= 1,
        "接收侧应观测到乱序段，实得 {}",
        out.out_of_order()
    );
    assert!(
        out.duplicate_segments() >= 1,
        "接收侧应观测到重复段，实得 {}",
        out.duplicate_segments()
    );
    assert!(
        out.retransmits() >= 1,
        "有丢包就应有可观测的 RTO/快速重传，实得 {}",
        out.retransmits()
    );
    assert!(
        out.transfer_elapsed <= Duration::from_secs(15),
        "混合受损 256 KiB 应在 15s（虚拟）内完成，实得 {:?}",
        out.transfer_elapsed
    );
    let thr = out.throughput();
    assert!(
        thr >= 150_000,
        "混合受损有效吞吐应 ≥ 150 kbps，实得 {thr} bps"
    );
}

/// 场景 5：突发丢包——固定周期 100 ms 全丢、周期 5 s（首窗自 t=0 起，含握手 SYN），
/// 2 Mbps / 64 KiB 队列、2 MiB 持续发送（约 20 s 虚拟时间），跨越 t=5/10/15 s 多次突发。
#[tokio::test(start_paused = true)]
async fn periodic_burst_outage() {
    let cfg = ImpairmentCfg {
        delay: Duration::from_millis(30),
        jitter: Duration::from_millis(3),
        burst: Some(BurstCfg::Periodic {
            period: Duration::from_secs(5),
            burst_len: Duration::from_millis(100),
        }),
        bandwidth_bps: Some(2_000_000),
        queue_limit_bytes: 64 * KIB,
        ..ImpairmentCfg::base(0xB005_0005)
    };
    let bytes = 2 * MIB;
    let out = run_scenario("burst_100ms_5s", &cfg, bytes, MATRIX_MODE)
        .await
        .expect("周期突发场景应完成且逐字节一致");
    out.print();
    assert_common(&out, bytes);

    // 首窗（t=0..100ms）丢掉握手 SYN；t=5/10/15 s 的突发应丢到在途数据。
    assert!(
        out.sim.burst_drops >= 5,
        "周期突发应命中多次（含握手期与在途数据），实得 {}",
        out.sim.burst_drops
    );
    assert!(
        out.retransmits() >= 1,
        "突发全丢后应有可观测的重传，实得 {}",
        out.retransmits()
    );
    // 实测 26–32 s 虚拟（tokio `select!` 随机分支使虚拟时序有约 ±20% 抖动）。
    assert!(
        out.transfer_elapsed <= Duration::from_secs(60),
        "突发场景 2 MiB 应在 60s（虚拟）内完成，实得 {:?}",
        out.transfer_elapsed
    );
    let thr = out.throughput();
    assert!(
        thr >= 300_000,
        "2 Mbps 链路叠周期突发后有效吞吐仍应 ≥ 300 kbps，实得 {thr} bps"
    );
}

/// 场景 6：带宽受限——2 Mbps 上限、64 KiB 队列（溢出尾丢），发送端试图灌满 1 MiB。
#[tokio::test(start_paused = true)]
async fn bandwidth_capped_queue() {
    let cfg = ImpairmentCfg {
        delay: Duration::from_millis(10),
        jitter: Duration::from_millis(1),
        bandwidth_bps: Some(2_000_000),
        queue_limit_bytes: 64 * KIB,
        ..ImpairmentCfg::base(0xB4D0_0006)
    };
    let bytes = MIB;
    let out = run_scenario("bw_2mbps_1mib", &cfg, bytes, MATRIX_MODE)
        .await
        .expect("带宽受限场景应完成且逐字节一致");
    out.print();
    assert_common(&out, bytes);

    // 理论最短：1 MiB / 2 Mbps ≈ 4.19 s。
    assert!(
        out.transfer_elapsed >= Duration::from_secs(4),
        "2 Mbps 上限下 1 MiB 不可能早于 4s（虚拟）完成，实得 {:?}",
        out.transfer_elapsed
    );
    assert!(
        out.transfer_elapsed <= Duration::from_secs(18),
        "2 Mbps 上限下 1 MiB 应在 18s（虚拟）内完成，实得 {:?}",
        out.transfer_elapsed
    );
    let thr = out.throughput();
    // 上限确实生效：有效吞吐不应超过 2 Mbps × 方向数（留 10% 头/计时余量）。
    let cap_bps = match out.mode {
        LinkMode::OneWay => 2_200_000,
        LinkMode::Both => 4_400_000,
    };
    assert!(
        thr <= cap_bps,
        "有效吞吐不应突破链路上限 {cap_bps} bps，实得 {thr} bps"
    );
    let floor_bps = match out.mode {
        LinkMode::OneWay => 600_000,
        LinkMode::Both => 900_000,
    };
    assert!(
        thr >= floor_bps,
        "有效吞吐应接近 2 Mbps 上限（≥ {floor_bps} bps），实得 {thr} bps"
    );
    if out.sim.queue_drops > 0 {
        // 队列溢出尾丢被可靠层恢复后仍应逐字节一致（`run_scenario` 已校验）。
        assert!(out.retransmits() >= 1, "有队列尾丢就应有重传");
    }
}

/// 对照：单向模式（仅 A→B，`LinkMode::OneWay`）——clean LAN 上同样零重传/零乱序/零重复。
#[tokio::test(start_paused = true)]
async fn one_way_control_clean_lan() {
    let cfg = ImpairmentCfg::base(0xC1EA_0001);
    let bytes = 256 * KIB;
    let out = run_scenario("clean_lan_oneway", &cfg, bytes, LinkMode::OneWay)
        .await
        .expect("单向 clean LAN 应完成且逐字节一致");
    out.print();
    assert_common(&out, bytes);
    assert_eq!(out.retransmits(), 0, "干净单向链路不应有 RTO/快速重传");
    assert_eq!(out.out_of_order(), 0, "干净单向链路不应有乱序段");
    assert_eq!(out.duplicate_segments(), 0, "干净单向链路不应有重复段");
    let thr = out.throughput();
    assert!(
        thr >= 20_000_000,
        "单向 clean LAN 有效吞吐应 ≥ 20 Mbps（实测 300+ Mbps），实得 {thr} bps"
    );
}

// ───────────────────────── 模拟器自检 ─────────────────────────

/// 模拟器自检 1：带宽上限 + 队列上限（尾丢）按包长串行化。
#[tokio::test(start_paused = true)]
async fn sim_bandwidth_queue_tail_drops() {
    // 80 kbps → 1200 B 包串行化 ≈ 122.7 ms；队列 2000 B 只能容下 1 包。
    let cfg = ImpairmentCfg {
        delay: Duration::ZERO,
        bandwidth_bps: Some(80_000),
        queue_limit_bytes: 2000,
        ..ImpairmentCfg::base(0x51A0_0001)
    };
    let net = ImpairmentNet::new(cfg);
    let (link_a, _rx_a, addr_a) = net.endpoint(ADDR_A);
    let (_link_b, mut rx_b, addr_b) = net.endpoint(ADDR_B);
    for _ in 0..5 {
        link_a.send_datagram(&[7u8; 1200], addr_b).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let c = net.counters();
    assert_eq!(c.outbound, 5);
    assert_eq!(
        c.queue_drops, 4,
        "队列 2000 B、包 1200 B：仅首包入队，其余尾丢"
    );
    assert_eq!(c.delivered, 0, "50ms < 122.7ms 串行化时长，尚未到达");
    tokio::time::sleep(Duration::from_millis(150)).await;
    let got = rx_b.try_recv().expect("首包应在串行化结束后投递");
    assert_eq!((got.0, got.1.len()), (addr_a, 1200));
    assert!(rx_b.try_recv().is_err(), "其余 4 包已尾丢");
    assert_eq!(net.counters().delivered, 1);
}

/// 模拟器自检 2：固定周期突发窗口内的数据报全丢，窗口外正常投递。
#[tokio::test(start_paused = true)]
async fn sim_periodic_burst_window() {
    let cfg = ImpairmentCfg {
        delay: Duration::from_millis(1),
        burst: Some(BurstCfg::Periodic {
            period: Duration::from_millis(100),
            burst_len: Duration::from_millis(20),
        }),
        ..ImpairmentCfg::base(0x51A0_0002)
    };
    let net = ImpairmentNet::new(cfg);
    let (link_a, _rx_a, _addr_a) = net.endpoint(ADDR_A);
    let (_link_b, mut rx_b, addr_b) = net.endpoint(ADDR_B);
    link_a.send_datagram(&[1u8; 64], addr_b).await.unwrap(); // t≈0，落在 [0,20ms)
    tokio::time::sleep(Duration::from_millis(50)).await;
    link_a.send_datagram(&[2u8; 64], addr_b).await.unwrap(); // t≈50ms，窗口外
    tokio::time::sleep(Duration::from_millis(10)).await;
    let c = net.counters();
    assert_eq!(c.burst_drops, 1);
    assert_eq!(c.delivered, 1);
    let got = rx_b.try_recv().expect("窗口外的包应投递");
    assert_eq!(got.1.as_ref(), &[2u8; 64]);
}

/// 模拟器自检 3：Gilbert–Elliott 坏态造成连续丢包簇（不是独立均匀丢包）。
#[tokio::test(start_paused = true)]
async fn sim_gilbert_elliott_burst() {
    let cfg = ImpairmentCfg {
        delay: Duration::ZERO,
        burst: Some(BurstCfg::GilbertElliott {
            mean_good: Duration::from_millis(200),
            mean_bad: Duration::from_millis(100),
            bad_loss_permille: PER_MILLE,
        }),
        ..ImpairmentCfg::base(0x51A0_0003)
    };
    let net = ImpairmentNet::new(cfg);
    let (link_a, _rx_a, _addr_a) = net.endpoint(ADDR_A);
    let (_link_b, _rx_b, addr_b) = net.endpoint(ADDR_B);
    // 每 2 ms 发 1 包，共 1 s（500 包）；GE 坏态应产出若干连续丢包簇。
    for _ in 0..100 {
        for _ in 0..5 {
            link_a.send_datagram(&[0u8; 32], addr_b).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
    let c = net.counters();
    assert_eq!(c.outbound, 500);
    assert_eq!(c.outbound, c.delivered + c.burst_drops);
    // 200ms 好 / 100ms 坏 → 约 1/3 时间在坏态；给宽松区间（10%..70%）。
    assert!(
        (50..=350).contains(&c.burst_drops),
        "GE 坏态丢包占比应合理（10%..70%），实得 {}/{}",
        c.burst_drops,
        c.outbound
    );
}
