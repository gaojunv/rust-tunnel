//! UDP 打洞的会话标识与会话内数据报分发。
//!
//! # 为什么要自己算 `conn_id`
//!
//! 远程接入 的 `PunchHole` 协议里**没有任何会话标识**——两端互相发探测数据报，打洞成功后
//! 数据报就只是裸字节。所以两端必须自己算一个 `conn_id`，把它放进可靠层的段头，才能把
//! 收到的数据报对上会话、并挡掉无关/伪造的数据报。
//!
//! # `conn_id` 的来源与它同时承担的职责
//!
//! `conn_id = HMAC-SHA256(token, b"rt-punch-v1")[..8]`（大端 u64）。`token` 是服务端经
//! **加密控制通道**下发的一次性会话 token（与 [`crate::crypto`] 用的是同一个）。
//!
//! signal_server 的会合流量是**明文 protobuf**——旁听者能看到两端的公网地址，但看不到 token，
//! 因此推不出 `conn_id`。这一个值同时承担两件事：
//!
//! 1. **会话相关性**：两端各自算出同一个 `conn_id`，把数据报对上会话；
//! 2. **注入过滤**：第三方即使知道两端地址，也造不出 `conn_id` 正确的数据报，无法注入会话
//!    或抢占打洞路径。这与 [`crate::crypto`]「一次性 token 进 KDF」是同一思路——秘密只经
//!    加密控制通道走，从不上数据面。
//!
//! # 为什么必须**双向**打洞（被控端也要主动反向发包）
//!
//! 家用路由绝大多数是**端口受限 cone** NAT：被控端的 NAT 会丢掉控制器发来的第一个数据报，
//! 因为被控端**从未向控制器发过任何东西**（NAT 的过滤窗口只对「本端先出过包的目的」开放）。
//! 所以只靠控制器主动打、被控端被动等，在主流 NAT 上**必然失败**。
//!
//! 协议本身就是证据：signal_server 之所以要把 `PunchHole`（含请求方地址 `socket_addr` 与请求方自报的
//! `udp_port`）**推给目标端**、而不是只回给请求方，正是因为目标端必须**主动反向打**，用自己
//! 的出站包打开自己的 NAT 过滤窗口。实现见 [`punch_back`]。

use crate::reliable::{self, MAGIC, SEGMENT_HEADER_LEN};
use bytes::Bytes;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

/// 打洞探测帧的重发间隔。
pub(crate) const PUNCH_PROBE_INTERVAL: Duration = Duration::from_millis(250);

/// 打洞的握手总预算。
pub(crate) const PUNCH_BUDGET: Duration = Duration::from_secs(3);

/// HMAC-SHA256 类型别名。
type HmacSha256 = Hmac<Sha256>;

/// `conn_id` 派生时使用的域分隔标签。
const CONN_ID_LABEL: &[u8] = b"rt-punch-v1";

/// 会话内路径迁移（v12）派生 `conn_id` 时使用的域分隔标签。
const MIGRATE_CONN_ID_LABEL: &[u8] = b"rt-migrate-v1";

/// 会话内路径迁移的**直连前导**派生密钥时使用的域分隔标签。
const MIGRATE_HELLO_LABEL: &[u8] = b"rt-migrate-hello-v1";

/// `conn_id = HMAC-SHA256(token, b"rt-punch-v1")[..8]`，**大端 u64**。
///
/// `token` 是服务端经**加密控制通道**下发的一次性会话 token。signal_server 的会合流量是**明文
/// protobuf**——旁听者能看到两端公网地址，但看不到 token，推不出 `conn_id`，因此既不能
/// 伪造数据报注入会话，也不能抢占打洞路径。这一个值同时承担「会话相关性」与「注入过滤」。
///
/// token 为空串（理论上不该出现）时返回 `0`：两端仍会算出同一个值（可对上会话），但过滤
/// 能力退化为「人人可猜」——调用方应保证 token 非空。
#[must_use]
pub(crate) fn conn_id_from_token(token: &str) -> u64 {
    let Ok(mut mac) = HmacSha256::new_from_slice(token.as_bytes()) else {
        return 0;
    };
    mac.update(CONN_ID_LABEL);
    let digest = mac.finalize().into_bytes();
    let mut first8 = [0u8; 8];
    first8.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(first8)
}

