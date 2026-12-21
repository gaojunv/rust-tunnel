//! 最小 TCP 式 ARQ over datagrams：把无序/丢包/重复的 UDP 数据报变成一条可靠字节流。
//!
//! 跨 NAT 直连走 UDP 打洞，而 UDP 无序、可能丢包、可能重复。本模块把它收敛成一条
//! `AsyncRead + AsyncWrite` 的字节流，直接塞进 [`crate::transport::BoxDuplex`]。
//!
//! # 为什么可靠层**不需要**保留 write 边界
//!
//! 会话帧自带 `u32` 长度前缀，且 AEAD 是**逐帧**的（不是流式）——帧边界由长度前缀恢复
//! （见 [`crate::session`]）。因此可靠层只要提供「**纯字节流**」，写边界如何切分对上层完全
//! 透明。这是整个方案能收敛的前提，也意味着本模块**不做任何消息定界**。
//!
//! # 背压是自动的
//!
//! 本模块返回 [`tokio::io::DuplexStream`]：协议任务在内部 spawn，应用侧拿到另一半。应用不读
//! → 协议任务写不动 → 停止确认 → 对端接收窗口填满 → 对端停发。**内存上界因此与对端行为
//! 无关**（乱序缓冲硬上界 [`MAX_RECV_WINDOW`] 段、发送缓冲硬上界 [`SEND_BUFFER_LIMIT`] 字节）。
//!
//! 窗口取 1024 段（≈1.23 MB 在途）：高 RTT 链路下旧 256 段窗口（≈307 KB）把吞吐天花板
//! 卡在「200 ms ≈ 12.3 Mbps、400 ms ≈ 6.1 Mbps」；1024 段把同一 RTT 下的上限抬到
//! 「200 ms ≈ 49 Mbps、400 ms ≈ 24.6 Mbps」，不再成为应用层码率闭环（[`crate::qos`]）的
//! 天花板。窗口只是**允许**的在途量，实际发送节奏仍由 `cwnd`（保守地板）与应用层 QoS 决定。
//!
//! # 不与 `qos.rs` 抢方向盘（**重要**）
//!
//! 应用层码率闭环（[`crate::qos`]）已经是这条数据面的**主拥塞控制**。本模块的 `cwnd` / RTO
//! 只做**保守地板**：默认编码宽度 ≤ 1920、CBR 码率由 QoS 调，传输层只需保证「丢包时退让、
//! 不把链路打死」。因此这里的 `cwnd` 初值小、RTO 下限低，绝不试图去「探测带宽」——那是 QoS
//! 的活。传输层只负责**可靠性**（不丢、不乱、不重）。
//!
//! # 尾部丢包探测（TLP）
//!
//! 一帧的**最后一个段**丢失时不会产生 3 个重复 ACK（后面没有段能让对端「用乱序反证空洞」），
//! 快速重传因此永远不触发，整帧只能等满 RTO。视频帧大小通常只有几段，这个场景极其常见，
//! 而 RTO 正好是交互延迟预算的全部。
//!
//! 所以另起一个**尾部**计时器：最近一次「发出新数据 / 确认前进」之后超过
//! `max(1.5 × SRTT, 15ms)` 仍有未确认段，就重传**最后一个**未确认段（[`Conn::tail_probe`]）。
//! 它不改段格式、不增加新数据、不动 `cwnd`、不计入 `consecutive_timeouts`——只是给尾部
//! 一次额外的机会。每个 `send_base` 最多探测一次：之后交给 RTO，避免「探测副本也丢了」时
//! 每 1.5 RTT 打一个包、永远判不出链路死亡。RTO / 快速重传都会先取消它，绝不对同一段发两遍。
//!
//! # 实时性相关的四处调整（不改段格式）
//!
//! - **延迟确认 5 ms / 每 2 段**：单段按序到达最多拖 5 ms 就 ACK；乱序/重复/零窗口探测仍
//!   立即 ACK。实时视频流不再为每个孤立的帧尾等 50 ms。
//! - **自适应 RTO 地板**：`rto_floor = clamp(2 × SRTT, 30 ms, 200 ms)`（SRTT 未知时仍以
//!   200 ms 兜底），`rto = (SRTT + 4 × RTTVAR).clamp(rto_floor, 2 s)`。低 RTT 链路上单次
//!   丢包恢复不再被 200 ms 卡死；高 RTT 链路的行为与旧版一致（floor 封顶 200 ms）。
//! - **SACK 空洞快速重传**：`ack_bits` 显示「更高段已到、`send_base` 未到」时不等 3 个重复
//!   ACK，立即重传最低空洞段；每个 `send_base` 至多一次，与 3-dup-ack / RTO / TLP 共用
//!   同一个去重闸门，拥塞语义同普通快速重传（不按 RTO 处理）。
//! - **段级 pacing**：SRTT 已知时按 `gap = SRTT / max(cwnd 段数, 1)` 间隔发新数据段
//!   （一个 SRTT 放行一个 cwnd，吞吐不变、突发摊平）；重传 / TLP / ACK 不受 pace 约束。
//!
//! # 段序号
//!
//! `SYN` 占 seq 0，**数据从 seq 1 开始**（两个方向各自独立）。ISN 恒为 0——`conn_id`
//! （[`crate::punch::conn_id_from_token`]，由一次性 token 派生）已经保证旧报文不会串进新会话，
//! 不需要随机 ISN。

use crate::error::{RemoteError, RemoteResult};
use async_trait::async_trait;
use bytes::{Buf, Bytes, BytesMut};
use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::debug;

/// 段头 magic（`b"RTP1"`）。
pub(crate) const MAGIC: [u8; 4] = *b"RTP1";

/// 段头长度（**字节布局冻结**，见 [`SegmentHeader`]）。
pub(crate) const SEGMENT_HEADER_LEN: usize = 27;

/// 载荷上限。
///
/// `27 + 1200 = 1227 ≤ 1232`（IPv6 最小 MTU 1500 − 40 IPv6 头 − 8 UDP 头 − 余量），
/// 即**任何情况下都不触发 IP 分片**。这个数是反推出来的，不是随手取的。
pub(crate) const MAX_PAYLOAD: usize = 1200;

/// SYN 重发间隔。
pub(crate) const PROBE_INTERVAL: Duration = Duration::from_millis(250);

/// 接收窗口上限（段）：乱序缓冲 + 待交付缓冲的硬上界。
///
/// 1024 段 × 1200 B ≈ **1.23 MB** 在途上限（`recv_ooo` 与 `recv_deliver` 的条目数合计不得超过
/// 它，因此每方向接收侧内存硬上界约 1.23 MB + 少量 `Bytes`/容器开销）。旧值 256 段（≈307 KB）
/// 在 200 ms / 400 ms RTT 下把发送方吞吐硬卡在约 12.3 / 6.1 Mbps，与 QoS 高码率档位不匹配；
/// 1024 段把同一 RTT 下的窗口天花板抬到约 49 / 24.6 Mbps（`1024 × 1200 × 8 / RTT`）。窗口
/// 只是**允许**的在途量，实际发送节奏仍由 `cwnd`（保守地板）与应用层 QoS 决定。
const MAX_RECV_WINDOW: usize = 1024;

/// 拥塞窗口初值（段）。
const INITIAL_CWND_SEGMENTS: usize = 10;

/// 拥塞窗口激进地板（字节）——「连续超时 / 排队拥塞」时 RTO 退回的旧语义下限（2 段）。
///
/// 随机丢包（首次 RTO 且无 RTT 抬升证据）不用这个地板，见 [`MIN_CWND_FLOOR_BYTES`]；
/// 这里同时继续充当 `grow_cwnd` 上限余量与快速重传的 `ssthresh` 下限。
const MIN_CWND_BYTES: usize = 2 * MAX_PAYLOAD;

/// 随机丢包下 RTO 保守减窗的地板（段）。
///
/// 旧实现每次 RTO 都把 `cwnd` 打到 2 段（≈2.4 KB），之后只能靠 ACK 时钟慢启动慢慢爬回，
/// Wi-Fi 随机丢包下吞吐要好几秒才恢复。首次 RTO 且没有排队拥塞证据时改为只减半、且不低于
/// 4 段，既给丢包让路又不把在途量打空。
const MIN_CWND_FLOOR_SEGMENTS: usize = 4;

/// 随机丢包下 RTO 保守减窗的地板（字节）。
const MIN_CWND_FLOOR_BYTES: usize = MIN_CWND_FLOOR_SEGMENTS * MAX_PAYLOAD;

/// 「RTT 明显抬升（排队拥塞）」的判定倍数：`SRTT > min_rtt × 1.5`。
///
/// 比值本身不足以判定：亚毫秒级 `min_rtt`（同机/局域网）上延迟确认（[`DELAYED_ACK`]）或
/// 调度抖动就能让比值失真，故还要求绝对抬升超过 [`RTT_CONGESTION_MIN_RISE`]。
const RTT_CONGESTION_RATIO: f32 = 1.5;

/// 判定「RTT 明显抬升」所需的最小绝对抬升量（`SRTT - min_rtt`）。
///
/// 取 [`DELAYED_ACK`] 同量级（5 ms）：低于它只可能是延迟确认/抖动，不构成排队拥塞证据。
const RTT_CONGESTION_MIN_RISE: Duration = Duration::from_millis(5);

/// RTO 地板的上界，也是 SRTT 未知时的兜底下限。
///
/// 实际地板按 `clamp(2 × SRTT, RTO_FLOOR_MIN, RTO_MIN)` 自适应（见 [`Conn::rto_floor`]）；
/// 还没有 RTT 样本时（刚建连/被动方）回落到本值，避免把正常握手抖动当丢包。
const RTO_MIN: Duration = Duration::from_millis(200);

/// 自适应 RTO 地板的绝对下限。
///
/// 覆盖回环/局域网的极小 RTT，同时给 ACK 排空与调度抖动留余量（低于它容易把抖动当丢包）。
const RTO_FLOOR_MIN: Duration = Duration::from_millis(30);

/// RTO 上限。
///
/// 旧值 2 s：实时流上连续丢包时退避链 200→400→800→1600→2000 ms 累计可到 3–5 秒，
/// 对应实测"隔一会儿卡死 3 秒、0 fps"（Direct 打洞路径，UDP 可靠层）。800 ms 仍能覆盖
/// 高 RTT 链路（SRTT 250 ms + 4×RTTVAR 也就 ~800 ms），同时把最坏恢复时间压到一次
/// 队列排空量级；连续超时仍由 `MAX_RETRANSMITS` 兜底判死。
const RTO_MAX: Duration = Duration::from_millis(800);

/// 单个 `send_base` 上允许的重复快速重传次数（首次 SACK 空洞立即一次 + 每 3 个重复 ACK
/// 再一次）。旧实现每 base 至多一次：重传副本再丢就只能等 RTO 退避（最长 2 秒），丢包簇
/// 时逐段等 RTO、每段 2 秒，是秒级停顿的另一半来源。上限防止对端持续 dup-ack 时刷重传。
const MAX_FAST_RETX_PER_BASE: u32 = 4;

/// 单个 `send_base` 上允许的尾部丢包探测（TLP）次数。旧值 1 次；放宽到 2 次让"探测副本
/// 也丢了"时多一次 1.5×SRTT 的机会，仍远早于 RTO 且不计入链路死亡判定。
const MAX_TLP_PER_BASE: u32 = 2;

/// 单次 RTO 超时最多重传的未确认段数。丢包簇（Wi-Fi 突发丢多段）时只重传 `send_base`
/// 一段会让后续每个被丢段各等一轮 RTO；一次补发前若干段（跳过 SACK 已确认的），恢复从
/// "每段一个 RTO" 变成"一个 RTO"。
const MAX_RTO_RETX_SEGMENTS: usize = 12;

/// 延迟确认时长：实时流上「每 2 个按序段或 5 ms 先到即 ACK」。
const DELAYED_ACK: Duration = Duration::from_millis(5);

/// 触发快速重传的重复 ACK 数。
const DUP_ACK_THRESHOLD: u32 = 3;

/// 尾部丢包探测（TLP）的下限间隔。
///
/// 真实链路里 `srtt` 可能只有几毫秒（同机内存链路、局域网），1.5×SRTT 会退化成「几乎
/// 立刻重发」，所以要有下限；同时它必须**严格小于**自适应 RTO 地板 [`RTO_FLOOR_MIN`]
/// （30 ms）：SRTT≈0 时若 TLP 下限等于地板，两者会同时到期并被 `on_timeout` 的
/// 「RTO 优先」规则抢占，尾部丢包就永远走不到 TLP（只能吃 cwnd 减半的 RTO）。15 ms 仍远
/// 高于 Windows 定时器/调度抖动（GUI 已 `timeBeginPeriod(1)`），不会为抖动浪费一个包。
const TLP_MIN_INTERVAL: Duration = Duration::from_millis(15);

/// TLP 相对 SRTT 的倍数：尾部丢包探测必须在 RTO 之前、又明显晚于一个 RTT。
const TLP_SRTT_FACTOR: f32 = 1.5;

/// 连续 RTO 超时上限：超过即判链路死亡、有界退出（不无限重传）。
const MAX_RETRANSMITS: u32 = 8;

/// 应用侧待分段缓冲上限（字节）：超过就停止从应用读，把背压传回去。
const SEND_BUFFER_LIMIT: usize = MAX_PAYLOAD * 16;

/// 无 pacing（`gap < MIN_PACING_GAP`，典型是 LAN / 低 RTT 链路）时单次唤醒最多放行的
/// 段数。旧实现 gap<1 ms 就完全不 pacing：一帧 4K IDR（100+ KB = 85+ 段）会在一次
/// `pump` 里整窗突发灌进 Wi-Fi，是丢包簇的常见触发源（丢一段 → RTO 退避 → 秒级停顿）。
/// 16 段/1 ms ≈ 150 Mbps 的峰值上限，对吞吐无影响，只削掉"整窗一口吐完"的尖峰。
const MAX_BURST_SEGMENTS: usize = 16;

/// 突发限流的最小放行步进（tokio 定时器粒度约 1 ms）。
const BURST_STEP: Duration = Duration::from_millis(1);

/// 返回给应用的 `DuplexStream` 缓冲区大小。
pub(crate) const DUPLEX_CAPACITY: usize = 64 * 1024;

/// **会话内路径迁移**专用桥接缓冲（每方向 512 KiB）。
///
/// 迁移的切点不是对称的：被控端先把写方向切到新流（`PathFrozen` flush 之后），控制器要等
/// 收到 `PathFrozen` 才切读方向——中间隔着约一个**旧路径单程延迟**。这段时间里被控端的
/// 画面/音频帧只能堆在可靠层的应用侧管道里；默认 64 KiB 在 10 Mbps 下只够 ~50 ms，会反压
/// 到写任务（连带心跳短暂停摆）。512 KiB 足以吸收数百毫秒，代价只是迁移连接多占 ~1 MiB。
pub(crate) const MIGRATION_DUPLEX_CAPACITY: usize = 512 * 1024;

/// 零窗口 persist 探测间隔。
const PERSIST_INTERVAL: Duration = RTO_MIN;

/// 序列号比较：`a` 是否在 `b` 之后（回绕安全，与 TCP 一致）。
///
/// 用 `diff != 0 && diff < 2^31` 而非 `as i32` 强转，避免 `cast_possible_wrap`。
fn seq_after(a: u32, b: u32) -> bool {
    let diff = a.wrapping_sub(b);
    diff != 0 && diff < (1 << 31)
}

/// 接收窗口上限的 `u16` 表示（构造段头时用）。
fn recv_window_max() -> u16 {
    u16::try_from(MAX_RECV_WINDOW).unwrap_or(u16::MAX)
}

/// 段头。
///
/// # 字节布局（**冻结，见 `segment_header_layout_is_frozen`**）
///
/// ```text
/// 偏移  宽度  字段
/// 0..4   4    magic = b"RTP1"
/// 4..12  8    conn_id（u64 大端）
/// 12..16 4    seq（u32 大端，段序号，不是字节序号）
/// 16..20 4    ack（u32 大端，累计确认 = 下一个期望的 seq）
/// 20..22 2    ack_bits（u16 大端，bit i 置位 = ack + i + 1 已收到）
/// 22     1    flags（SYN/ACK/FIN/RST）
/// 23..25 2    window（u16 大端，接收方空闲窗口，单位 = 段）
/// 25..27 2    len（u16 大端，本段载荷字节数）
/// ```
///
/// **为什么 `conn_id` 固定在偏移 4、总长 27**：分发任务（demux）要能只读前 12 个字节就把
/// 数据报路由到会话，不做完整解析、不分配（见 [`crate::punch::peek_conn_id`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SegmentHeader {
    /// 会话标识。
    pub conn_id: u64,
    /// 段序号。
    pub seq: u32,
    /// 累计确认（下一个期望的 seq）。
    pub ack: u32,
    /// 确认位图。
    pub ack_bits: u16,
    /// 标志位。
    pub flags: u8,
    /// 接收方空闲窗口（段）。
    pub window: u16,
    /// 载荷字节数。
    pub len: u16,
}

impl SegmentHeader {
    /// SYN：发起/确认握手。
    pub(crate) const SYN: u8 = 0x01;
    /// ACK：携带确认。
    pub(crate) const ACK: u8 = 0x02;
    /// FIN：本方向结束。
    pub(crate) const FIN: u8 = 0x04;
    /// RST：异常终止。
    pub(crate) const RST: u8 = 0x08;

    /// 编码成 27 字节。
    #[must_use]
    pub(crate) fn encode(&self) -> [u8; SEGMENT_HEADER_LEN] {
        let mut buf = [0u8; SEGMENT_HEADER_LEN];
        buf[0..4].copy_from_slice(&MAGIC);
        buf[4..12].copy_from_slice(&self.conn_id.to_be_bytes());
        buf[12..16].copy_from_slice(&self.seq.to_be_bytes());
        buf[16..20].copy_from_slice(&self.ack.to_be_bytes());
        buf[20..22].copy_from_slice(&self.ack_bits.to_be_bytes());
        buf[22] = self.flags;
        buf[23..25].copy_from_slice(&self.window.to_be_bytes());
        buf[25..27].copy_from_slice(&self.len.to_be_bytes());
        buf
    }

    /// 解析；长度不足 27、magic 不符、或 `len > MAX_PAYLOAD` 时返回 `None`。
    #[must_use]
    pub(crate) fn parse(buf: &[u8]) -> Option<Self> {
        if buf.len() < SEGMENT_HEADER_LEN {
            return None;
        }
        if buf[..4] != MAGIC {
            return None;
        }
        let conn_id = u64::from_be_bytes(buf[4..12].try_into().ok()?);
        let seq = u32::from_be_bytes(buf[12..16].try_into().ok()?);
        let ack = u32::from_be_bytes(buf[16..20].try_into().ok()?);
        let ack_bits = u16::from_be_bytes(buf[20..22].try_into().ok()?);
        let flags = buf[22];
        let window = u16::from_be_bytes(buf[23..25].try_into().ok()?);
        let len = u16::from_be_bytes(buf[25..27].try_into().ok()?);
        if usize::from(len) > MAX_PAYLOAD {
            return None;
        }
        Some(Self {
            conn_id,
            seq,
            ack,
            ack_bits,
            flags,
            window,
            len,
        })
    }

    /// 是否置位某个标志。
    #[must_use]
    pub(crate) fn has(self, flag: u8) -> bool {
        self.flags & flag != 0
    }
}

/// 拼一个完整段（27 字节头 + 载荷）。
fn encode_segment(
    conn_id: u64,
    seq: u32,
    ack: u32,
    ack_bits: u16,
    flags: u8,
    window: u16,
    payload: &[u8],
) -> Vec<u8> {
    let hdr = SegmentHeader {
        conn_id,
        seq,
        ack,
        ack_bits,
        flags,
        window,
        len: u16::try_from(payload.len()).unwrap_or(0),
    };
    let mut out = Vec::with_capacity(SEGMENT_HEADER_LEN + payload.len());
    out.extend_from_slice(&hdr.encode());
    out.extend_from_slice(payload);
    out
}

/// 数据报发送端。生产实现是共享的 `UdpSocket`；测试注入内存链路。
#[async_trait]
pub(crate) trait DatagramSender: Send + Sync {
    /// 发送一个数据报到 `target`。
    ///
    /// # Errors
    /// 底层套接字错误时返回 `io::Error`。
    async fn send_datagram(&self, buf: &[u8], target: SocketAddr) -> std::io::Result<usize>;
}

#[async_trait]
impl DatagramSender for tokio::net::UdpSocket {
    async fn send_datagram(&self, buf: &[u8], target: SocketAddr) -> std::io::Result<usize> {
        self.send_to(buf, target).await
    }
}

/// 由 demux 任务按 `conn_id` 路由过来的本会话数据报。
pub(crate) type DatagramRx = mpsc::Receiver<(SocketAddr, Bytes)>;

/// 未确认的已发段（含 FIN 这类零载荷段）。
struct Unacked {
    /// 段序号。
    seq: u32,
    /// 载荷（FIN 为空）。
    data: Bytes,
    /// 最近一次发送时刻（RTO 基准）。
    last_sent: Instant,
    /// 是否被重传过（Karn：重传过的段不取 RTT 样本）。
    retransmitted: bool,
    /// 本段标志位（重传时原样重发，FIN 段才能带 FIN）。
    flags: u8,
}

/// 连接统计（单测断言用）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ConnStats {
    /// 已发出的数据段数。
    sent_segments: u64,
    /// 已确认的数据段数。
    acked_segments: u64,
    /// RTO 超时次数。
    rto_timeouts: u64,
    /// 快速重传次数。
    fast_retransmits: u64,
    /// 实际重传的数据段总数（TLP / 快速重传 / RTO 批量重传逐段计数）。
    ///
    /// 透出到 [`ReliableSnapshot`] 供控制器估算链路丢包率（`BandwidthEstimator::on_loss`）。
    retransmitted_segments: u64,
    /// 尾部丢包探测（TLP）次数。
    ///
    /// **刻意不透出到 [`ReliableSnapshot`]**：那会改动 `SessionStats::Transport` 的
    /// `transport_delta` 契约（控制器侧），而 TLP 与快速重传在用户眼里是同一件事
    /// （「丢包恢复」）。这里只留作单测断言与 `debug!` 诊断。
    tlp_probes: u64,
    /// 收到的乱序段数。
    out_of_order_segments: u64,
    /// 收到的重复段数。
    duplicate_segments: u64,
    /// 因超出接收窗口而丢弃的段数。
    out_of_window_drops: u64,
    /// 收到的按序段数。
    in_order_segments: u64,
}