/// `conn_id = HMAC-SHA256(token, "rt-migrate-v1" ‖ attempt_u32 BE)[..8]`（大端 u64）。
///
/// 会话内路径迁移每次尝试都必须换一个 `attempt`：`register_punch_session` 的注销任务按
/// `conn_id` 删除且**没有代数检查**，复用同一个 `conn_id` 会让旧尝试的清理任务把新的登记删掉，
/// 新流随后收不到任何数据报（静默半死）。
#[must_use]
pub(crate) fn conn_id_for_migration(token: &str, attempt: u32) -> u64 {
    let Ok(mut mac) = HmacSha256::new_from_slice(token.as_bytes()) else {
        return 0;
    };
    mac.update(MIGRATE_CONN_ID_LABEL);
    mac.update(&attempt.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let mut first8 = [0u8; 8];
    first8.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(first8)
}

/// `hello_key = HMAC-SHA256(token, b"rt-migrate-hello-v1")`（32 字节）。
///
/// # 为什么直连迁移需要它（打洞路径不需要）
///
/// 打洞路径的新流身份由可靠层 `conn_id` 绑定（[`conn_id_for_migration`]）：可靠层只对「`conn_id`
/// 命中已登记会话」的数据报建连，因此第三方既建不起流、也抢不了会话。**同内网直连没有这层**——
/// 它只是对目标端监听端口的一次裸 TCP 连接，任何能到这端口的机器都能连上。若不在 `install`
/// 之前证明「这条 TCP 连接确实来自持有会话 token 的那一端」，一个无关连接就会被当成迁移流装进
/// 会话，随后首帧 AEAD 认证失败、会话直接断掉。
///
/// 故直连迁移在裸 TCP 上先交换一个极小的前导帧（`RTMG` 魔数 + 版本 + 角色 + attempt + MAC），
/// 密钥就是本函数派生出的值：只有同时持有 token 与 attempt 的两端算得出 MAC，被控端据此可以
/// **拒掉不匹配的连接并继续等下一条**，而不是被迫接受第一条。
///
/// 与 [`conn_id_for_migration`] 用**不同**的域分隔标签：`conn_id` 会出现在 UDP 段头里（明文），
/// 而前导 MAC 的密钥绝不能与之有任何可推导关系。
#[must_use]
pub(crate) fn migration_hello_key(token: &str) -> [u8; 32] {
    let Ok(mut mac) = HmacSha256::new_from_slice(token.as_bytes()) else {
        return [0u8; 32];
    };
    mac.update(MIGRATE_HELLO_LABEL);
    let digest = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest[..32]);
    out
}

/// 从数据报里取 `conn_id`：只读前 12 个字节。
///
/// 这是分发任务（demux）的快速路径：先做 magic 校验与长度下限（[`SEGMENT_HEADER_LEN`]），
/// 命中就直接读偏移 4..12 的 u64，**不做完整解析、不分配**。段头布局把 `conn_id` 固定在
/// 偏移 4、总长固定 27，正是为了让这一步无需解析整个段头（见 [`crate::reliable`] 的布局机械锁）。
#[must_use]
pub(crate) fn peek_conn_id(datagram: &[u8]) -> Option<u64> {
    if datagram.len() < SEGMENT_HEADER_LEN {
        return None;
    }
    if datagram[..4] != MAGIC {
        return None;
    }
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&datagram[4..12]);
    Some(u64::from_be_bytes(buf))
}

/// 反向打洞：向请求方地址周期发**裸探测段**，打开**本端** NAT 的过滤窗口。
///
/// 收到 `PunchHole` 的一端（通常是被控端）除回 `PunchHoleSent` 外，**还**要调用本函数向请求方
/// 地址反向发包。理由见模块文档「为什么必须双向打洞」——不做这一步，端口受限 cone NAT 下
/// 控制器打过来的第一个数据报会被本端 NAT 丢掉。
///
/// # 为什么是「裸探测段」且 `conn_id == 0`
///
/// 反向包**唯一**的作用就是让本端 NAT 建立/放行一条出站映射，它**不需要被对端理解**。故发一条
/// 27 字节、magic 正确、`conn_id == 0`、无载荷的段（[`reliable::SegmentHeader`] 全零后
/// `encode`）：
///
/// - 接收方 demux 会 `peek_conn_id` 得到 `Some(0)`，查 [`PunchRegistry`] **必然未命中**
///   （真实会话的 `conn_id` 是 HMAC 输出，为 0 的概率 2⁻⁶⁴），于是落到「未命中」分支被丢弃。
///   它不会污染任何会话，也不会诱发任何回复（反反射）。
///
/// # 与会话无关
///
/// 反向探测共享同一个 UDP 套接字，映射是**套接字级**的，所以**不需要** `pending_punch` 槽、
/// **不需要**知道 `conn_id`、**不需要**等会话登记。`PunchHole` 早于会话登记到达也没关系：映射
/// 一旦建立会存活几十秒，而控制器的 `SYN` 每 [`reliable::PROBE_INTERVAL`] 重发、持续
/// [`PUNCH_BUDGET`]。
pub(crate) async fn punch_back(
    link: Arc<dyn reliable::DatagramSender>,
    target: SocketAddr,
    budget: Duration,
) {
    // 全零段头：`conn_id == 0` 是「与会话无关」的哨兵（见上）。
    let probe = reliable::SegmentHeader {
        conn_id: 0,
        seq: 0,
        ack: 0,
        ack_bits: 0,
        flags: 0,
        window: 0,
        len: 0,
    }
    .encode();
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        let _ = link.send_datagram(&probe, target).await;
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        // 用 `sleep_until` + 封顶 deadline：最后一轮不越过总预算。
        tokio::time::sleep_until((now + PUNCH_PROBE_INTERVAL).min(deadline)).await;
    }
}