/// 跨任务共享的**可靠层指标**（原子计数，A7 用）。
///
/// 协议任务每轮循环把 [`ConnStats`] 同步进这里（见 [`Conn::sync_metrics`]），控制器每秒
/// 读一次 [`ReliableMetrics::snapshot`] 并与上一份求差，得到 `SessionStats::Transport` 的每秒
/// 增量。字段名与 [`ConnStats`] 一一对应（都是 `u64` 累计值）。
///
/// **为什么不用锁**：写入点在协议任务的每次 `select!` 循环里，读点在控制器每秒一次的 tick 上；
/// 全是 `Relaxed` 单调计数，没有跨字段的一致性要求（几纳秒的错位对「每秒重传几次」毫无影响）。
#[derive(Debug, Default)]
pub struct ReliableMetrics {
    /// 已发出的数据段数（累计）。
    pub(crate) sent_segments: AtomicU64,
    /// 已确认的数据段数（累计）。
    pub(crate) acked_segments: AtomicU64,
    /// RTO 超时次数（累计）。
    pub(crate) rto_timeouts: AtomicU64,
    /// 快速重传次数（累计）。
    pub(crate) fast_retransmits: AtomicU64,
    /// 实际重传的数据段总数（累计；丢包率估算用）。
    pub(crate) retransmitted_segments: AtomicU64,
    /// 收到的乱序段数（累计）。
    pub(crate) out_of_order_segments: AtomicU64,
    /// 收到的重复段数（累计）。
    pub(crate) duplicate_segments: AtomicU64,
    /// 因超出接收窗口而丢弃的段数（累计）。
    pub(crate) out_of_window_drops: AtomicU64,
    /// 收到的按序段数（累计）。
    pub(crate) in_order_segments: AtomicU64,
    /// 最近一次采样的传输层平滑 RTT（微秒；0 = 尚无样本）。
    pub(crate) srtt_us: AtomicU64,
    /// 当前 RTO（微秒）。
    pub(crate) rto_us: AtomicU64,
    /// 当前拥塞窗口（字节）。
    pub(crate) cwnd_bytes: AtomicU64,
    /// 当前在途未确认字节。
    pub(crate) inflight_bytes: AtomicU64,
    /// 对端最近通告的接收窗口（段）。
    pub(crate) peer_window_segments: AtomicU64,
    /// 对端地址（建连时确定，之后不变）。
    pub(crate) peer_addr: OnceLock<SocketAddr>,
}

/// 一次原子快照（全部是**累计值**；调用方自己跨秒求差）。
///
/// 直连/中继路径没有可靠层，自然也没有快照——控制器此时不发 `SessionStats::Transport`。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReliableSnapshot {
    /// 已发出的数据段数。
    pub sent_segments: u64,
    /// 已确认的数据段数。
    pub acked_segments: u64,
    /// RTO 超时次数。
    pub rto_timeouts: u64,
    /// 快速重传次数。
    pub fast_retransmits: u64,
    /// 实际重传的数据段总数（TLP / 快速重传 / RTO 批量重传逐段计数）。
    pub retransmitted_segments: u64,
    /// 收到的乱序段数。
    pub out_of_order_segments: u64,
    /// 收到的重复段数。
    pub duplicate_segments: u64,
    /// 因超出接收窗口而丢弃的段数。
    pub out_of_window_drops: u64,
    /// 收到的按序段数。
    pub in_order_segments: u64,
    /// 传输层平滑 RTT（微秒；0 = 尚无样本）。
    pub srtt_us: u64,
    /// 当前 RTO（微秒）。
    pub rto_us: u64,
    /// 当前拥塞窗口（字节）。
    pub cwnd_bytes: u64,
    /// 当前在途未确认字节。
    pub inflight_bytes: u64,
    /// 对端最近通告的接收窗口（段）。
    pub peer_window_segments: u64,
    /// 对端地址。
    pub peer_addr: Option<SocketAddr>,
}

impl ReliableMetrics {
    /// 取一份当前值的快照（各字段独立 `Relaxed` 读取，见类型文档）。
    #[must_use]
    pub fn snapshot(&self) -> ReliableSnapshot {
        let read = |cell: &AtomicU64| cell.load(Ordering::Relaxed);
        ReliableSnapshot {
            sent_segments: read(&self.sent_segments),
            acked_segments: read(&self.acked_segments),
            rto_timeouts: read(&self.rto_timeouts),
            fast_retransmits: read(&self.fast_retransmits),
            retransmitted_segments: read(&self.retransmitted_segments),
            out_of_order_segments: read(&self.out_of_order_segments),
            duplicate_segments: read(&self.duplicate_segments),
            out_of_window_drops: read(&self.out_of_window_drops),
            in_order_segments: read(&self.in_order_segments),
            srtt_us: read(&self.srtt_us),
            rto_us: read(&self.rto_us),
            cwnd_bytes: read(&self.cwnd_bytes),
            inflight_bytes: read(&self.inflight_bytes),
            peer_window_segments: read(&self.peer_window_segments),
            peer_addr: self.peer_addr.get().copied(),
        }
    }

    /// 用一份 [`ConnStats`] 覆盖所有计数（协议任务每轮调用；单调不减）。
    fn store(&self, stats: &ConnStats) {
        let store = |cell: &AtomicU64, value: u64| cell.store(value, Ordering::Relaxed);
        store(&self.sent_segments, stats.sent_segments);
        store(&self.acked_segments, stats.acked_segments);
        store(&self.rto_timeouts, stats.rto_timeouts);
        store(&self.fast_retransmits, stats.fast_retransmits);
        store(&self.retransmitted_segments, stats.retransmitted_segments);
        store(&self.out_of_order_segments, stats.out_of_order_segments);
        store(&self.duplicate_segments, stats.duplicate_segments);
        store(&self.out_of_window_drops, stats.out_of_window_drops);
        store(&self.in_order_segments, stats.in_order_segments);
    }
}

/// 可靠层握手成功后返回给调用方的两样东西：应用侧字节流 + 指标句柄。
///
/// `metrics` 与协议任务共享同一个 `Arc`，因此会话循环随时可以取快照；流本身仍可直接当
/// `AsyncRead + AsyncWrite` 用（塞进 [`crate::transport::BoxDuplex`]）。
#[derive(Debug)]
pub(crate) struct ReliableStream {
    /// 应用侧那一半流。
    pub stream: DuplexStream,
    /// 指标句柄（累计值，见 [`ReliableMetrics`]）。
    pub metrics: Arc<ReliableMetrics>,
}

/// 一条可靠连接的协议状态机（同步，便于单测用虚拟时钟直接驱动）。
#[expect(
    clippy::struct_excessive_bools,
    reason = "连接状态天然由若干独立布尔（fin_sent/peer_fin/app_eof/fatal…）表达，合并成枚举反而更难读"
)]
#[expect(
    clippy::struct_field_names,
    reason = "`conn_id` 是跨模块冻结的字段语义（段头/分发都叫它 conn_id），改名反而与协议脱节"
)]
struct Conn {
    /// 数据报发送端。
    link: Arc<dyn DatagramSender>,
    /// 会话标识。
    conn_id: u64,
    /// 已锁存的对端源地址。
    peer: SocketAddr,
    // ── 发送侧 ──
    /// 下一个要分配的段序号。
    send_next_seq: u32,
    /// 最老的未确认段序号。
    send_base: u32,
    /// 未确认段队列（按 seq 升序）。
    unacked: VecDeque<Unacked>,
    /// 应用侧待分段字节。
    send_buf: BytesMut,
    /// 拥塞窗口（字节）。
    cwnd: usize,
    /// 慢启动阈值（字节）。
    ssthresh: usize,
    /// 连续重复 ACK 计数。
    dup_acks: u32,
    /// 最近一次快速重传针对的 `send_base`（SACK 空洞或 3-dup-ack）。
    ///
    /// 同一 base 上允许 [`MAX_FAST_RETX_PER_BASE`] 次重传：首次 SACK 空洞立即触发，
    /// 之后每收满 3 个重复 ACK 再触发一次。只有首次触发才做拥塞降窗（`ssthresh` 减半），
    /// 后续重传不重复砍 `cwnd`——同一次丢包只应被惩罚一次。
    /// `send_base` 前进（或未确认队列清空）时解除。
    fast_retx_base: Option<u32>,
    /// 当前 `fast_retx_base` 上已快速重传的次数。
    fast_retx_count: u32,
    // ── RTT/RTO ──
    /// 平滑 RTT（无样本时为 `None`）。
    srtt: Option<Duration>,
    /// 观测到的最小 RTT（只用非重传样本，Karn 规则；无样本时为 `None`）。
    ///
    /// 用来区分「排队拥塞」与「随机丢包」：`srtt` 相对它明显抬升（见
    /// [`Conn::rtt_indicates_congestion`]）才是拥塞证据，否则首次 RTO 按随机丢包保守减窗。
    min_rtt: Option<Duration>,
    /// RTT 偏差。
    rttvar: Duration,
    /// 当前 RTO。
    rto: Duration,
    // ── 接收侧 ──
    /// 下一个期望的段序号。
    recv_next: u32,
    /// 乱序缓冲。
    recv_ooo: BTreeMap<u32, Bytes>,
    /// 按序待交付给应用的段。
    recv_deliver: VecDeque<Bytes>,
    /// 距上次立即确认以来的按序段数（延迟确认用）。
    in_order_since_ack: u32,
    /// 是否有待发送的确认。
    ack_pending: bool,
    // ── 对端 ──
    /// 对端最近通告的空闲窗口（段）。
    peer_window: u16,
    /// 最近一次 ACK 的 SACK 视图（`sack_base` + `sack_bits` 位图），供 RTO 批量重传跳过
    /// 对端已收到的段。
    sack_base: u32,
    sack_bits: u16,
    // ── 收尾 ──
    /// 本端已发 FIN。
    fin_sent: bool,
    /// 本端 FIN 的段序号。
    fin_seq: Option<u32>,
    /// 对端已发 FIN。
    peer_fin: bool,
    /// 对端 FIN 的段序号。
    peer_fin_seq: Option<u32>,
    /// 应用侧已 EOF（不再有新数据）。
    app_eof: bool,
    // ── 计时 ──
    /// RTO 到期时刻。
    rto_deadline: Option<Instant>,
    /// 尾部丢包探测（TLP）到期时刻；`None` = 当前没有待触发的探测。
    tlp_deadline: Option<Instant>,
    /// 已经为哪个 `send_base` 做过尾部探测。
    ///
    /// `None` = 尚未探测；`Some(base)` = 这个 base 的尾部已经探过（次数见
    /// `tlp_probe_count`，上限 [`MAX_TLP_PER_BASE`]；RTO/快速重传接管时直接记满）。
    tlp_probed_base: Option<u32>,
    /// 当前 `tlp_probed_base` 上已发出的尾部探测次数。
    tlp_probe_count: u32,
    /// 上一次尾部探测发出的时刻（同一 base 的第二次探测从它起算，不用 `last_progress`——
    /// 否则重传副本一发出就立刻"到期"，连发第二次）。
    last_tlp_at: Option<Instant>,
    /// 最近一次**前进**的时刻：发出新数据、或确认使 `send_base` 前移。
    ///
    /// TLP 的计时起点。**重传不刷新它**——否则一直重传就等于一直「有进展」，尾部永远不会
    /// 被探测。它也是「链路真的在动」的唯一可信信号。
    last_progress: Instant,
    /// 延迟确认到期时刻。
    ack_deadline: Option<Instant>,
    /// 零窗口 persist 探测到期时刻。
    persist_deadline: Option<Instant>,
    /// 段级 pacing：下一次允许发送**新数据段**的时刻（`None` = 现在即可发）。
    ///
    /// 只约束 [`Conn::pump`] 切出的新段；重传 / TLP / 纯 ACK / persist 探测直接进
    /// `outgoing`，不受它约束。结束时保证要么 `None`、要么严格在未来（否则会空转）。
    next_send_at: Option<Instant>,
    /// 连续 RTO 超时计数。
    consecutive_timeouts: u32,
    // ── 出站 & 状态 ──
    /// 待发出的原始数据报。
    outgoing: Vec<Vec<u8>>,
    /// 统计。
    stats: ConnStats,
    /// 与本任务共享给调用方的指标句柄（每轮 [`Conn::sync_metrics`] 同步一次）。
    metrics: Arc<ReliableMetrics>,
    /// 致命错误（RST 或重传耗尽）：置位后任务退出、应用侧流关闭。
    fatal: bool,
}

impl Conn {
    /// 建一条新连接（握手的 SYN 已由 [`connect`]/[`accept`] 交换完毕）。
    fn new(link: Arc<dyn DatagramSender>, conn_id: u64, peer: SocketAddr) -> Self {
        let metrics = Arc::new(ReliableMetrics::default());
        metrics.peer_addr.set(peer).ok();
        Self {
            link,
            conn_id,
            peer,
            send_next_seq: 1,
            send_base: 1,
            unacked: VecDeque::new(),
            send_buf: BytesMut::new(),
            cwnd: INITIAL_CWND_SEGMENTS * MAX_PAYLOAD,
            ssthresh: usize::MAX / 2,
            dup_acks: 0,
            fast_retx_base: None,
            fast_retx_count: 0,
            srtt: None,
            min_rtt: None,
            rttvar: RTO_MIN / 2,
            rto: RTO_MIN,
            recv_next: 1,
            recv_ooo: BTreeMap::new(),
            recv_deliver: VecDeque::new(),
            in_order_since_ack: 0,
            ack_pending: false,
            peer_window: recv_window_max(),
            sack_base: 0,
            sack_bits: 0,
            fin_sent: false,
            fin_seq: None,
            peer_fin: false,
            peer_fin_seq: None,
            app_eof: false,
            rto_deadline: None,
            tlp_deadline: None,
            tlp_probed_base: None,
            tlp_probe_count: 0,
            last_tlp_at: None,
            last_progress: Instant::now(),
            ack_deadline: None,
            persist_deadline: None,
            next_send_at: None,
            consecutive_timeouts: 0,
            outgoing: Vec::new(),
            stats: ConnStats::default(),
            metrics,
            fatal: false,
        }
    }

    /// 把当前 [`ConnStats`] 同步进共享指标（每轮循环调一次；`Relaxed` 单调写）。
    fn sync_metrics(&self) {
        self.metrics.store(&self.stats);
        // 诊断读数：传输层自己的 RTT/窗口状态。它们与 `ConnStats` 的累计计数不同，
        // 是**瞬时值**，供日志区分「网络 RTT 高」与「应用层排队」。
        let store = |cell: &AtomicU64, value: u64| cell.store(value, Ordering::Relaxed);
        store(
            &self.metrics.srtt_us,
            u64::try_from(self.srtt.unwrap_or_default().as_micros()).unwrap_or(u64::MAX),
        );
        store(
            &self.metrics.rto_us,
            u64::try_from(self.rto.as_micros()).unwrap_or(u64::MAX),
        );
        store(
            &self.metrics.cwnd_bytes,
            u64::try_from(self.cwnd).unwrap_or(u64::MAX),
        );
        store(
            &self.metrics.inflight_bytes,
            u64::try_from(self.inflight_bytes()).unwrap_or(u64::MAX),
        );
        store(
            &self.metrics.peer_window_segments,
            u64::from(self.peer_window),
        );
    }

    /// 当前接收窗口（段）。
    fn window(&self) -> u16 {
        let buffered = self.recv_deliver.len() + self.recv_ooo.len();
        u16::try_from(MAX_RECV_WINDOW.saturating_sub(buffered)).unwrap_or(u16::MAX)
    }

    /// 当前确认位图：bit i 置位 = `recv_next + i + 1` 已在乱序缓冲里。
    fn ack_bits(&self) -> u16 {
        let mut bits = 0u16;
        for i in 0..16u32 {
            let seq = self.recv_next.wrapping_add(i + 1);
            if self.recv_ooo.contains_key(&seq) {
                bits |= 1 << i;
            }
        }
        bits
    }

    /// 在途未确认字节数。
    fn inflight_bytes(&self) -> usize {
        self.unacked.iter().map(|u| u.data.len()).sum()
    }

    /// 对端窗口折算成字节。
    fn peer_window_bytes(&self) -> usize {
        usize::from(self.peer_window) * MAX_PAYLOAD
    }

    /// 是否还能从应用读入更多字节（背压闸门）。
    ///
    /// **必须含 `!app_eof`**：应用半关闭后 `read` 会**立刻**返回 `Ok(0)`，若继续把它挂在
    /// `select!` 里，那个分支每轮都就绪 → 忙循环 → 虚拟时钟永不推进（连定时器都饿死）。
    fn wants_app_read(&self) -> bool {
        !self.app_eof && !self.fin_sent && self.send_buf.len() < SEND_BUFFER_LIMIT
    }

    /// 收下应用写来的字节。
    fn push_app_data(&mut self, data: &[u8]) {
        self.send_buf.extend_from_slice(data);
    }

    /// 应用侧 EOF：记下来，待所有数据发完且被确认后发 FIN。
    fn on_app_eof(&mut self) {
        self.app_eof = true;
    }

    /// 待交付给应用的下一段（无则空切片）。
    fn deliver_slice(&self) -> &[u8] {
        match self.recv_deliver.front() {
            Some(b) => b,
            None => &[],
        }
    }

    /// 应用已消费 `n` 字节：窗口若由 0 变正，立即通告（零窗口恢复）。
    fn consume_delivered(&mut self, n: usize) {
        let was_zero = self.window() == 0;
        if let Some(front) = self.recv_deliver.front_mut() {
            if n >= front.len() {
                self.recv_deliver.pop_front();
            } else {
                front.advance(n);
            }
        }
        if was_zero && self.window() > 0 {
            self.ack_pending = true;
            self.ack_deadline = None;
        }
    }