/// demux 路由表：`conn_id` → 该会话的数据报投递端。
///
/// 用**同步**互斥锁（与 [`crate::auth::PendingSessions`] 一致）：所有操作都是极短的临界区，
/// 且投递用 `try_send` 非阻塞，锁内无 `await`。分发任务在**单线程**上串行调用，锁竞争可忽略。
#[derive(Debug, Default)]
pub(crate) struct PunchRegistry {
    /// 内部表。
    inner: Mutex<HashMap<u64, mpsc::Sender<(SocketAddr, Bytes)>>>,
}

impl PunchRegistry {
    /// 建一张空路由表。
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 登记一个会话的投递端（同 `conn_id` 覆盖旧记录）。
    ///
    /// 保留 `async`：签名由跨模块冻结接口规定，接线方按 `async` 调用；本阶段实现里没有
    /// 可 `await` 的操作（锁内无 await）。
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "签名由冻结的跨模块接口规定为 async，接线方按 async 调用"
    )]
    pub(crate) async fn register(&self, conn_id: u64, tx: mpsc::Sender<(SocketAddr, Bytes)>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.insert(conn_id, tx);
        }
    }

    /// 注销一个会话。
    #[cfg(test)]
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "保留与 register 一致的 async 签名，测试按 async 调用"
    )]
    pub(crate) async fn unregister(&self, conn_id: u64) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.remove(&conn_id);
        }
    }

    /// 仅当表项仍属于 `tx` 时才注销。
    ///
    /// 同一 `conn_id` 可能先后登记多次（例如 IPv6 打洞失败后立刻用同一 `conn_id` 重试
    /// IPv4）：旧登记的清理任务若按 `conn_id` 无条件删除，会把新登记的表项误删，新流随后
    /// 收不到任何数据报（静默半死）。用 [`mpsc::Sender::same_channel`] 确认身份后再删。
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "保留与 register/unregister 一致的 async 签名，接线方按 async 调用"
    )]
    pub(crate) async fn unregister_if(&self, conn_id: u64, tx: &mpsc::Sender<(SocketAddr, Bytes)>) {
        if let Ok(mut guard) = self.inner.lock() {
            if guard
                .get(&conn_id)
                .is_some_and(|current| current.same_channel(tx))
            {
                guard.remove(&conn_id);
            }
        }
    }

    /// 路由一条数据报；**没有对应会话时返回 `false`（调用方必须静默丢弃、绝不回复）**。
    ///
    /// 投递用 `try_send`：分发任务绝不能因某个会话的接收队列满而阻塞（那会拖垮所有会话）。
    /// 队列满即丢弃该数据报——UDP 语义本就允许丢包，可靠层会按 RTO 重传。
    ///
    /// 返回 `true` 表示**命中了会话**（投递已尝试）；返回 `false` 表示无此会话，调用方应静默丢弃。
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "签名由冻结的跨模块接口规定为 async，接线方按 async 调用"
    )]
    pub(crate) async fn route(&self, conn_id: u64, from: SocketAddr, data: Bytes) -> bool {
        // 锁内只取出 Sender 的克隆，锁外再投递（避免持锁做 channel 操作）。
        let sender = self
            .inner
            .lock()
            .ok()
            .and_then(|guard| guard.get(&conn_id).cloned());
        let Some(tx) = sender else {
            return false;
        };
        // 队列满/已关闭都只是丢这一条数据报，不影响「命中」的语义。
        let _ = tx.try_send((from, data));
        true
    }

    /// 当前登记的会话数（单测用）。
    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner.lock().map_or(0, |guard| guard.len())
    }
}

#[cfg(test)]
mod tests;