    /// 最近的一个计时器到期时刻。
    fn next_deadline(&self) -> Option<Instant> {
        // TLP 必须在里面：尾部丢包时**没有任何入站报文**会唤醒协议任务，少了它这个探测
        // 就只能等 RTO——而 RTO 正是我们要绕开的东西。
        [
            self.rto_deadline,
            self.ack_deadline,
            self.persist_deadline,
            self.tlp_deadline,
            self.pacing_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// 段级 pacing 的定时唤醒时刻（`run_conn` 的 `select!` 据此提前醒来发下一段）。
    ///
    /// 只在「确实有数据待发、pacing 生效」时返回 `next_send_at`——否则一个已过期/无所事事
    /// 的 pacing 时刻会让 `sleep_until` 立刻就绪，`select!` 空转。`pump` 结束时会把已过期
    /// 的时刻清成 `None`，所以这里返回的 `Some` 一定在未来，不会自旋。
    fn pacing_deadline(&self) -> Option<Instant> {
        if self.fatal || self.fin_sent || self.send_buf.is_empty() {
            return None;
        }
        self.next_send_at
    }

    /// 收到一个数据报（已由 demux 按 `conn_id` 路由过来）。
    fn on_datagram(&mut self, from: SocketAddr, data: &[u8]) {
        // 只接受已锁存的对端源地址（`conn_id` 才是安全边界，这里是廉价加固）。
        if from != self.peer {
            return;
        }
        let Some(hdr) = SegmentHeader::parse(data) else {
            return;
        };
        let payload_end = SEGMENT_HEADER_LEN + usize::from(hdr.len);
        if data.len() < payload_end {
            return;
        }
        let payload = data[SEGMENT_HEADER_LEN..payload_end].to_vec();
        self.on_segment(hdr, &payload, Instant::now());
    }

    /// 处理一个段。
    fn on_segment(&mut self, hdr: SegmentHeader, payload: &[u8], now: Instant) {
        if hdr.has(SegmentHeader::RST) {
            self.fatal = true;
            return;
        }
        // 裸 `SYN`（无 `ACK`）= 对端在重发它的握手请求，说明它**没收到我们的 `SYN|ACK`**。
        //
        // 为什么必须补发：被动方那条 `SYN|ACK` 占 seq 0 但**不在 `unacked` 里**，`arm_rto`
        // 对空队列返回 `None`，所以它**没有任何重传路径**——丢一次就再没有第二次机会，对端会
        // 一直重发 `SYN` 直到预算耗尽，打洞直接失败（而这正是可靠层存在的理由）。
        //
        // 为什么条件是「裸 `SYN`」而不是「`SYN|ACK`」：ISN 恒为 0 ⇒ 两端的 `SYN|ACK` 形状
        // **完全对称**、无法区分谁是谁的。若两者都触发补发，两端会互相触发，形成每 RTT 一包的
        // **无限 `SYN|ACK` 回声**。主动方重发的是裸 `SYN`（见 `connect`），所以这个条件足够。
        if hdr.has(SegmentHeader::SYN) && !hdr.has(SegmentHeader::ACK) {
            let conn_id = self.conn_id;
            let window = self.window();
            self.outgoing.push(encode_segment(
                conn_id,
                0,
                1,
                0,
                SegmentHeader::SYN | SegmentHeader::ACK,
                window,
                &[],
            ));
            return;
        }
        if hdr.has(SegmentHeader::ACK) {
            // 只有**纯 ACK**（无载荷、非 SYN/FIN）才计入重复 ACK 阈值：数据段/FIN 搭车的
            // ack 字段经常与上一条纯 ACK 同值（确认点没变），把它们当 dup-ack 计数会在
            // 双向流量下每 3 个搭车确认就触发一次虚假快速重传（实测 0 丢包 clean LAN
            // 37 秒内 98 次）。SACK 空洞证据不受此限：位图描述的是对端确实乱序收到的段。
            let pure_ack = payload.is_empty() && hdr.flags == SegmentHeader::ACK;
            self.process_ack(hdr.ack, hdr.ack_bits, hdr.window, now, pure_ack);
        } else {
            self.peer_window = hdr.window;
        }
        if !payload.is_empty() {
            self.process_data(hdr.seq, payload, now);
        } else if hdr.flags == 0 {
            // 裸 persist 探测段：立即回报当前窗口（对端可能正卡在零窗口上）。
            self.ack_pending = true;
            self.ack_deadline = None;
        }
        if hdr.has(SegmentHeader::FIN) {
            self.peer_fin_seq = Some(hdr.seq);
            self.try_consume_fin();
        }
    }

    /// 若对端 FIN 的段序号已被覆盖（数据已按序收齐），则消费它。
    fn try_consume_fin(&mut self) {
        let Some(fs) = self.peer_fin_seq else {
            return;
        };
        if seq_after(fs, self.recv_next) {
            // 还差数据：等补齐。
            return;
        }
        if self.recv_next == fs {
            self.recv_next = self.recv_next.wrapping_add(1);
        }
        self.peer_fin = true;
        self.ack_pending = true;
        self.ack_deadline = None;
    }

    /// 处理对端确认（含 SACK 位图 `ack_bits`）。
    fn process_ack(&mut self, ack: u32, ack_bits: u16, window: u16, now: Instant, pure_ack: bool) {
        self.peer_window = window;
        // 最近一次 SACK 视图（供 RTO 批量重传跳过对端已收到的段；不改变确认语义）。
        self.sack_base = ack;
        self.sack_bits = ack_bits;
        if seq_after(ack, self.send_base) {
            // 新确认：弹出所有 seq < ack 的未确认段。
            let mut sample: Option<Duration> = None;
            while let Some(front) = self.unacked.front() {
                if !seq_after(ack, front.seq) {
                    break;
                }
                let Some(seg) = self.unacked.pop_front() else {
                    break;
                };
                self.stats.acked_segments += 1;
                if sample.is_none() && !seg.retransmitted {
                    sample = Some(now.saturating_duration_since(seg.last_sent));
                }
                self.grow_cwnd(seg.data.len());
            }
            self.send_base = ack;
            self.dup_acks = 0;
            self.consecutive_timeouts = 0;
            // 新的 send_base = 新的空洞候选：解除快速重传闸门（次数一并清零）。
            self.fast_retx_base = None;
            self.fast_retx_count = 0;
            if let Some(s) = sample {
                self.update_rtt(s);
            }
            // **退避复原**：任何新确认都说明链路还在前进，RTO 退回基础值。旧实现只在
            // 收到新的（非重传）RTT 样本时才重算 `rto`；丢包簇里全是重传段被确认时
            // `rto` 会一直停在退避上限（旧 2 s），后续每一段丢失都要等 2 秒——多段丢失
            // 逐段 2 s 叠加成秒级卡顿。显式复原后每次丢包都从几十~百毫秒级重新计时。
            self.rto = self.base_rto();
            // 确认前进 = 链路真的在动：新的 send_base 是新的尾部，旧探测作废并重新计时。
            // 这里**必须**同时清 `tlp_probed_base`，否则被 RTO 标记过「已探测」的 base 会让
            // 后续所有尾部探测永久失效。
            self.tlp_deadline = None;
            self.tlp_probed_base = None;
            self.tlp_probe_count = 0;
            self.last_tlp_at = None;
            self.last_progress = now;
            self.arm_rto();
            // 部分确认 + SACK：累计确认前进后，位图仍显示更高的段已收到 → 新的 `send_base`
            // 就是最低空洞，立即重传，不必等 3 个重复 ACK 或 RTO。
            if self.sack_shows_hole(ack, ack_bits) {
                self.fast_retransmit(now);
            }
        } else if ack == self.send_base && !self.unacked.is_empty() {
            // 重复 ACK：对端收到了 send_base 之后的段（空洞探测）。只统计纯 ACK，避免双向
            // 流量里搭车确认（数据段重复携带同一个 ack）被误计成 dup-ack。
            if pure_ack {
                self.dup_acks += 1;
            }
            // 触发条件：
            // - 首次 SACK 空洞证据（当前 base 还没重传过）→ 立即重传，不等 3 个 dup-ack；
            // - 之后每收满 `DUP_ACK_THRESHOLD` 个 dup-ack → 再重传一次（上限
            //   [`MAX_FAST_RETX_PER_BASE`]）。旧实现每 base 只重传一次，副本再丢就只能
            //   等 RTO 退避，是丢包簇时秒级停顿的来源。
            let sack_hole = self.sack_shows_hole(ack, ack_bits);
            let first_sack = sack_hole && self.fast_retx_base != Some(self.send_base);
            let every_three = pure_ack
                && self.dup_acks >= DUP_ACK_THRESHOLD
                && self.dup_acks.is_multiple_of(DUP_ACK_THRESHOLD);
            if first_sack || every_three {
                self.fast_retransmit(now);
            }
        }
    }

    /// `ack_bits` 是否给出「最低未确认段是空洞」的证据。
    ///
    /// 位图 bit i 表示 `ack + i + 1` 已被对端收到（`ack` 是累计确认点 = 新的 `send_base`）。
    /// 只采信落在我方**确实发过**的未确认队列里的位：跳过队首（`send_base` 本身，尚未被
    /// 累计确认），若其后仍有段被 SACK，则 `send_base` 就是最低空洞。
    fn sack_shows_hole(&self, ack: u32, ack_bits: u16) -> bool {
        ack_bits != 0
            && self.unacked.iter().skip(1).any(|u| {
                let off = u.seq.wrapping_sub(ack);
                (1..=16).contains(&off) && (ack_bits & (1 << (off - 1))) != 0
            })
    }

    /// 处理对端数据段。
    fn process_data(&mut self, seq: u32, payload: &[u8], now: Instant) {
        // 旧段（已交付过）：立即重发 ACK。
        if seq_after(self.recv_next, seq) {
            self.stats.duplicate_segments += 1;
            self.ack_pending = true;
            self.ack_deadline = None;
            return;
        }
        if seq == self.recv_next {
            // 缓冲上界：超出窗口就丢弃（接收方不读时窗口收缩到 0，发送方据实停发）。
            if self.recv_deliver.len() + self.recv_ooo.len() >= MAX_RECV_WINDOW {
                self.stats.out_of_window_drops += 1;
                return;
            }
            self.recv_deliver.push_back(Bytes::copy_from_slice(payload));
            self.recv_next = self.recv_next.wrapping_add(1);
            self.stats.in_order_segments += 1;
            // 从乱序缓冲里连续取出。
            let mut drained_ooo = false;
            while let Some(data) = self.recv_ooo.remove(&self.recv_next) {
                self.recv_deliver.push_back(data);
                self.recv_next = self.recv_next.wrapping_add(1);
                drained_ooo = true;
            }
            if drained_ooo {
                self.try_consume_fin();
            }
            self.in_order_since_ack += 1;
            // 立即确认：乱序刚被补齐、或每第 2 段；否则延迟确认（最多 DELAYED_ACK = 5 ms）。
            if drained_ooo || self.in_order_since_ack >= 2 {
                self.in_order_since_ack = 0;
                self.ack_pending = true;
                self.ack_deadline = None;
            } else {
                self.ack_pending = true;
                if self.ack_deadline.is_none() {
                    self.ack_deadline = Some(now + DELAYED_ACK);
                }
            }
            return;
        }
        // 乱序：seq > recv_next。
        let window_end = self
            .recv_next
            .wrapping_add(u32::try_from(MAX_RECV_WINDOW).unwrap_or(u32::MAX));
        if !seq_after(window_end, seq) {
            // seq >= window_end：超出接收窗口 → 丢弃并计数。
            self.stats.out_of_window_drops += 1;
            return;
        }
        if self.recv_deliver.len() + self.recv_ooo.len() >= MAX_RECV_WINDOW {
            self.stats.out_of_window_drops += 1;
            return;
        }
        if self.recv_ooo.contains_key(&seq) {
            self.stats.duplicate_segments += 1;
            self.ack_pending = true;
            self.ack_deadline = None;
            return;
        }
        self.recv_ooo.insert(seq, Bytes::copy_from_slice(payload));
        self.stats.out_of_order_segments += 1;
        // 乱序段立即确认（让对端尽早看到空洞、触发快速重传）。
        self.ack_pending = true;
        self.ack_deadline = None;
    }

    /// 拥塞窗口增长（慢启动翻倍 / 拥塞避免每 RTT +1 段）。
    fn grow_cwnd(&mut self, acked_bytes: usize) {
        if self.cwnd < self.ssthresh {
            self.cwnd += acked_bytes.max(1);
        } else {
            self.cwnd += (MAX_PAYLOAD * MAX_PAYLOAD) / self.cwnd.max(1);
        }
        // 上限：略高于对端窗口即可，避免无谓膨胀。
        let cap = self.peer_window_bytes().max(MIN_CWND_BYTES) + MIN_CWND_BYTES;
        if self.cwnd > cap {
            self.cwnd = cap;
        }
    }

    /// 用一次 RTT 样本更新 SRTT/RTTVAR/RTO（Jacobson/Karels），并跟踪最小 RTT。
    ///
    /// 只有非重传段会产生样本（Karn 规则，见 [`Conn::process_ack`]），因此 `min_rtt` 同样
    /// 不受重传歧义污染。
    fn update_rtt(&mut self, sample: Duration) {
        self.min_rtt = Some(self.min_rtt.map_or(sample, |min| min.min(sample)));
        match self.srtt {
            None => {
                self.srtt = Some(sample);
                self.rttvar = sample / 2;
            }
            Some(srtt) => {
                let diff = sample.abs_diff(srtt);
                self.rttvar = self.rttvar.mul_f32(0.75) + diff.mul_f32(0.25);
                self.srtt = Some(srtt.mul_f32(0.875) + sample.mul_f32(0.125));
            }
        }
        self.rto = self.base_rto();
    }

    /// 不连续超时状态下的 RTO（`clamp(SRTT + 4×RTTVAR, 自适应地板, RTO_MAX)`）。
    ///
    /// 与 `self.rto` 的区别：后者在连续 RTO 超时时按指数退避；确认一前进就必须回到这个
    /// 基础值（见 `process_ack` 的退避复原），不能等下一个非重传 RTT 样本才回来。
    fn base_rto(&self) -> Duration {
        // 还没有 RTT 样本时与 `Conn::new` 的初值保持一致（200ms）：不能用初始
        // `rttvar = RTO_MIN/2` 算出 `200 + 4×100 = 600ms`，否则刚建连时一次 ACK 就把
        // RTO 从 200ms 莫名抬到 600ms。
        let Some(srtt) = self.srtt else {
            return RTO_MIN;
        };
        (srtt + self.rttvar.mul_f32(4.0)).clamp(self.rto_floor(), RTO_MAX)
    }

    /// 自适应 RTO 地板：`clamp(2 × SRTT, RTO_FLOOR_MIN, RTO_MIN)`。
    ///
    /// SRTT 未知（尚无样本）时回落到 [`RTO_MIN`]（200 ms）。高 RTT 链路上 2×SRTT 会封顶到
    /// 200 ms，与旧行为一致、不会提前误重传；低 RTT 链路上地板随 SRTT 下降，单次丢包不必
    /// 白等 200 ms。
    fn rto_floor(&self) -> Duration {
        self.srtt.map_or(RTO_MIN, |srtt| {
            srtt.mul_f32(2.0).clamp(RTO_FLOOR_MIN, RTO_MIN)
        })
    }

    /// 按最老的未确认段重设 RTO 定时器。
    fn arm_rto(&mut self) {
        let deadline = self.unacked.front().map(|u| u.last_sent + self.rto);
        self.rto_deadline = deadline;
    }

    /// 尾部丢包探测的间隔：`max(1.5 × SRTT, 30ms)`。
    ///
    /// `srtt` 未知（被动方刚建立、还没有 RTT 样本）时取 `RTO_MIN / 2`（100 ms）——既明显
    /// 早于 RTO，又不会在真正的高延迟链路上刚发出去就重发一次。
    fn tlp_interval(&self) -> Duration {
        self.srtt
            .map_or(RTO_MIN / 2, |srtt| srtt.mul_f32(TLP_SRTT_FACTOR))
            .max(TLP_MIN_INTERVAL)
    }

    /// 重新评估 TLP 定时器（每次 [`Conn::step`] 末尾调用）。
    ///
    /// 只在「还有未确认段、未收尾、且当前 `send_base` 尚未探测过」时 arm；条件不成立时
    /// **清掉**而不是留着——否则 run_conn 会为一个永远不会触发的计时器反复醒来。
    fn maybe_arm_tlp(&mut self) {
        if self.fatal || self.fin_sent || self.unacked.is_empty() {
            self.tlp_deadline = None;
            if self.unacked.is_empty() {
                self.tlp_probed_base = None;
                self.tlp_probe_count = 0;
                self.last_tlp_at = None;
            }
            return;
        }
        if self.tlp_probed_base == Some(self.send_base) && self.tlp_probe_count >= MAX_TLP_PER_BASE
        {
            // 当前 base 的尾部已探满（或已被 RTO/快速重传接管）：交给 RTO。
            // 不重新 arm 是关键——链路死亡时不能每 1.5 RTT 无限探测、拖慢
            // `MAX_RETRANSMITS` 的有界退出。
            self.tlp_deadline = None;
            return;
        }
        // 起点：首次探测看 `last_progress`（「同一个 base 上反复收到重复 ACK / 重复段」不会
        // 把探测无限往后推）；同一 base 的后续探测看上一次探测时刻，不能立刻再到期。
        let origin = if self.tlp_probed_base == Some(self.send_base) {
            self.last_tlp_at
                .map_or(self.last_progress, |at| at.max(self.last_progress))
        } else {
            self.last_progress
        };
        self.tlp_deadline = Some(origin + self.tlp_interval());
    }

    /// 取消 TLP，并把当前 `send_base` 记为「已探测」。
    ///
    /// RTO 与 3-dup-ack 快速重传都调用它：它们已经重传过段了，再让 TLP 重传一次
    /// **最后一个**段，在队列只有一个段（帧尾恰好也是帧头）时就是同一个段发两遍。
    fn suppress_tlp(&mut self) {
        self.tlp_deadline = None;
        self.tlp_probed_base = Some(self.send_base);
        self.tlp_probe_count = MAX_TLP_PER_BASE;
    }

    /// TLP 到期：重传**最后一个**未确认段。
    ///
    /// 为什么是 `back()`：尾部丢包时被丢的是帧的最后一个段，它后面没有段能让对端产生
    /// 重复 ACK。`front()`（RTO/快速重传的对象）在这里通常已被确认，重发它没有意义。
    ///
    /// 与 RTO 的区别（三条都不能混）：
    /// - **不计 `consecutive_timeouts`**：TLP 不是拥塞信号，也不参与链路死亡判定；
    /// - **不动 `cwnd`/`ssthresh`**：它重发的是一段**已在途**的数据，没有新增在途量；
    /// - **不翻倍 `rto`**：退避是 RTO 的语义。
    fn tail_probe(&mut self, now: Instant) {
        self.tlp_deadline = None;
        if self.tlp_probed_base != Some(self.send_base) {
            self.tlp_probe_count = 0;
        }
        self.tlp_probed_base = Some(self.send_base);
        self.tlp_probe_count = self.tlp_probe_count.saturating_add(1);
        self.last_tlp_at = Some(now);
        let ack_bits = self.ack_bits();
        let window = self.window();
        // 搭车确认：数据/重传段自带的 ack 字段必须是本端**已按序收到**的对端序号
        // `recv_next`（与 `flush_ack` 同口径），绝不能填自己的 `send_base`——那会让对端
        // 把我们的发送进度误当成对自己数据的确认（假确认/虚假 dup-ack）。
        let ack = self.recv_next;
        let send_base = self.send_base;
        let conn_id = self.conn_id;
        if let Some(back) = self.unacked.back_mut() {
            back.retransmitted = true;
            back.last_sent = now;
            let seq = back.seq;
            let data = back.data.clone();
            let flags = back.flags;
            let seg = encode_segment(conn_id, seq, ack, ack_bits, flags, window, &data);
            self.outgoing.push(seg);
            self.stats.tlp_probes += 1;
            self.stats.retransmitted_segments += 1;
            debug!(
                conn_id,
                seq,
                send_base,
                probes = self.stats.tlp_probes,
                "尾部丢包探测：重传最后一个未确认段"
            );
        }
        // 队列里只有这一段时，`last_sent` 刚被推到 now，`arm_rto` 随之把 RTO 整体后移一个
        // RTO——这正是「TLP 与 RTO 不重复发同一段」的落点（见 `on_timeout`）。
        self.arm_rto();
    }

    /// 快速重传：3 个重复 ACK 或 SACK 空洞证据触发（必须早于 RTO）。
    ///
    /// 同一个 `send_base` 至多真正重传一次（`fast_retx_base` 闸门）：SACK 空洞可能在第 1 个
    /// 重复 ACK / 部分确认时就触发，之后第 3 个重复 ACK 不得对同一段再发一遍，也不得再收
    /// 一次拥塞窗口。`send_base` 前进后闸门自动解除。拥塞语义与普通快速重传一致（减半
    /// `ssthresh`、窗口膨胀），不会像 RTO 那样把 `cwnd` 打到地板。
    fn fast_retransmit(&mut self, now: Instant) {
        if self.unacked.is_empty() {
            return;
        }
        if self.fast_retx_base == Some(self.send_base) {
            // 同一 base 的后续重传：只重发段，不再砍 cwnd（同一次丢包惩罚一次）。
            if self.fast_retx_count >= MAX_FAST_RETX_PER_BASE {
                return;
            }
        } else {
            self.fast_retx_base = Some(self.send_base);
            self.fast_retx_count = 0;
            self.ssthresh = (self.cwnd / 2).max(MIN_CWND_BYTES);
            self.cwnd =
                self.ssthresh + usize::try_from(DUP_ACK_THRESHOLD).unwrap_or(3) * MAX_PAYLOAD;
        }
        self.fast_retx_count = self.fast_retx_count.saturating_add(1);
        let ack_bits = self.ack_bits();
        let window = self.window();
        let ack = self.recv_next;
        let conn_id = self.conn_id;
        if let Some(front) = self.unacked.front_mut() {
            front.retransmitted = true;
            front.last_sent = now;
            let seq = front.seq;
            let data = front.data.clone();
            let seg = encode_segment(
                conn_id,
                seq,
                ack,
                ack_bits,
                SegmentHeader::ACK,
                window,
                &data,
            );
            self.outgoing.push(seg);
            self.stats.fast_retransmits += 1;
            self.stats.retransmitted_segments += 1;
        }
        // 3-dup-ack 优先于 TLP：这一段刚被重传，别让尾部探测在同一个 base 上再发一次。
        self.suppress_tlp();
        self.arm_rto();
    }

    /// RTO 时是否有「排队拥塞」证据：`SRTT` 相对 `min_rtt` 明显抬升。
    ///
    /// 判据：`srtt > min_rtt × 1.5` **且** `srtt - min_rtt > 5 ms`（后者挡掉亚毫秒级链路
    /// 上延迟确认/调度抖动造成的比值失真）。任一 RTT 样本缺失（刚建连/被动方）时没有证据，
    /// 按随机丢包处理——冷启动第一次丢包不该把窗口打到地板。
    fn rtt_indicates_congestion(&self) -> bool {
        match (self.srtt, self.min_rtt) {
            (Some(srtt), Some(min_rtt)) => {
                srtt > min_rtt.mul_f32(RTT_CONGESTION_RATIO)
                    && srtt.saturating_sub(min_rtt) > RTT_CONGESTION_MIN_RISE
            }
            _ => false,
        }
    }

    /// RTO 超时：重传最老未确认段（以及丢包簇里的后续未确认段）、退避 RTO、按拥塞证据分级降窗。
    ///
    /// **批量重传**：只重传 `send_base` 一段时，一次突发丢包丢掉后续 N 段就要等 N 轮 RTO
    /// （退避后每轮最长 800 ms）。这里一次把前 [`MAX_RTO_RETX_SEGMENTS`] 个**未被 SACK
    /// 确认**的未确认段一起重传（`send_base` 必发）；丢包簇在一轮超时内补齐，恢复时间
    /// 从"每段一个 RTO"压到"一个 RTO"。SACK 位图只覆盖最近一次 ACK 的 16 段，超出部分
    /// 保守按丢失处理（重传浪费几 KB，远好于多等 800 ms）。`retransmitted` 标记与
    /// `last_sent` 一并更新，Karn 算法（不用重传段算 RTT）不受影响。
    ///
    /// **分级降窗**（指数退避、`MAX_RETRANSMITS` 致死判定与重传范围都不变）：
    /// - **随机丢包**（首次 RTO 且无排队拥塞证据，见 [`Conn::rtt_indicates_congestion`]）：
    ///   只把 `ssthresh`/`cwnd` 减半、且不低于 [`MIN_CWND_FLOOR_SEGMENTS`] 段地板（4 段）。
    ///   Wi-Fi 随机丢包不是带宽耗尽，把 `cwnd` 打到 2 段会让吞吐塌陷、好几个 RTT 才爬回来。
    /// - **连续超时**（本次是第 ≥2 次连续 RTO）或 **RTT 明显抬升（排队拥塞）**：保持旧的
    ///   激进退让——`cwnd` 退回 [`MIN_CWND_BYTES`]（2 段）、`ssthresh = max(cwnd/2, 2 段)`，
    ///   把链路真正让出来。
    fn retransmit_oldest(&mut self, now: Instant) {
        let ack_bits = self.ack_bits();
        let window = self.window();
        let ack = self.recv_next;
        let conn_id = self.conn_id;
        let (sack_base, sack_bits) = (self.sack_base, self.sack_bits);
        let sack_has = |seq: u32| -> bool {
            let off = seq.wrapping_sub(sack_base);
            (1..=16).contains(&off) && (sack_bits & (1 << (off - 1))) != 0
        };
        let mut sent = 0usize;
        for (index, u) in self.unacked.iter_mut().enumerate() {
            if index > 0 {
                if sent >= MAX_RTO_RETX_SEGMENTS {
                    break;
                }
                // 对端 SACK 已证明收到的段不重传（纯 ACK 丢失也会触发 RTO，别白重发已收段）。
                if sack_has(u.seq) {
                    continue;
                }
            }
            u.retransmitted = true;
            u.last_sent = now;
            let seq = u.seq;
            let seg = encode_segment(conn_id, seq, ack, ack_bits, u.flags, window, &u.data);
            self.outgoing.push(seg);
            sent += 1;
        }
        if sent > 0 {
            self.stats.rto_timeouts += 1;
            self.stats.retransmitted_segments += sent as u64;
        }
        // 拥塞：按「是否更像排队拥塞」分级退让（见本函数文档）。
        // `consecutive_timeouts` 是本次之前的连续超时数：`>= 1` 即本次是第 2 次及以上。
        let repeated = self.consecutive_timeouts >= 1;
        if repeated || self.rtt_indicates_congestion() {
            // 连续超时 / 排队拥塞：保持旧的激进退让，退回 2 段地板。
            self.ssthresh = (self.cwnd / 2).max(MIN_CWND_BYTES);
            self.cwnd = MIN_CWND_BYTES;
        } else {
            // 随机丢包：保守减半，但不低于 4 段地板（不把在途量打空）。
            let reduced = (self.cwnd / 2).max(MIN_CWND_FLOOR_BYTES);
            self.ssthresh = reduced;
            self.cwnd = reduced;
        }
        // 指数退避（封顶 RTO_MAX）。
        self.rto = (self.rto * 2).min(RTO_MAX);
        self.consecutive_timeouts += 1;
        if self.consecutive_timeouts > MAX_RETRANSMITS {
            self.fatal = true;
        }
        // RTO 接管：清掉 TLP 并标记当前 base 已探测，避免同一段再被探测副本发一遍。
        self.suppress_tlp();
        self.arm_rto();
    }

    /// 段级 pacing 的最小生效间隔（低于它不做 pacing，见 [`Conn::pacing_gap`]）。
    const MIN_PACING_GAP: Duration = Duration::from_millis(1);

    /// 段级 pacing 间隔：`SRTT / max(cwnd 段数, 1)`。
    ///
    /// 一个 SRTT 放行一个 `cwnd` 的量，所以**速率 = cwnd/SRTT 不变（不降吞吐）**，只是把
    /// 原来一次 `pump` 的整窗突发摊成每段间隔 `gap`，瓶颈队列深度从「一窗」降到「一两段」。
    /// SRTT 未知（还没样本）或 `gap` 取整为 0 时返回 `None`（不 pacing，按旧行为直接发）。
    fn pacing_gap(&self) -> Option<Duration> {
        let srtt = self.srtt?;
        let cwnd_segments = (self.cwnd / MAX_PAYLOAD).max(1);
        let divisor = u32::try_from(cwnd_segments).unwrap_or(u32::MAX).max(1);
        let gap = srtt / divisor;
        // 间隔小于定时器粒度（本机 tokio 计时轮约 1 ms）时不 pacing：否则每次 `sleep_until`
        // 实际被量化成 ~1 ms 才放行一段，cwnd=10 的 LAN/低 RTT 链路会被硬压成 ~9 Mbps
        // （实测 1 ms 单向延迟下 50 段/50 ms），既没削峰价值又白降吞吐。高 RTT 链路
        // （gap ≥ 1 ms，如 40 ms RTT / 10 段 = 4 ms）照常逐段放行。
        (gap >= Self::MIN_PACING_GAP).then_some(gap)
    }

    /// 按拥塞窗口/对端窗口把待发字节切成段发出去；SRTT 已知时按 `gap` 做段级 pacing。
    ///
    /// pacing 只约束这里切出的**新数据段**：重传、TLP、纯 ACK、persist 探测都直接进
    /// `outgoing`，不经此闸门（实时流上丢包恢复优先于发送节奏）。
    fn pump(&mut self, now: Instant) {
        if self.fatal || self.fin_sent {
            return;
        }
        let ack_bits = self.ack_bits();
        let window = self.window();
        let conn_id = self.conn_id;
        let pacing_gap = self.pacing_gap();
        let mut sent_any = false;
        let mut burst = 0usize;
        loop {
            if self.send_buf.is_empty() {
                break;
            }
            // 统一的上次放行时刻检查：pacing 的下一段时刻、或突发限流的 1 ms 步进未到，
            // 本轮都不再放行（提前调用 `pump` 不得绕过）。
            if self.next_send_at.is_some_and(|next| now < next) {
                break;
            }
            let limit = self.cwnd.min(self.peer_window_bytes());
            let avail = limit.saturating_sub(self.inflight_bytes());
            if avail == 0 {
                break;
            }
            let n = self.send_buf.len().min(MAX_PAYLOAD).min(avail);
            if n == 0 {
                break;
            }
            if let Some(gap) = pacing_gap {
                // `max(now)` 而不是 `next + gap`：调度迟到时不「补发」攒下的配额，避免
                // 一次醒来又形成突发。
                let base = self.next_send_at.map_or(now, |next| next.max(now));
                self.next_send_at = Some(base + gap);
            } else {
                // 低 RTT 链路 gap 不足 1 ms 时不全速放行：单次唤醒最多 `MAX_BURST_SEGMENTS`
                // 段，余下的 1 ms 后继续（约 150 Mbps 峰值上限），避免一帧大 IDR 整窗
                // 突发灌进 Wi-Fi 造成丢包簇。
                if burst >= MAX_BURST_SEGMENTS {
                    self.next_send_at = Some(now + BURST_STEP);
                    break;
                }
            }
            burst += 1;
            let data = self.send_buf.split_to(n).freeze();
            let seq = self.send_next_seq;
            self.send_next_seq = self.send_next_seq.wrapping_add(1);
            // 数据段搭车确认：ack 字段填本端 `recv_next`（已按序收到的对端序号），不是自己的
            // `send_base`。后者在双向会话里会被对端当成确认，导致假确认丢数据/虚假快重传。
            let ack = self.recv_next;
            let seg = encode_segment(
                conn_id,
                seq,
                ack,
                ack_bits,
                SegmentHeader::ACK,
                window,
                &data,
            );
            self.outgoing.push(seg);
            self.unacked.push_back(Unacked {
                seq,
                data,
                last_sent: now,
                retransmitted: false,
                flags: SegmentHeader::ACK,
            });
            self.stats.sent_segments += 1;
            sent_any = true;
        }
        // pacing 债只对「未来的」时刻有意义：已过期（典型是被 cwnd/对端窗口挡住没发出去）
        // 或 pacing 未生效时必须清掉，否则 `pacing_deadline` 会返回过去时刻让 `select!`
        // 空转。正常因 pacing 停下时 `next_send_at = base + gap > now`，会被保留供
        // `next_deadline` 定时唤醒。
        // 保留"确实在未来的"放行时刻：pacing 生效时的下一段时刻，或突发限流的 1 ms 步进。
        if self.next_send_at.is_some_and(|next| next <= now) {
            self.next_send_at = None;
        }
        // 没有后续数据要发（或已因窗口/对端窗口挡住）时清掉，避免空转唤醒：
        // 只有「还堵着、且填满的是突发上限而非窗口」才允许保留未来时刻。
        if self.next_send_at.is_some() {
            let limit = self.cwnd.min(self.peer_window_bytes());
            let blocked_by_window = limit.saturating_sub(self.inflight_bytes()) == 0;
            if self.send_buf.is_empty() || blocked_by_window {
                self.next_send_at = None;
            }
        }
        if sent_any {
            // 数据段自带 ack 字段，等于顺带把确认发出去了。
            self.ack_pending = false;
            self.ack_deadline = None;
            // 真的发出去了新数据 = 前进：TLP 从这里重新计时。
            self.last_progress = now;
        }
        self.arm_rto();
        self.arm_persist(now);
    }

    /// 有数据待发却发不出去（窗口/拥塞窗口为 0）时，起 persist 定时器。
    fn arm_persist(&mut self, now: Instant) {
        if !self.send_buf.is_empty() && !self.fin_sent && !self.fatal {
            if self.persist_deadline.is_none() {
                self.persist_deadline = Some(now + PERSIST_INTERVAL);
            }
        } else {
            self.persist_deadline = None;
        }
    }

    /// 数据都发完且被确认后，发 FIN（**必须等 unacked 空**，否则 FIN 会赶在数据前到达）。
    fn maybe_send_fin(&mut self, now: Instant) {
        if self.fin_sent || !self.app_eof || !self.send_buf.is_empty() || !self.unacked.is_empty() {
            return;
        }
        self.fin_sent = true;
        let seq = self.send_next_seq;
        self.send_next_seq = self.send_next_seq.wrapping_add(1);
        self.fin_seq = Some(seq);
        let ack_bits = self.ack_bits();
        let window = self.window();
        let ack = self.recv_next;
        let conn_id = self.conn_id;
        let seg = encode_segment(
            conn_id,
            seq,
            ack,
            ack_bits,
            SegmentHeader::FIN | SegmentHeader::ACK,
            window,
            &[],
        );
        self.outgoing.push(seg);
        self.unacked.push_back(Unacked {
            seq,
            data: Bytes::new(),
            last_sent: now,
            retransmitted: false,
            flags: SegmentHeader::FIN | SegmentHeader::ACK,
        });
        self.arm_rto();
    }

    /// 发一条纯 ACK（把当前 `ack`/`ack_bits`/`window` 通告出去）。
    fn flush_ack(&mut self) {
        if !self.ack_pending {
            return;
        }
        let ack_bits = self.ack_bits();
        let window = self.window();
        let seq = self.send_next_seq;
        let recv_next = self.recv_next;
        let conn_id = self.conn_id;
        let seg = encode_segment(
            conn_id,
            seq,
            recv_next,
            ack_bits,
            SegmentHeader::ACK,
            window,
            &[],
        );
        self.outgoing.push(seg);
        self.ack_pending = false;
        self.ack_deadline = None;
    }

    /// 零窗口 persist 探测：发一条 `flags == 0` 的裸段，请对端回报当前窗口。
    ///
    /// 用 `flags == 0`（不带 ACK）是关键：对端据「收到 flags==0 段」回一条纯 ACK，而收到
    /// 纯 ACK 的一端**不回复**——因此不会形成 ACK 风暴。
    fn send_persist_probe(&mut self, now: Instant) {
        let ack_bits = self.ack_bits();
        let window = self.window();
        let seq = self.send_next_seq;
        let ack = self.recv_next;
        let conn_id = self.conn_id;
        let seg = encode_segment(conn_id, seq, ack, ack_bits, 0, window, &[]);
        self.outgoing.push(seg);
        self.persist_deadline = Some(now + PERSIST_INTERVAL);
    }

    /// 计时器到期处理。
    fn on_timeout(&mut self, now: Instant) {
        if let Some(deadline) = self.ack_deadline {
            if now >= deadline {
                self.flush_ack();
            }
        }
        let rto_due = self.rto_deadline.is_some_and(|d| now >= d) && !self.unacked.is_empty();
        // **RTO 到期时优先 RTO**：两者同时到期（说明尾部探测的 deadline 已被拖到 RTO 之后，
        // 或者 `rto` 比 1.5×SRTT 还短）时若先探一次再立刻 RTO，在队列只有一个段时就是同一个
        // 段发两遍。TLP 的价值只在「1.5×SRTT ≪ RTO」那段窗口里，所以这里让路没有损失。
        if !rto_due && self.tlp_deadline.is_some_and(|d| now >= d) {
            self.tail_probe(now);
        }
        if rto_due {
            self.retransmit_oldest(now);
        }
        if let Some(deadline) = self.persist_deadline {
            if now >= deadline {
                self.send_persist_probe(now);
            }
        }
    }

    /// 一次事件后推进状态机（发数据 → 发 FIN → 发立即确认 → 评估尾部探测）。
    fn step(&mut self, now: Instant) {
        if self.fatal {
            return;
        }
        self.pump(now);
        self.maybe_send_fin(now);
        if self.ack_pending && self.ack_deadline.is_none() {
            self.flush_ack();
        }
        // 放在最后：本轮的发送/确认已经把 `last_progress` 与 `send_base` 更新完毕。
        self.maybe_arm_tlp();
    }

    /// 本端 FIN 是否已被确认。
    fn fin_acked(&self) -> bool {
        self.fin_sent && self.unacked.is_empty()
    }

    /// 把待发数据报全部写出。
    async fn send_out(&mut self) {
        for seg in std::mem::take(&mut self.outgoing) {
            let _ = self.link.send_datagram(&seg, self.peer).await;
        }
    }
}

/// 起协议任务、返回应用侧那一半流与指标句柄。
fn spawn_conn(conn: Conn, rx: DatagramRx, capacity: usize) -> ReliableStream {
    let (app_side, task_side) = tokio::io::duplex(capacity);
    let metrics = Arc::clone(&conn.metrics);
    tokio::spawn(run_conn(conn, task_side, rx));
    ReliableStream {
        stream: app_side,
        metrics,
    }
}

/// 协议任务：在应用侧流与数据报之间搬运字节。
async fn run_conn(mut conn: Conn, task_side: DuplexStream, mut rx: DatagramRx) {
    let (mut rd, mut wr) = tokio::io::split(task_side);
    let mut app_buf = vec![0u8; MAX_PAYLOAD];
    let mut write_shutdown = false;

    loop {
        if conn.fatal {
            break;
        }
        // 推进状态机并冲刷出站数据报，然后把累计计数同步给指标句柄。
        // **必须先 step + send_out 再判收尾**：`try_consume_fin` 消费对端 FIN 只是把
        // `ack_pending` 置位，若在同一拍立刻 break 就丢掉「对端 FIN 的 ACK」，对端只能靠
        // RTO 重传 FIN（实测干净 LAN 双向偶发 rto_timeouts=2）。先 flush 再退出。
        conn.step(Instant::now());
        conn.send_out().await;
        conn.sync_metrics();

        // 半关闭语义：本端写完（app_eof）且自己的 FIN 被确认，只代表**发送方向**结束；
        // 必须等对端 FIN 也收到、且它之前的数据都交给应用之后才能关掉整条 task_side。
        // 否则双向会话里先写完的一侧会提前 drop 流：对端读到截断字节流（实测 5% 丢包
        // 下 244011/262144 就 EOF）、继续写则 BrokenPipe。
        let both_directions_done =
            conn.app_eof && conn.fin_acked() && conn.peer_fin && conn.recv_deliver.is_empty();
        if both_directions_done {
            break;
        }

        // 对端 FIN：数据交付完后半关闭应用侧写端（应用读到 EOF，但仍可继续写）。
        if conn.peer_fin && !write_shutdown && conn.recv_deliver.is_empty() {
            let _ = wr.shutdown().await;
            write_shutdown = true;
        }

        let deadline = conn.next_deadline();
        let sleep = async {
            match deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(sleep);

        tokio::select! {
            maybe = rx.recv() => match maybe {
                Some((from, data)) => conn.on_datagram(from, &data),
                None => break, // demux 通道消失：会话结束。
            },
            res = rd.read(&mut app_buf), if conn.wants_app_read() => match res {
                Ok(0) => conn.on_app_eof(),
                Ok(n) => conn.push_app_data(&app_buf[..n]),
                Err(_) => break,
            },
            res = wr.write(conn.deliver_slice()), if !conn.recv_deliver.is_empty() => match res {
                Ok(0) => {}
                Ok(n) => conn.consume_delivered(n),
                Err(_) => break,
            },
            () = &mut sleep => conn.on_timeout(Instant::now()),
        }
        // 本轮事件可能改了计数（收段/重传/RTO）：立刻同步给指标句柄，避免读数滞后一轮。
        conn.sync_metrics();
    }
    // 退出即丢弃 task_side：应用侧读端 EOF、写端 BrokenPipe。
    conn.sync_metrics();
}

/// 主动方：周期发 `SYN` 直到收到匹配的 `SYN|ACK`，**只有收到它才进入 Established**
/// （证明双向可达；单向打洞不算成功）。锁存观测到的对端源地址。
///
/// # Errors
/// 握手预算 `budget` 内未收到匹配的 `SYN|ACK`，或 demux 通道关闭时返回 [`RemoteError::Signaling`]。
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "单目标 connect 保留给单测与既有的单目标握手调用")
)]
pub(crate) async fn connect(
    link: Arc<dyn DatagramSender>,
    conn_id: u64,
    rx: DatagramRx,
    peer: SocketAddr,
    budget: Duration,
) -> RemoteResult<ReliableStream> {
    connect_multi(link, conn_id, rx, &[peer], budget, DUPLEX_CAPACITY).await
}

/// 同 [`connect`]，但**同时向多个目标地址**发裸 `SYN` 并在任一对端回
/// `SYN|ACK` 时成功（多候选并行打洞 / 端口预测 / 同族多候选）。
///
/// # 为什么是「同一本地套接字向多目标发 SYN」
///
/// 每个目标都需要本端 NAT 为其建立映射并放开过滤窗；用同一个套接字（同一个 link）向一组
/// 候选地址发 SYN，收到的 SYN|ACK 会从**同一套接字**回到本会话的 `rx`，谁先回来后锁存谁。
/// 这样多候选之间共享同一条 demux 通道，不必为每个候选各开一条连接。
///
/// # Errors
/// `peers` 为空、握手预算内未收到任何匹配的 `SYN|ACK`、或 demux 通道关闭时返回
/// [`RemoteError::Signaling`]。
pub(crate) async fn connect_multi(
    link: Arc<dyn DatagramSender>,
    conn_id: u64,
    mut rx: DatagramRx,
    peers: &[SocketAddr],
    budget: Duration,
    capacity: usize,
) -> RemoteResult<ReliableStream> {
    if peers.is_empty() {
        return Err(RemoteError::Signaling(
            "打洞握手失败：无可用候选目标".into(),
        ));
    }
    let deadline = Instant::now() + budget;
    loop {
        let sent_at = Instant::now();
        let syn = encode_segment(conn_id, 0, 0, 0, SegmentHeader::SYN, recv_window_max(), &[]);
        for peer in peers {
            let _ = link.send_datagram(&syn, *peer).await;
        }

        let wait = async {
            while let Some((from, data)) = rx.recv().await {
                if let Some(hdr) = SegmentHeader::parse(&data) {
                    if hdr.conn_id == conn_id
                        && hdr.has(SegmentHeader::SYN)
                        && hdr.has(SegmentHeader::ACK)
                        && hdr.ack == 1
                    {
                        return Some(from);
                    }
                }
            }
            None
        };
        tokio::select! {
            got = wait => match got {
                Some(from) => {
                    let mut conn = Conn::new(link, conn_id, from);
                    conn.update_rtt(Instant::now().saturating_duration_since(sent_at));
                    return Ok(spawn_conn(conn, rx, capacity));
                }
                None => return Err(RemoteError::Signaling("打洞 demux 通道已关闭".into())),
            },
            () = tokio::time::sleep_until((sent_at + PROBE_INTERVAL).min(deadline)) => {}
        }
        if Instant::now() >= deadline {
            return Err(RemoteError::Signaling(
                "打洞握手超时：未收到 SYN|ACK（单向可达不算成功）".into(),
            ));
        }
    }
}

/// 被动方：等 `SYN`（**接受任何源地址**），向**该数据报的观测源**回 `SYN|ACK`，锁存该地址。
///
/// # Errors
/// 握手预算 `budget` 内未收到 `SYN`，或 demux 通道关闭时返回 [`RemoteError::Signaling`]。
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "单套接字 accept 保留给单测与单套接字调用方，生产走 accept_with_capacity"
    )
)]
pub(crate) async fn accept(
    link: Arc<dyn DatagramSender>,
    conn_id: u64,
    rx: DatagramRx,
    budget: Duration,
) -> RemoteResult<ReliableStream> {
    accept_with_capacity(link, conn_id, rx, budget, DUPLEX_CAPACITY).await
}

/// 同 [`accept`]，但指定应用侧桥接缓冲容量（迁移用
/// [`MIGRATION_DUPLEX_CAPACITY`]）。
///
/// # Errors
/// 同 [`accept`]。
pub(crate) async fn accept_with_capacity(
    link: Arc<dyn DatagramSender>,
    conn_id: u64,
    mut rx: DatagramRx,
    budget: Duration,
    capacity: usize,
) -> RemoteResult<ReliableStream> {
    let deadline = Instant::now() + budget;
    let wait = async {
        while let Some((from, data)) = rx.recv().await {
            if let Some(hdr) = SegmentHeader::parse(&data) {
                // 只认匹配的 SYN；conn_id 不符或非 SYN 一律静默丢弃，**绝不回复**。
                if hdr.conn_id == conn_id && hdr.has(SegmentHeader::SYN) {
                    return Some(from);
                }
            }
        }
        None
    };
    tokio::select! {
        got = wait => match got {
            Some(from) => {
                let syn_ack = encode_segment(
                    conn_id,
                    0,
                    1,
                    0,
                    SegmentHeader::SYN | SegmentHeader::ACK,
                    recv_window_max(),
                    &[],
                );
                let _ = link.send_datagram(&syn_ack, from).await;
                // 被动方没有握手 RTT 样本（不回等 ACK），RTO 用下限起步。
                let conn = Conn::new(link, conn_id, from);
                Ok(spawn_conn(conn, rx, capacity))
            }
            None => Err(RemoteError::Signaling("打洞 demux 通道已关闭".into())),
        },
        () = tokio::time::sleep_until(deadline) => {
            Err(RemoteError::Signaling("打洞等待 SYN 超时".into()))
        }
    }
}

#[cfg(test)]
mod tests;
