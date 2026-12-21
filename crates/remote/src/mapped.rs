//! 路由器端口映射（UPnP IGD / NAT-PMP / PCP，best-effort）。
//!
//! 在单层 NAT 的家庭网关下，与其靠打洞碰运气，不如直接向网关申请一个公网 UDP 端口映射，
//! 得到一个**可入站**的 `Mapped` 候选（[`MappedPort`]）。本模块负责「申请」与「撤销」：
//! 不做续期，也不判断外部 IP 是否可信（调用方应按需重新申请，并用 STUN / 服务端
//! 观测二次确认外部地址，避免信任被劫持/异常网关返回的 IP）。
//!
//! # 退出自动清理
//!
//! 每条成功申请到的映射都会登记进进程级登记表，并登记一次 `atexit` 钩子：程序退出
//! （包括 `std::process::exit` 路径）时同步撤销尚未清理的映射——UPnP IGD 调
//! `DeletePortMapping`，NAT-PMP / PCP 发 lifetime=0 的删除请求。传输销毁时也会在后台
//! 任务里异步撤销一次（成功即从登记表移除；失败则保留到退出钩子再试或等租约到期）。
//! 所有撤销都是 best-effort，受短超时约束，绝不阻塞退出太久，也绝不 panic。
//!
//! # 协议与尝试顺序
//!
//! 1. **SSDP 发现**：向 `239.255.255.250:1900` 发 `M-SEARCH`（ST 为
//!    `InternetGatewayDevice:1`），在短预算内收响应，从 `LOCATION` 头拿到 IGD 描述 XML 地址；
//!    响应来源 IP 记为网关 IP。
//! 2. **UPnP IGD**：`HTTP GET` 描述 XML → 提取 `WANIPConnection`（优先）或
//!    `WANPPPConnection` 服务的 `controlURL` → SOAP 调 `GetExternalIPAddress` 拿外部 IP →
//!    SOAP 调 `AddPortMapping` 申请 `UDP local_port → local_port`（租约 3600s）。
//! 3. **NAT-PMP（RFC 6886）**：向 `网关IP:5351` 先发 op=0 拿网关外部 IPv4，再发
//!    op=1（UDP）申请映射。
//! 4. **PCP（RFC 6887，简化版）**：向 `网关IP:5351` 发 MAP 请求（只支持 IPv4 客户端、
//!    不带任何 PCP option），从响应取分配的外部 IP 与端口。
//!
//! 任一成功即返回；全部失败 / 超时静默返回 `None`。外层 [`map_udp_port`] 用
//! `tokio::time::timeout` 包住整体，耗时严格受 `timeout` 总预算约束。
//!
//! # 实现约束
//!
//! - 只用 std + tokio（`net`/`time`/`io-util`）+ `get_if_addrs` + `rand`，不引入 HTTP/XML
//!   crate：HTTP/1.1 用 `TcpStream` 手写极小请求，XML 用字符串查找/切片手工解析。
//! - 生产代码不 `unwrap`/`expect`/`panic`：所有解析函数返回 `Option`。
//! - 所有纯解析/编码逻辑抽成纯函数，便于表驱动单测（见文件末尾 `tests`）。
//!
//! # 诚实的局限
//!
//! - **不读系统路由表**：NAT-PMP / PCP 需要网关 IP，而本模块的网关 IP 只来自 SSDP 响应
//!   来源（跨平台，无需 OS 特定 API）。因此「不回 SSDP、只支持 NAT-PMP/PCP」的网关不会被
//!   尝试——这是有意的取舍，避免为拿默认网关引入平台代码。
//! - HTTP 客户端不处理 `Transfer-Encoding: chunked`（UPnP 描述与 SOAP 响应通常是
//!   `Content-Length` 或连接关闭结束），响应体上限 64 KiB。
//! - PCP 仅实现 `MAP` 请求的最小子集：IPv4 客户端（以 v4-mapped 形式编码）、UDP 协议、
//!   无 option、不校验 `THIRD_PARTY` 等扩展；错误码一律视为失败。
//! - 仅 IPv4 网关；IPv6-only / DS-Lite 场景返回 `None`。
//! - 不续期：映射租约 3600s；程序退出与传输销毁时会主动撤销（见上「退出自动清理」），
//!   租约到期只是清理失败时的兜底。

use std::fmt::Write as _;
use std::net::{
    IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream as StdTcpStream,
    UdpSocket as StdUdpSocket,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard, Once, OnceLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::Instant;

/// SSDP 多播目的地址（UPnP 规定的 `239.255.255.250:1900`）。
const SSDP_MULTICAST: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900));

/// SSDP `M-SEARCH` 请求报文（ST 限定为 `InternetGatewayDevice:1`，`MX: 1`）。
const SSDP_MSEARCH: &str = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\r\n";

/// SSDP 等待上限（总预算的一半与它取小者）。
const SSDP_MAX_WAIT: Duration = Duration::from_millis(800);

/// 单次 UPnP HTTP 请求（描述 XML / 两个 SOAP 调用）的等待上限。
const HTTP_TIMEOUT: Duration = Duration::from_millis(800);

/// 单次 NAT-PMP / PCP 请求-响应交换的等待上限。
const NATPMP_TIMEOUT: Duration = Duration::from_millis(700);

/// PCP 请求-响应交换的等待上限。
const PCP_TIMEOUT: Duration = Duration::from_millis(700);

/// UDP 请求重发间隔（SSDP / NAT-PMP / PCP 共用，丢一包可在预算内补发）。
const UDP_RETRY_INTERVAL: Duration = Duration::from_millis(250);

/// HTTP 响应（头 + 体）读取上限：64 KiB。
const HTTP_MAX_RESPONSE: usize = 64 * 1024;

/// 申请的映射租约（秒）。
const MAPPING_LEASE_SECS: u32 = 3600;

/// 申请的映射租约（`Duration` 形式）。
const MAPPING_LEASE: Duration = Duration::from_secs(3600);

/// 撤销映射的单次请求预算（进程退出钩子里不能久等：网关无响应时最多拖慢退出这么久）。
const CLEANUP_TIMEOUT: Duration = Duration::from_millis(500);

/// 同步撤销时 UDP 请求的重发间隔（丢一包可在预算内补发）。
const CLEANUP_UDP_RETRY_INTERVAL: Duration = Duration::from_millis(150);

/// 进程级登记表上限：正常每条传输至多一条映射；失败未清理的条目由退出钩子兜底，
/// 这里设上限只为防止极端情况下无限累积。
const MAX_REGISTERED_MAPPINGS: usize = 16;

/// NAT-PMP / PCP 网关端口（IANA 分配给 NAT-PMP，PCP 复用）。
const NATPMP_PORT: u16 = 5351;

/// NAT-PMP 协议版本号（RFC 6886：固定为 0）。
const NATPMP_VERSION: u8 = 0;

/// NAT-PMP opcode：请求网关外部地址。
const NATPMP_OP_EXTERNAL_ADDRESS: u8 = 0;

/// NAT-PMP opcode：UDP 端口映射。
const NATPMP_OP_UDP: u8 = 1;

/// PCP 协议版本号（RFC 6887：固定为 2）。
const PCP_VERSION: u8 = 2;

/// PCP opcode：`MAP`。
const PCP_OPCODE_MAP: u8 = 1;

/// PCP 响应位（byte1 的最高位）。
const PCP_RESPONSE_FLAG: u8 = 0x80;

/// PCP 协议号：UDP（IANA protocol number 17）。
const PCP_PROTOCOL_UDP: u8 = 17;

/// PCP `MAP` 响应（成功）的 byte1：`R=1 | opcode=1`。
const PCP_MAP_RESPONSE_HEADER: u8 = PCP_RESPONSE_FLAG | PCP_OPCODE_MAP;

/// 撤销一条映射所需的凭据（按申请成功的协议选择对应的删除方式）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum MappingCleanup {
    /// UPnP IGD：向同一 `controlURL` 调 SOAP `DeletePortMapping`。
    Upnp {
        /// 申请时解析出的 IGD 服务定位（controlURL / 地址）。
        target: IgdTarget,
        /// 被映射的本机 UDP 端口（也是申请时的外部端口）。
        local_port: u16,
    },
    /// NAT-PMP：向网关 `:5351` 发 lifetime=0 的 UDP 映射请求（删除）。
    NatPmp {
        /// 网关 IPv4。
        gateway_ip: IpAddr,
        /// 被映射的本机 UDP 端口。
        local_port: u16,
    },
    /// PCP：向网关 `:5351` 发 lifetime=0 的 `MAP` 请求（同 nonce 删除）。
    Pcp {
        /// 网关 IPv4。
        gateway_ip: IpAddr,
        /// 客户端 IPv4（请求里的客户端地址，删除请求需保持一致）。
        client_ip: Ipv4Addr,
        /// 申请时使用的 12 字节 nonce（删除必须与申请一致）。
        nonce: [u8; 12],
        /// 被映射的本机 UDP 端口。
        local_port: u16,
    },
}

/// 成功拿到的端口映射。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MappedPort {
    /// 网关对外公网地址（IP 来自 IGD `GetExternalIPAddress` / NAT-PMP 外部地址响应 /
    /// PCP 响应；端口为映射的外部端口）。
    pub external: SocketAddr,
    /// 被映射的本机 UDP 端口（调用方传入的那个）。
    pub local_port: u16,
    /// 租约时长。
    pub lease: Duration,
    /// 撤销这条映射的凭据。
    cleanup: MappingCleanup,
    /// 进程级登记表里的条目 id（[`map_udp_port`] 登记后赋值）。
    id: u64,
}

impl MappedPort {
    /// 主动撤销路由器上的这条映射（best-effort，带 [`CLEANUP_TIMEOUT`] 超时）。
    ///
    /// 成功则从进程级登记表移除；失败则保留登记，由进程退出钩子重试（或等租约到期）。
    pub(crate) async fn release(self) {
        let ok = tokio::time::timeout(CLEANUP_TIMEOUT, release_cleanup_async(&self.cleanup))
            .await
            .unwrap_or(false);
        if ok {
            unregister_cleanup(self.id);
            tracing::debug!(
                target: "remote::mapped",
                local_port = self.local_port,
                "已撤销路由器端口映射"
            );
        } else {
            tracing::debug!(
                target: "remote::mapped",
                local_port = self.local_port,
                "撤销路由器端口映射失败，保留登记待退出时重试"
            );
        }
    }
}

/// 进程级映射登记表中的一条记录。
#[derive(Debug, Clone)]
struct RegisteredMapping {
    /// 唯一 id（对应 [`MappedPort::id`]）。
    id: u64,
    /// 撤销该映射的凭据。
    cleanup: MappingCleanup,
}

/// 登记表条目 id 分配器（从 1 开始）。
static NEXT_MAPPING_ID: AtomicU64 = AtomicU64::new(1);

/// 进程级映射登记表（成功申请且尚未确认撤销的映射）。
static REGISTERED_MAPPINGS: OnceLock<StdMutex<Vec<RegisteredMapping>>> = OnceLock::new();

/// `atexit` 钩子只登记一次。
static ATEXIT_HOOK: Once = Once::new();

/// 取全局登记表（锁中毒时取回内部数据继续用，清理路径不能因别的线程 panic 而失效）。
fn registry() -> StdMutexGuard<'static, Vec<RegisteredMapping>> {
    let lock = REGISTERED_MAPPINGS.get_or_init(|| StdMutex::new(Vec::new()));
    lock.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 登记一条映射并确保 `atexit` 钩子已注册；返回条目 id。
fn register_cleanup(cleanup: MappingCleanup) -> u64 {
    let id = NEXT_MAPPING_ID.fetch_add(1, Ordering::Relaxed);
    {
        let mut guard = registry();
        if guard.len() >= MAX_REGISTERED_MAPPINGS {
            guard.remove(0);
        }
        guard.push(RegisteredMapping { id, cleanup });
    }
    ATEXIT_HOOK.call_once(|| {
        // SAFETY: `atexit` 只登记一个无参 `extern "C"` 回调，不捕获任何环境；回调
        // [`run_exit_cleanup`] 只访问本模块全局表并用同步网络调用做 best-effort 清理，
        // 不 panic、不依赖 tokio 运行时。
        let code = unsafe { libc::atexit(run_exit_cleanup) };
        if code != 0 {
            tracing::debug!(
                target: "remote::mapped",
                "atexit 登记失败，端口映射只能等租约到期"
            );
        }
    });
    id
}

/// 从登记表移除指定条目（撤销成功后调用）。
fn unregister_cleanup(id: u64) {
    registry().retain(|item| item.id != id);
}

/// `atexit` 回调：进程退出时同步撤销全部尚未清理的映射。
extern "C" fn run_exit_cleanup() {
    release_all_blocking();
}

/// 同步撤销全部尚未清理的端口映射（best-effort，供 `atexit` 钩子调用）。
///
/// 注意：不写日志——退出钩子运行时日志子系统可能已经处于半销毁状态。
pub(crate) fn release_all_blocking() {
    let pending = {
        let mut guard = registry();
        std::mem::take(&mut *guard)
    };
    for item in pending {
        let _ = release_cleanup_blocking(&item.cleanup);
    }
}

/// 按协议执行同步撤销（每个协议内部自带 [`CLEANUP_TIMEOUT`] 预算）。
fn release_cleanup_blocking(cleanup: &MappingCleanup) -> bool {
    match cleanup {
        MappingCleanup::Upnp { target, local_port } => {
            let args = build_delete_port_mapping_args(*local_port);
            soap_call_blocking(target, "DeletePortMapping", &args)
                .is_some_and(|(status, body)| add_port_mapping_succeeded(status, &body))
        }
        MappingCleanup::NatPmp {
            gateway_ip,
            local_port,
        } => release_natpmp_blocking(*gateway_ip, *local_port),
        MappingCleanup::Pcp {
            gateway_ip,
            client_ip,
            nonce,
            local_port,
        } => release_pcp_blocking(*gateway_ip, *client_ip, *local_port, nonce),
    }
}

/// 按协议执行异步撤销（外层 [`MappedPort::release`] 负责总超时）。
async fn release_cleanup_async(cleanup: &MappingCleanup) -> bool {
    match cleanup {
        MappingCleanup::Upnp { target, local_port } => {
            let args = build_delete_port_mapping_args(*local_port);
            match soap_call(target, "DeletePortMapping", &args).await {
                Some((status, body)) => add_port_mapping_succeeded(status, &body),
                None => false,
            }
        }
        MappingCleanup::NatPmp {
            gateway_ip,
            local_port,
        } => release_natpmp_async(*gateway_ip, *local_port).await,
        MappingCleanup::Pcp {
            gateway_ip,
            client_ip,
            nonce,
            local_port,
        } => release_pcp_async(*gateway_ip, *client_ip, *local_port, *nonce).await,
    }
}

/// 尽力尝试为**本机 UDP 端口**申请一个公网映射（依次尝试 UPnP IGD、NAT-PMP、PCP）。
///
/// 任一协议成功即返回；全部失败 / 超时静默返回 `None`，绝不 panic。`timeout` 是**整个
/// 函数**的总预算（建议调用方传 1.5~2s），内部各步（SSDP、HTTP、NAT-PMP、PCP）都另有
/// 更短的单步上限，且整体被 `tokio::time::timeout(timeout, ..)` 兜住，不会超时。
///
/// 成功返回的映射已登记到进程级登记表：调用方应保留 [`MappedPort`] 并在不再需要时
/// 调用 [`MappedPort::release`]；即使忘记调用，进程退出钩子也会同步撤销。
///
/// `local_port == 0` 或 `timeout == 0` 时直接返回 `None`。
pub(crate) async fn map_udp_port(local_port: u16, timeout: Duration) -> Option<MappedPort> {
    if local_port == 0 || timeout.is_zero() {
        return None;
    }
    let mut mapped = tokio::time::timeout(timeout, map_udp_port_inner(local_port, timeout))
        .await
        .ok()
        .flatten()?;
    mapped.id = register_cleanup(mapped.cleanup.clone());
    Some(mapped)
}

/// [`map_udp_port`] 的主体（不含总超时包裹）。
async fn map_udp_port_inner(local_port: u16, total: Duration) -> Option<MappedPort> {
    let ssdp_budget = (total / 2).min(SSDP_MAX_WAIT);
    let Some(discovery) = discover_ssdp(ssdp_budget).await else {
        tracing::debug!(target: "remote::mapped", "SSDP 未发现 IGD 网关，跳过 UPnP/NAT-PMP/PCP");
        return None;
    };
    let gateway_ip = discovery.gateway_ip;
    let fallback_ip = Some(discovery.desc_addr.ip());

    if let Some(mapped) = try_upnp(
        local_port,
        gateway_ip,
        fallback_ip,
        &discovery.location,
        discovery.desc_addr,
    )
    .await
    {
        tracing::debug!(target: "remote::mapped", mapped = ?mapped, "UPnP IGD 端口映射成功");
        return Some(mapped);
    }
    if let Some(mapped) = try_natpmp(local_port, gateway_ip).await {
        tracing::debug!(target: "remote::mapped", mapped = ?mapped, "NAT-PMP 端口映射成功");
        return Some(mapped);
    }
    if let Some(mapped) = try_pcp(local_port, gateway_ip).await {
        tracing::debug!(target: "remote::mapped", mapped = ?mapped, "PCP 端口映射成功");
        return Some(mapped);
    }
    tracing::debug!(target: "remote::mapped", "UPnP IGD / NAT-PMP / PCP 均未取得端口映射");
    None
}

// ---------------------------------------------------------------------------
// SSDP 发现
// ---------------------------------------------------------------------------

/// 一次成功的 SSDP 发现结果。
#[derive(Debug, Clone)]
struct SsdpDiscovery {
    /// IGD 描述服务（`LOCATION`）的 host:port。
    desc_addr: SocketAddr,
    /// `LOCATION` 头原文（`http://...`）。
    location: String,
    /// 响应来源 IP（即网关 IP），供 NAT-PMP / PCP 使用。
    gateway_ip: IpAddr,
}

/// 发 SSDP `M-SEARCH` 并在 `budget` 内等待第一个有效的 `LOCATION` 响应。
///
/// 预算内会以 [`UDP_RETRY_INTERVAL`] 重发请求（`MX: 1` 允许设备延迟最多 1s 应答，单发
/// 容易漏掉慢设备）。无响应返回 `None`。
/// 本机可作为 SSDP 源地址的 IPv4 判定：排除回环 / 未指定 / 链路本地 / 组播 / 广播。
fn is_ssdp_candidate(ip: Ipv4Addr) -> bool {
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
}

/// 枚举本机可用的 IPv4 接口地址（SSDP 源候选，去重排序保证可复现）。
///
/// **不能只用一个未绑定的通配 socket 发 M-SEARCH**：多宿主 Windows 上 `224.0.0.0/4`
/// 的路由选择不看默认路由 metric，可能优先走一条未连接的虚拟/以太网接口；M-SEARCH 从
/// 错误接口发出，网关永远收不到，UPnP / NAT-PMP / PCP 会全部静默跳过（表现就是「启动后
/// 没有注册 UPnP」）。对每个本地 IPv4 各绑一个 socket 发送，用源地址钉住出口接口。
fn ssdp_local_ipv4_addrs() -> Vec<Ipv4Addr> {
    let mut addrs: Vec<Ipv4Addr> = get_if_addrs::get_if_addrs().map_or_else(
        |_| Vec::new(),
        |ifaces| {
            ifaces
                .into_iter()
                .filter_map(|iface| match iface.addr {
                    get_if_addrs::IfAddr::V4(v4) if !iface.is_loopback() => Some(v4.ip),
                    _ => None,
                })
                .filter(|ip| is_ssdp_candidate(*ip))
                .collect()
        },
    );
    addrs.sort();
    addrs.dedup();
    addrs
}

/// 为每个本地 IPv4 建一个绑定到该地址的 UDP socket（枚举不到时退回通配 socket）。
async fn ssdp_sockets() -> Vec<Arc<UdpSocket>> {
    let mut sockets = Vec::new();
    for ip in ssdp_local_ipv4_addrs() {
        if let Ok(sock) = UdpSocket::bind(SocketAddrV4::new(ip, 0)).await {
            sockets.push(Arc::new(sock));
        }
    }
    if sockets.is_empty() {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await {
            sockets.push(Arc::new(sock));
        }
    }
    sockets
}

async fn discover_ssdp(budget: Duration) -> Option<SsdpDiscovery> {
    if budget.is_zero() {
        return None;
    }
    let sockets = ssdp_sockets().await;
    if sockets.is_empty() {
        return None;
    }
    for sock in &sockets {
        let _ = sock.send_to(SSDP_MSEARCH.as_bytes(), SSDP_MULTICAST).await;
    }
    let mut recv_tasks = tokio::task::JoinSet::new();
    for sock in &sockets {
        let sock = Arc::clone(sock);
        recv_tasks.spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                let Ok((n, src)) = sock.recv_from(&mut buf).await else {
                    return None;
                };
                let text = String::from_utf8_lossy(&buf[..n]);
                if let Some((desc_addr, location)) = parse_ssdp_response(&text, src.ip()) {
                    return Some(SsdpDiscovery {
                        desc_addr,
                        location,
                        gateway_ip: src.ip(),
                    });
                }
            }
        });
    }
    let deadline = Instant::now() + budget;
    let mut next_resend = Instant::now() + UDP_RETRY_INTERVAL;
    let found = loop {
        tokio::select! {
            joined = recv_tasks.join_next() => match joined {
                Some(Ok(Some(found))) => break Some(found),
                // 某接口的收包任务结束（socket 错）或所有任务都已结束：继续等其余或在 deadline 收尾。
                Some(_) => {}
                None => break None,
            },
            () = tokio::time::sleep_until(next_resend) => {
                if Instant::now() >= deadline {
                    break None;
                }
                for sock in &sockets {
                    let _ = sock.send_to(SSDP_MSEARCH.as_bytes(), SSDP_MULTICAST).await;
                }
                next_resend = Instant::now() + UDP_RETRY_INTERVAL;
            }
            () = tokio::time::sleep_until(deadline) => break None,
        }
    };
    recv_tasks.abort_all();
    found
}

// ---------------------------------------------------------------------------
// 纯解析 / 编码函数（供单测直接覆盖）
// ---------------------------------------------------------------------------

/// 解析后的 HTTP URL（仅支持 `http://`，不支持 https / 认证段 / fragment）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedUrl {
    /// 主机原文（不含 IPv6 方括号），可能是 IPv4 字面量或主机名。
    pub host: String,
    /// 端口（缺省 80）。
    pub port: u16,
    /// 路径（以 `/` 开头，含查询串；缺省 `/`）。
    pub path: String,
}

impl ParsedUrl {
    /// `host:port` 形式（IPv6 字面量自动加方括号）。
    fn authority(&self) -> String {
        let (host, port) = (self.host.as_str(), self.port);
        if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        }
    }

    /// 解析出可连接的 `SocketAddr`：`host` 是 IP 字面量则直接用；否则（主机名）退回
    /// `fallback_host`（通常取 SSDP 响应来源 IP）；两者都没有则失败。
    fn socket_addr(&self, fallback_host: Option<IpAddr>) -> Option<SocketAddr> {
        let ip = match self.host.parse::<IpAddr>() {
            Ok(ip) => ip,
            Err(_) => fallback_host?,
        };
        Some(SocketAddr::new(ip, self.port))
    }
}

/// **纯函数**：解析 `http://host[:port][/path]`。
///
/// scheme 大小写不敏感；主机名 / IPv4 字面量 / `[IPv6]` 均接受；缺省端口 80、缺省路径
/// `/`。非 `http://`、空主机、非法端口均返回 `None`。
#[must_use]
pub(crate) fn parse_http_url(url: &str) -> Option<ParsedUrl> {
    let trimmed = url.trim();
    let prefix = trimmed.get(..7)?;
    if !prefix.eq_ignore_ascii_case("http://") {
        return None;
    }
    let rest = trimmed.get(7..)?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (rest.get(..idx)?, rest.get(idx..)?),
        None => (rest, "/"),
    };
    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        // IPv6 字面量：[addr] 或 [addr]:port
        let end = after_bracket.find(']')?;
        let host = after_bracket.get(..end)?;
        let tail = after_bracket.get(end + 1..)?;
        let port = if tail.is_empty() {
            80
        } else {
            tail.strip_prefix(':')?.parse::<u16>().ok()?
        };
        (host, port)
    } else if let Some((host, port_text)) = authority.rsplit_once(':') {
        (host, port_text.parse::<u16>().ok()?)
    } else {
        (authority, 80)
    };
    if host.is_empty() {
        return None;
    }
    Some(ParsedUrl {
        host: host.to_string(),
        port,
        path: path.to_string(),
    })
}

/// **纯函数**：把 `reference`（`controlURL` 等）相对 `base`（`URLBase` 或 `LOCATION`）
/// 解析成绝对 URL。
///
/// - `reference` 本身是 `http://...` → 原样返回；
/// - `//host/path` → 补 `http:` 协议；
/// - `/path` → 拼到 `base` 的 `scheme://host:port` 后；
/// - 其它相对路径 → 拼到 `base` 的目录部分后。
#[must_use]
pub(crate) fn resolve_url(base: &str, reference: &str) -> Option<String> {
    let reference = reference.trim();
    if reference.is_empty() {
        return None;
    }
    if reference
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    {
        return Some(reference.to_string());
    }
    let base_url = parse_http_url(base)?;
    let authority = base_url.authority();
    if reference.starts_with("//") {
        return Some(format!("http:{reference}"));
    }
    if reference.starts_with('/') {
        return Some(format!("http://{authority}{reference}"));
    }
    let dir = match base_url.path.rfind('/') {
        Some(idx) => base_url.path.get(..=idx)?,
        None => "/",
    };
    Some(format!("http://{authority}{dir}{reference}"))
}

/// **纯函数**：解析 SSDP `M-SEARCH` 响应文本，提取 `LOCATION` 的 URL 与描述服务地址。
///
/// 返回 `(desc_addr, location)`：
/// - `desc_addr` 为 `LOCATION` 里 `host:port` 的地址；若 `LOCATION` 的 host 是主机名
///   （非 IP 字面量），则用 `source`（响应来源 IP，即网关 IP）兜底，仅用于连接；
/// - `location` 为 `LOCATION` 头原文，供后续 `HTTP GET` 与相对 URL 解析。
///
/// 头名大小写不敏感（`LOCATION:` / `location:`），行尾兼容 `\r\n` 与 `\n`。
#[must_use]
pub(crate) fn parse_ssdp_response(text: &str, source: IpAddr) -> Option<(SocketAddr, String)> {
    for line in text.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("location") {
            continue;
        }
        let location = value.trim();
        let parsed = parse_http_url(location)?;
        let addr = parsed.socket_addr(Some(source))?;
        return Some((addr, location.to_string()));
    }
    None
}

/// IGD 服务定位结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IgdTarget {
    /// 服务的 `serviceType` 全文（如 `urn:schemas-upnp-org:service:WANIPConnection:1`），
    /// 用于拼 SOAPAction 与 SOAP body 的命名空间。
    pub service_type: String,
    /// 已解析为绝对地址的 `controlURL`（相对 `URLBase` / `LOCATION` 解析后）。
    pub control_url: String,
    /// `controlURL` 的 host:port（主机名时用 `fallback_ip` 兜底），SOAP 请求直连它。
    pub addr: SocketAddr,
}

/// **纯函数**：解析 IGD 描述 XML，找出 `WANIPConnection`（优先）或 `WANPPPConnection`
/// 服务的 `controlURL` 并解析为绝对地址。
///
/// - `URLBase` 存在且为 `http://` 时作为相对 URL 的基；否则以 `location`（描述 XML 的
///   URL）为基；
/// - `fallback_ip` 是 `location` 主机为域名时的连接兜底地址（调用方传 SSDP 来源 IP）；
/// - 同时存在两种服务时优先 `WANIPConnection`；都没有返回 `None`。
#[must_use]
pub(crate) fn parse_igd_description(
    xml: &str,
    location: &str,
    fallback_ip: Option<IpAddr>,
) -> Option<IgdTarget> {
    let location_url = parse_http_url(location)?;
    let fallback_ip = location_url.host.parse::<IpAddr>().ok().or(fallback_ip);
    let url_base = extract_tag_text(xml, "URLBase").filter(|text| {
        text.get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    });
    let base = url_base.as_deref().unwrap_or(location);

    let mut ip_target: Option<IgdTarget> = None;
    let mut ppp_target: Option<IgdTarget> = None;
    let mut cursor = 0usize;
    while let Some((start, end)) = find_element_range(xml, "service", cursor) {
        cursor = end;
        let Some(block) = xml.get(start..end) else {
            break;
        };
        let Some(service_type) = extract_tag_text(block, "serviceType") else {
            continue;
        };
        let is_ip = service_type.contains("WANIPConnection");
        let is_ppp = service_type.contains("WANPPPConnection");
        if !is_ip && !is_ppp {
            continue;
        }
        let Some(control) = extract_tag_text(block, "controlURL") else {
            continue;
        };
        let Some(control_url) = resolve_url(base, &control) else {
            continue;
        };
        let Some(parsed) = parse_http_url(&control_url) else {
            continue;
        };
        let Some(addr) = parsed.socket_addr(fallback_ip) else {
            continue;
        };
        let target = IgdTarget {
            service_type,
            control_url,
            addr,
        };
        if is_ip {
            ip_target = Some(target);
            break;
        }
        if ppp_target.is_none() {
            ppp_target = Some(target);
        }
    }
    ip_target.or(ppp_target)
}

/// **纯函数**：从 SOAP `GetExternalIPAddress` 响应中提取 `<NewExternalIPAddress>` IP。
///
/// 支持带命名空间前缀（`<u:NewExternalIPAddress>`）与带属性的开标签；解析失败、空值或
/// 未指定地址（`0.0.0.0` / `::`）返回 `None`。
#[must_use]
pub(crate) fn parse_external_ip_response(xml: &str) -> Option<IpAddr> {
    let text = extract_tag_text(xml, "NewExternalIPAddress")?;
    let ip = text.parse::<IpAddr>().ok()?;
    if ip.is_unspecified() {
        None
    } else {
        Some(ip)
    }
}

/// **纯函数**：判定 `AddPortMapping` 调用是否成功。
///
/// 判定规则：**HTTP 200 且响应中不含 SOAP Fault / `<errorCode>`** 即视为成功。
/// 理由：规范里成功响应是空的 `<u:AddPortMappingResponse/>`（没有
/// `<NewPortMappingDescription>` 元素），不同固件还会附带或不附带该描述元素、甚至返回
/// 空 body；而失败时网关必然返回 `<errorCode>`（通常在 SOAP Fault 里，个别固件仍回
/// 200）。因此「200 且无 errorCode/Fault」比「必须出现某元素」兼容性更好。
#[must_use]
pub(crate) fn add_port_mapping_succeeded(status: u16, body: &str) -> bool {
    if status != 200 {
        return false;
    }
    !(body.contains("errorCode") || body.contains(":Fault") || body.contains("<Fault"))
}

/// **纯函数**：编码 NAT-PMP 端口映射请求（RFC 6886，12 字节）。
///
/// 布局：`version(0) | op | reserved(u16=0) | internal_port(u16 BE) |
/// suggested_external_port(u16 BE) | lifetime(u32 BE)`。
/// `op` 取 [`NATPMP_OP_UDP`]（1）或 2（TCP，本模块不使用，保留供测试）。
#[must_use]
pub(crate) fn encode_natpmp_request(
    op: u8,
    internal_port: u16,
    suggested_external_port: u16,
    lifetime_secs: u32,
) -> [u8; 12] {
    let internal = internal_port.to_be_bytes();
    let suggested = suggested_external_port.to_be_bytes();
    let lifetime = lifetime_secs.to_be_bytes();
    [
        NATPMP_VERSION,
        op,
        0,
        0,
        internal[0],
        internal[1],
        suggested[0],
        suggested[1],
        lifetime[0],
        lifetime[1],
        lifetime[2],
        lifetime[3],
    ]
}

/// **纯函数**：编码 NAT-PMP「请求网关外部地址」（RFC 6886，2 字节：`version=0, op=0`）。
#[must_use]
pub(crate) fn encode_natpmp_external_address_request() -> [u8; 2] {
    [NATPMP_VERSION, NATPMP_OP_EXTERNAL_ADDRESS]
}

/// **纯函数**：解析 NAT-PMP 外部地址响应（RFC 6886，12 字节）。
///
/// 布局：`version(0) | op(128) | result_code(u16) | epoch(u32) | external_ipv4(4)`。
/// 仅当 `version==0`、`op==128`、`result_code==0` 且外部 IP 非 `0.0.0.0` 时成功。
#[must_use]
pub(crate) fn parse_natpmp_external_address(buf: &[u8]) -> Option<Ipv4Addr> {
    if buf.len() < 12 {
        return None;
    }
    if buf[0] != NATPMP_VERSION {
        return None;
    }
    if buf[1] != NATPMP_OP_EXTERNAL_ADDRESS.checked_add(128)? {
        return None;
    }
    if read_u16_be(buf, 2)? != 0 {
        return None;
    }
    let octets: [u8; 4] = buf.get(8..12)?.try_into().ok()?;
    let ip = Ipv4Addr::from(octets);
    if ip.is_unspecified() {
        None
    } else {
        Some(ip)
    }
}

/// NAT-PMP 端口映射响应解析结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NatPmpMapping {
    /// 网关回显的本机内部端口。
    pub internal_port: u16,
    /// 网关分配的外部端口。
    pub external_port: u16,
    /// 租约时长（由网关给出）。
    pub lifetime: Duration,
}

/// **纯函数**：解析 NAT-PMP 端口映射响应（RFC 6886，16 字节）。
///
/// 布局：`version(0) | op(128+op) | result_code(u16) | epoch(u32) |
/// internal_port(u16 BE) | mapped_external_port(u16 BE) | lifetime(u32 BE)`。
/// 仅当 `version==0`、`op == 128 + expected_op`、`result_code==0` 且
/// `mapped_external_port != 0` 时成功；失败结果码一律返回 `None`。
#[must_use]
pub(crate) fn parse_natpmp_mapping_response(buf: &[u8], expected_op: u8) -> Option<NatPmpMapping> {
    if buf.len() < 16 {
        return None;
    }
    if buf[0] != NATPMP_VERSION {
        return None;
    }
    if buf[1].checked_sub(128) != Some(expected_op) {
        return None;
    }
    if read_u16_be(buf, 2)? != 0 {
        return None;
    }
    let internal_port = read_u16_be(buf, 8)?;
    let external_port = read_u16_be(buf, 10)?;
    if external_port == 0 {
        return None;
    }
    let lifetime_secs = read_u32_be(buf, 12)?;
    Some(NatPmpMapping {
        internal_port,
        external_port,
        lifetime: Duration::from_secs(u64::from(lifetime_secs)),
    })
}

/// PCP `MAP` 响应解析结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PcpMapping {
    /// 网关分配的外部 IPv4 地址。
    pub external_ip: Ipv4Addr,
    /// 网关分配的外部端口。
    pub external_port: u16,
    /// 租约时长（由网关给出）。
    pub lifetime: Duration,
}

/// **纯函数**：编码 PCP `MAP` 请求（RFC 6887，24 字节头 + 36 字节 MAP 负载 = 60 字节）。
///
/// - 头：`version(2) | R=0,opcode=1 | reserved(u16=0) | lifetime(u32 BE) | client_ip(16)`；
///   客户端 IPv4 以 IPv4-mapped（`::ffff:a.b.c.d`）编码；
/// - MAP 负载：`nonce(12) | protocol(17=UDP) | reserved(3) | internal_port(u16 BE) |
///   suggested_external_port(u16 BE) | suggested_external_ip(16)`，建议外部 IP 全 0
///   （RFC 6887：无偏好时置零）。
#[must_use]
pub(crate) fn encode_pcp_map_request(
    client_ip: Ipv4Addr,
    internal_port: u16,
    suggested_external_port: u16,
    lifetime_secs: u32,
    nonce: [u8; 12],
) -> [u8; 60] {
    let mut packet = [0u8; 60];
    packet[0] = PCP_VERSION;
    packet[1] = PCP_OPCODE_MAP;
    packet[4..8].copy_from_slice(&lifetime_secs.to_be_bytes());
    packet[8..24].copy_from_slice(&v4_mapped_bytes(client_ip));
    packet[24..36].copy_from_slice(&nonce);
    packet[36] = PCP_PROTOCOL_UDP;
    packet[40..42].copy_from_slice(&internal_port.to_be_bytes());
    packet[42..44].copy_from_slice(&suggested_external_port.to_be_bytes());
    packet
}

/// **纯函数**：解析 PCP `MAP` 响应（RFC 6887，24 字节头 + 36 字节 MAP 负载）。
///
/// 仅接受：`version==2`、`R=1 & opcode=1`、`result_code==0`（SUCCESS）、nonce 与请求
/// 一致、协议为 UDP、回显的内部端口等于请求端口、分配的外部端口非 0、分配的外部 IP 为
/// IPv4（IPv4-mapped 或 IPv4-compatible 形式）且非 `0.0.0.0`。任何错误码返回 `None`。
#[must_use]
pub(crate) fn parse_pcp_map_response(
    buf: &[u8],
    nonce: [u8; 12],
    internal_port: u16,
) -> Option<PcpMapping> {
    if buf.len() < 60 {
        return None;
    }
    if buf[0] != PCP_VERSION || buf[1] != PCP_MAP_RESPONSE_HEADER {
        return None;
    }
    if buf[3] != 0 {
        return None;
    }
    let lifetime_secs = read_u32_be(buf, 4)?;
    let reply_nonce: [u8; 12] = buf.get(24..36)?.try_into().ok()?;
    if reply_nonce != nonce {
        return None;
    }
    if *buf.get(36)? != PCP_PROTOCOL_UDP {
        return None;
    }
    if read_u16_be(buf, 40)? != internal_port {
        return None;
    }
    let external_port = read_u16_be(buf, 42)?;
    if external_port == 0 {
        return None;
    }
    let ip_bytes: [u8; 16] = buf.get(44..60)?.try_into().ok()?;
    let external_ip = ipv4_from_pcp_bytes(&ip_bytes)?;
    Some(PcpMapping {
        external_ip,
        external_port,
        lifetime: Duration::from_secs(u64::from(lifetime_secs)),
    })
}

/// 构造 `AddPortMapping` 的 SOAP 参数 XML。
///
/// 所有值都是端口 / 数字 / 点分 IPv4 / 固定描述串，无需 XML 转义。
fn build_add_port_mapping_args(local_ip: Ipv4Addr, local_port: u16) -> String {
    format!(
        concat!(
            "<NewRemoteHost></NewRemoteHost>",
            "<NewExternalPort>{port}</NewExternalPort>",
            "<NewProtocol>UDP</NewProtocol>",
            "<NewInternalPort>{port}</NewInternalPort>",
            "<NewInternalClient>{ip}</NewInternalClient>",
            "<NewEnabled>1</NewEnabled>",
            "<NewPortMappingDescription>rust-tunnel-p2p</NewPortMappingDescription>",
            "<NewLeaseDuration>{lease}</NewLeaseDuration>"
        ),
        port = local_port,
        ip = local_ip,
        lease = MAPPING_LEASE_SECS,
    )
}

// ---------------------------------------------------------------------------
// UPnP IGD
// ---------------------------------------------------------------------------

/// 尝试 UPnP IGD：拉描述 XML → 找 WAN*Connection 控制 URL → 查外部 IP → 加端口映射。
async fn try_upnp(
    local_port: u16,
    gateway_ip: IpAddr,
    fallback_ip: Option<IpAddr>,
    location: &str,
    desc_addr: SocketAddr,
) -> Option<MappedPort> {
    let location_url = parse_http_url(location)?;
    let (status, body) = http_request(
        desc_addr,
        "GET",
        &location_url.path,
        &[("Accept", "text/xml")],
        "",
        HTTP_TIMEOUT,
    )
    .await?;
    if status != 200 {
        return None;
    }
    let target = parse_igd_description(&body, location, fallback_ip)?;
    let local_ip = local_ipv4_toward(gateway_ip).await?;

    let (status, body) = soap_call(&target, "GetExternalIPAddress", "").await?;
    if status != 200 {
        return None;
    }
    let external_ip = parse_external_ip_response(&body)?;

    let args = build_add_port_mapping_args(local_ip, local_port);
    let (status, body) = soap_call(&target, "AddPortMapping", &args).await?;
    if !add_port_mapping_succeeded(status, &body) {
        return None;
    }
    Some(MappedPort {
        external: SocketAddr::new(external_ip, local_port),
        local_port,
        lease: MAPPING_LEASE,
        cleanup: MappingCleanup::Upnp { target, local_port },
        id: 0,
    })
}

/// 构造 `DeletePortMapping` 的 SOAP 参数 XML（删除的就是申请时用的外部端口 / UDP）。
fn build_delete_port_mapping_args(local_port: u16) -> String {
    format!(
        concat!(
            "<NewRemoteHost></NewRemoteHost>",
            "<NewExternalPort>{port}</NewExternalPort>",
            "<NewProtocol>UDP</NewProtocol>"
        ),
        port = local_port,
    )
}

/// 构造 SOAP 1.1 调用的 `(SOAPAction 头, 信封 XML)`。
fn build_soap_request(target: &IgdTarget, action: &str, args: &str) -> (String, String) {
    let envelope = format!(
        concat!(
            r#"<?xml version="1.0"?>"#,
            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" "#,
            r#"s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">"#,
            r#"<s:Body><u:{action} xmlns:u="{service}">{args}</u:{action}></s:Body></s:Envelope>"#
        ),
        action = action,
        service = target.service_type.as_str(),
        args = args,
    );
    let soap_action = format!(
        "\"{service}#{action}\"",
        service = target.service_type.as_str(),
        action = action,
    );
    (soap_action, envelope)
}

/// 发一个 SOAP 1.1 调用到 IGD 的 `controlURL`（`SOAPAction` 与 body 命名空间取
/// `service_type`）。
async fn soap_call(target: &IgdTarget, action: &str, args: &str) -> Option<(u16, String)> {
    let control_url = parse_http_url(&target.control_url)?;
    let (soap_action, envelope) = build_soap_request(target, action, args);
    let headers = [
        ("Content-Type", "text/xml; charset=\"utf-8\""),
        ("SOAPAction", soap_action.as_str()),
    ];
    http_request(
        target.addr,
        "POST",
        &control_url.path,
        &headers,
        &envelope,
        HTTP_TIMEOUT,
    )
    .await
}

/// [`soap_call`] 的同步版本（进程退出钩子用，预算为 [`CLEANUP_TIMEOUT`]）。
fn soap_call_blocking(target: &IgdTarget, action: &str, args: &str) -> Option<(u16, String)> {
    let control_url = parse_http_url(&target.control_url)?;
    let (soap_action, envelope) = build_soap_request(target, action, args);
    let headers = [
        ("Content-Type", "text/xml; charset=\"utf-8\""),
        ("SOAPAction", soap_action.as_str()),
    ];
    http_request_blocking(
        target.addr,
        "POST",
        &control_url.path,
        &headers,
        &envelope,
        CLEANUP_TIMEOUT,
    )
}

/// 求本机通往 `gateway_ip` 的本地 IPv4 地址。
///
/// 首选：绑定 UDP 通配地址后 `connect` 网关（不发包，只让内核选路），读 `local_addr`；
/// 回退：枚举本机网卡取第一个私网 IPv4。两者都失败返回 `None`。
async fn local_ipv4_toward(gateway_ip: IpAddr) -> Option<Ipv4Addr> {
    let probed = match gateway_ip {
        IpAddr::V4(_) => probe_local_ipv4(SocketAddr::new(gateway_ip, 1900)).await,
        IpAddr::V6(_) => None,
    };
    probed.or_else(find_private_ipv4)
}

/// 通过 `UDP connect` 探测内核为通往 `gateway` 选出的源 IPv4（不会真正发包）。
async fn probe_local_ipv4(gateway: SocketAddr) -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    socket.connect(gateway).await.ok()?;
    let local = socket.local_addr().ok()?;
    let IpAddr::V4(v4) = local.ip() else {
        return None;
    };
    if v4.is_unspecified() {
        None
    } else {
        Some(v4)
    }
}

/// 枚举本机网卡，返回第一个非回环 / 非链路本地的私网 IPv4；没有私网地址时退回第一个
/// 可用 IPv4。
fn find_private_ipv4() -> Option<Ipv4Addr> {
    let interfaces = get_if_addrs::get_if_addrs().ok()?;
    let mut fallback: Option<Ipv4Addr> = None;
    for iface in interfaces {
        if iface.is_loopback() {
            continue;
        }
        let get_if_addrs::IfAddr::V4(v4) = iface.addr else {
            continue;
        };
        let ip = v4.ip;
        if ip.is_loopback() || ip.is_unspecified() || ip.is_link_local() || ip.is_multicast() {
            continue;
        }
        if ip.is_private() {
            return Some(ip);
        }
        if fallback.is_none() {
            fallback = Some(ip);
        }
    }
    fallback
}

// ---------------------------------------------------------------------------
// NAT-PMP
// ---------------------------------------------------------------------------

/// 尝试 NAT-PMP：先取网关外部地址（op=0），再申请 UDP 映射（op=1）。
async fn try_natpmp(local_port: u16, gateway_ip: IpAddr) -> Option<MappedPort> {
    // NAT-PMP 仅定义在 IPv4 上。
    if !gateway_ip.is_ipv4() {
        return None;
    }
    let socket = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    socket
        .connect(SocketAddr::new(gateway_ip, NATPMP_PORT))
        .await
        .ok()?;

    // 1. 外部地址
    let request = encode_natpmp_external_address_request();
    let reply = udp_exchange(&socket, &request, NATPMP_TIMEOUT, |packet| {
        is_natpmp_reply(packet, NATPMP_OP_EXTERNAL_ADDRESS, 12)
    })
    .await?;
    let external_ip = parse_natpmp_external_address(&reply)?;

    // 2. UDP 端口映射
    let request = encode_natpmp_request(NATPMP_OP_UDP, local_port, local_port, MAPPING_LEASE_SECS);
    let reply = udp_exchange(&socket, &request, NATPMP_TIMEOUT, |packet| {
        is_natpmp_reply(packet, NATPMP_OP_UDP, 16)
    })
    .await?;
    let mapping = parse_natpmp_mapping_response(&reply, NATPMP_OP_UDP)?;
    // RFC 6886 要求响应回显请求的内部端口；不符说明串包或网关异常。
    if mapping.internal_port != local_port {
        return None;
    }
    let lease = if mapping.lifetime.is_zero() {
        MAPPING_LEASE
    } else {
        mapping.lifetime
    };
    Some(MappedPort {
        external: SocketAddr::new(IpAddr::V4(external_ip), mapping.external_port),
        local_port,
        lease,
        cleanup: MappingCleanup::NatPmp {
            gateway_ip,
            local_port,
        },
        id: 0,
    })
}

/// 判定 NAT-PMP 响应是否成功（版本 0、opcode = 128 + `expected_op`、结果码 0）。
#[must_use]
fn natpmp_reply_succeeded(buf: &[u8], expected_op: u8) -> bool {
    buf.len() >= 4
        && buf.first() == Some(&NATPMP_VERSION)
        && buf.get(1).copied() == expected_op.checked_add(128)
        && read_u16_be(buf, 2) == Some(0)
}

/// 异步撤销 NAT-PMP 映射：向网关发 lifetime=0 的 UDP 映射请求。
async fn release_natpmp_async(gateway_ip: IpAddr, local_port: u16) -> bool {
    if !gateway_ip.is_ipv4() {
        return false;
    }
    let Ok(socket) = UdpSocket::bind("0.0.0.0:0").await else {
        return false;
    };
    if socket
        .connect(SocketAddr::new(gateway_ip, NATPMP_PORT))
        .await
        .is_err()
    {
        return false;
    }
    let request = encode_natpmp_request(NATPMP_OP_UDP, local_port, 0, 0);
    let Some(reply) = udp_exchange(&socket, &request, CLEANUP_TIMEOUT, |packet| {
        is_natpmp_reply(packet, NATPMP_OP_UDP, 16)
    })
    .await
    else {
        return false;
    };
    natpmp_reply_succeeded(&reply, NATPMP_OP_UDP)
}

/// [`release_natpmp_async`] 的同步版本（进程退出钩子用）。
fn release_natpmp_blocking(gateway_ip: IpAddr, local_port: u16) -> bool {
    if !gateway_ip.is_ipv4() {
        return false;
    }
    let Ok(socket) = StdUdpSocket::bind("0.0.0.0:0") else {
        return false;
    };
    if socket
        .connect(SocketAddr::new(gateway_ip, NATPMP_PORT))
        .is_err()
    {
        return false;
    }
    let request = encode_natpmp_request(NATPMP_OP_UDP, local_port, 0, 0);
    let Some(reply) = udp_exchange_blocking(&socket, &request, CLEANUP_TIMEOUT, |packet| {
        is_natpmp_reply(packet, NATPMP_OP_UDP, 16)
    }) else {
        return false;
    };
    natpmp_reply_succeeded(&reply, NATPMP_OP_UDP)
}

/// 判定一个 UDP 报文是否是 `op` 对应的 NAT-PMP 响应（版本 0，opcode = 128 + op）。
fn is_natpmp_reply(packet: &[u8], op: u8, min_len: usize) -> bool {
    packet.len() >= min_len
        && packet.first() == Some(&NATPMP_VERSION)
        && packet.get(1).copied() == op.checked_add(128)
}

// ---------------------------------------------------------------------------
// PCP（RFC 6887，简化 MAP）
// ---------------------------------------------------------------------------

/// 尝试 PCP `MAP`：仅支持 IPv4 客户端（v4-mapped 编码）的 UDP 映射，不带 option。
async fn try_pcp(local_port: u16, gateway_ip: IpAddr) -> Option<MappedPort> {
    if !gateway_ip.is_ipv4() {
        return None;
    }
    let client_ip = local_ipv4_toward(gateway_ip).await?;
    let nonce: [u8; 12] = rand::random();
    let request =
        encode_pcp_map_request(client_ip, local_port, local_port, MAPPING_LEASE_SECS, nonce);
    let socket = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    socket
        .connect(SocketAddr::new(gateway_ip, NATPMP_PORT))
        .await
        .ok()?;
    let reply = udp_exchange(&socket, &request, PCP_TIMEOUT, |packet| {
        packet.len() >= 24
            && packet.first() == Some(&PCP_VERSION)
            && packet.get(1) == Some(&PCP_MAP_RESPONSE_HEADER)
    })
    .await?;
    let mapping = parse_pcp_map_response(&reply, nonce, local_port)?;
    let lease = if mapping.lifetime.is_zero() {
        MAPPING_LEASE
    } else {
        mapping.lifetime
    };
    Some(MappedPort {
        external: SocketAddr::new(IpAddr::V4(mapping.external_ip), mapping.external_port),
        local_port,
        lease,
        cleanup: MappingCleanup::Pcp {
            gateway_ip,
            client_ip,
            nonce,
            local_port,
        },
        id: 0,
    })
}

/// 判定 PCP `MAP` 响应是否成功（版本 2、R=1/opcode=1、结果码 0、nonce 与内部端口一致）。
#[must_use]
fn pcp_reply_succeeded(buf: &[u8], nonce: &[u8; 12], internal_port: u16) -> bool {
    if buf.len() < 60 {
        return false;
    }
    if buf[0] != PCP_VERSION || buf[1] != PCP_MAP_RESPONSE_HEADER || buf[3] != 0 {
        return false;
    }
    let Some(reply_nonce) = buf.get(24..36) else {
        return false;
    };
    if reply_nonce != nonce || buf.get(36) != Some(&PCP_PROTOCOL_UDP) {
        return false;
    }
    read_u16_be(buf, 40) == Some(internal_port)
}

/// 异步撤销 PCP 映射：发 lifetime=0 的 `MAP` 请求（同 nonce，RFC 6887 的删除语义）。
async fn release_pcp_async(
    gateway_ip: IpAddr,
    client_ip: Ipv4Addr,
    local_port: u16,
    nonce: [u8; 12],
) -> bool {
    if !gateway_ip.is_ipv4() {
        return false;
    }
    let Ok(socket) = UdpSocket::bind("0.0.0.0:0").await else {
        return false;
    };
    if socket
        .connect(SocketAddr::new(gateway_ip, NATPMP_PORT))
        .await
        .is_err()
    {
        return false;
    }
    let request = encode_pcp_map_request(client_ip, local_port, 0, 0, nonce);
    let Some(reply) = udp_exchange(&socket, &request, CLEANUP_TIMEOUT, |packet| {
        packet.len() >= 24
            && packet.first() == Some(&PCP_VERSION)
            && packet.get(1) == Some(&PCP_MAP_RESPONSE_HEADER)
    })
    .await
    else {
        return false;
    };
    pcp_reply_succeeded(&reply, &nonce, local_port)
}

/// [`release_pcp_async`] 的同步版本（进程退出钩子用）。
fn release_pcp_blocking(
    gateway_ip: IpAddr,
    client_ip: Ipv4Addr,
    local_port: u16,
    nonce: &[u8; 12],
) -> bool {
    if !gateway_ip.is_ipv4() {
        return false;
    }
    let Ok(socket) = StdUdpSocket::bind("0.0.0.0:0") else {
        return false;
    };
    if socket
        .connect(SocketAddr::new(gateway_ip, NATPMP_PORT))
        .is_err()
    {
        return false;
    }
    let request = encode_pcp_map_request(client_ip, local_port, 0, 0, *nonce);
    let Some(reply) = udp_exchange_blocking(&socket, &request, CLEANUP_TIMEOUT, |packet| {
        packet.len() >= 24
            && packet.first() == Some(&PCP_VERSION)
            && packet.get(1) == Some(&PCP_MAP_RESPONSE_HEADER)
    }) else {
        return false;
    };
    pcp_reply_succeeded(&reply, nonce, local_port)
}

// ---------------------------------------------------------------------------
// 通用 UDP / HTTP 小工具
// ---------------------------------------------------------------------------

/// 在已 `connect` 的 UDP 套接字上发 `request`，在 `budget` 内等待被 `accept` 接受的
/// 响应；期间每 [`UDP_RETRY_INTERVAL`] 重发一次。返回响应报文副本。
///
/// 被 `accept` 拒绝的报文（迟到的旧响应、无关包）会被丢弃并继续等待；`recv` 报错
/// （如 ICMP port unreachable）直接返回 `None`。
async fn udp_exchange(
    socket: &UdpSocket,
    request: &[u8],
    budget: Duration,
    accept: impl Fn(&[u8]) -> bool,
) -> Option<Vec<u8>> {
    if budget.is_zero() {
        return None;
    }
    socket.send(request).await.ok()?;
    let deadline = Instant::now() + budget;
    let mut next_resend = Instant::now() + UDP_RETRY_INTERVAL;
    let mut buf = [0u8; 512];
    loop {
        tokio::select! {
            res = socket.recv(&mut buf) => {
                match res {
                    Ok(n) => {
                        if let Some(packet) = buf.get(..n) {
                            if accept(packet) {
                                return Some(packet.to_vec());
                            }
                        }
                    }
                    Err(_) => return None,
                }
            }
            () = tokio::time::sleep_until(next_resend) => {
                if Instant::now() >= deadline {
                    return None;
                }
                socket.send(request).await.ok()?;
                next_resend = Instant::now() + UDP_RETRY_INTERVAL;
            }
            () = tokio::time::sleep_until(deadline) => return None,
        }
    }
}

/// [`udp_exchange`] 的同步版本（进程退出钩子用；在 `budget` 内按
/// [`CLEANUP_UDP_RETRY_INTERVAL`] 重发请求并等待被 `accept` 接受的响应）。
fn udp_exchange_blocking(
    socket: &StdUdpSocket,
    request: &[u8],
    budget: Duration,
    accept: impl Fn(&[u8]) -> bool,
) -> Option<Vec<u8>> {
    if budget.is_zero() {
        return None;
    }
    let start = std::time::Instant::now();
    let deadline = start + budget;
    let mut next_send = start;
    let mut buf = [0u8; 512];
    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            return None;
        }
        if now >= next_send {
            if socket.send(request).is_err() {
                return None;
            }
            next_send = now + CLEANUP_UDP_RETRY_INTERVAL;
        }
        let wait = deadline.min(next_send).saturating_duration_since(now);
        // 超时不能传 0（部分平台视为永久阻塞），至少等 1ms。
        let wait = wait.max(Duration::from_millis(1));
        if socket.set_read_timeout(Some(wait)).is_err() {
            return None;
        }
        match socket.recv(&mut buf) {
            Ok(n) => {
                if buf.get(..n).is_some_and(&accept) {
                    return buf.get(..n).map(<[u8]>::to_vec);
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return None,
        }
    }
}

/// 极简 HTTP/1.1 请求（`TcpStream` 手写），`budget` 包住连接 + 写 + 读完。
///
/// 返回 `(状态码, 响应体)`。请求固定带 `Connection: close`；`POST` 或非空 `body` 带
/// `Content-Length`。响应读取：先读到 `\r\n\r\n`，有 `Content-Length` 则读满该长度，
/// 否则读到 EOF；总量上限 [`HTTP_MAX_RESPONSE`]。
async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
    budget: Duration,
) -> Option<(u16, String)> {
    tokio::time::timeout(
        budget,
        http_request_inner(addr, method, path, headers, body),
    )
    .await
    .ok()
    .flatten()
}

/// 构造 HTTP/1.1 请求报文（异步/同步路径共用）。
fn build_http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> String {
    let path = if path.is_empty() { "/" } else { path };
    let mut request = String::with_capacity(256 + body.len());
    request.push_str(method);
    request.push(' ');
    request.push_str(path);
    request.push_str(" HTTP/1.1\r\n");
    let _ = write!(request, "Host: {addr}\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    if !body.is_empty() || method.eq_ignore_ascii_case("POST") {
        let _ = write!(request, "Content-Length: {}\r\n", body.len());
    }
    request.push_str("\r\n");
    request.push_str(body);
    request
}

/// 从已读到的 HTTP 原始响应里解析 `(状态码, 响应体)`。
fn parse_http_response(raw: &[u8]) -> Option<(u16, String)> {
    let pos = find_bytes(raw, b"\r\n\r\n")?;
    let end = pos + 4;
    let head = String::from_utf8_lossy(raw.get(..end)?);
    let status = parse_status_code(&head)?;
    let content_length = parse_content_length(&head);
    let body_bytes = raw.get(end..)?;
    let body = match content_length {
        Some(len) => body_bytes.get(..len).unwrap_or(body_bytes),
        None => body_bytes,
    };
    Some((status, String::from_utf8_lossy(body).into_owned()))
}

/// [`http_request`] 的实体（不含超时包裹）。
async fn http_request_inner(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Option<(u16, String)> {
    let mut stream = TcpStream::connect(addr).await.ok()?;
    let request = build_http_request(addr, method, path, headers, body);
    stream.write_all(request.as_bytes()).await.ok()?;
    stream.flush().await.ok()?;

    let mut raw: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_length: Option<usize> = None;
    loop {
        if raw.len() >= HTTP_MAX_RESPONSE {
            break;
        }
        let Ok(n) = stream.read(&mut chunk).await else {
            break;
        };
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
        if header_end.is_none() {
            if let Some(pos) = find_bytes(&raw, b"\r\n\r\n") {
                header_end = Some(pos + 4);
                let head = String::from_utf8_lossy(&raw[..pos]);
                content_length = parse_content_length(&head);
            }
        }
        if let (Some(end), Some(len)) = (header_end, content_length) {
            if raw.len() >= end.saturating_add(len) {
                break;
            }
        }
    }
    parse_http_response(&raw)
}

/// [`http_request`] 的同步版本（进程退出钩子用，连接/读写都受 `budget` 约束）。
fn http_request_blocking(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
    budget: Duration,
) -> Option<(u16, String)> {
    if budget.is_zero() {
        return None;
    }
    let mut stream = StdTcpStream::connect_timeout(&addr, budget).ok()?;
    stream.set_read_timeout(Some(budget)).ok()?;
    stream.set_write_timeout(Some(budget)).ok()?;
    let request = build_http_request(addr, method, path, headers, body);
    std::io::Write::write_all(&mut stream, request.as_bytes()).ok()?;
    std::io::Write::flush(&mut stream).ok()?;

    let mut raw: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_length: Option<usize> = None;
    loop {
        if raw.len() >= HTTP_MAX_RESPONSE {
            break;
        }
        let n = match std::io::Read::read(&mut stream, &mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        raw.extend_from_slice(&chunk[..n]);
        if header_end.is_none() {
            if let Some(pos) = find_bytes(&raw, b"\r\n\r\n") {
                header_end = Some(pos + 4);
                let head = String::from_utf8_lossy(&raw[..pos]);
                content_length = parse_content_length(&head);
            }
        }
        if let (Some(end), Some(len)) = (header_end, content_length) {
            if raw.len() >= end.saturating_add(len) {
                break;
            }
        }
    }
    parse_http_response(&raw)
}

/// 从 HTTP 响应头文本解析状态行里的状态码（如 `HTTP/1.1 200 OK` → `200`）。
fn parse_status_code(head: &str) -> Option<u16> {
    let first_line = head.lines().next()?;
    let mut parts = first_line.split_whitespace();
    let version = parts.next()?;
    if !version.starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse::<u16>().ok()
}

/// 从 HTTP 响应头文本解析 `Content-Length`（头名大小写不敏感）。
fn parse_content_length(head: &str) -> Option<usize> {
    for line in head.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            return value.trim().parse::<usize>().ok();
        }
    }
    None
}

/// 在字节串里查找子串首次出现的下标。
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// 读大端 `u16`（越界返回 `None`）。
fn read_u16_be(buf: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let bytes: [u8; 2] = buf.get(offset..end)?.try_into().ok()?;
    Some(u16::from_be_bytes(bytes))
}

/// 读大端 `u32`（越界返回 `None`）。
fn read_u32_be(buf: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let bytes: [u8; 4] = buf.get(offset..end)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

/// IPv4 → IPv4-mapped IPv6 的 16 字节表示（`::ffff:a.b.c.d`）。
fn v4_mapped_bytes(ip: Ipv4Addr) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[10] = 0xff;
    out[11] = 0xff;
    out[12..16].copy_from_slice(&ip.octets());
    out
}

/// 从 PCP 的 16 字节地址字段提取 IPv4（接受 IPv4-mapped 与 IPv4-compatible 形式，
/// 拒绝 `0.0.0.0` 与纯 IPv6 地址）。
fn ipv4_from_pcp_bytes(bytes: &[u8; 16]) -> Option<Ipv4Addr> {
    let mapped =
        bytes[..10].iter().all(|byte| *byte == 0) && bytes[10] == 0xff && bytes[11] == 0xff;
    let compatible = bytes[..12].iter().all(|byte| *byte == 0);
    if !(mapped || compatible) {
        return None;
    }
    let ip = Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]);
    if ip.is_unspecified() {
        None
    } else {
        Some(ip)
    }
}

/// 在 XML 中提取 `<tag>文本</tag>` 的文本（已 trim）。
///
/// 手工解析，支持带命名空间前缀的开标签（`<u:tag>`）与带属性的开标签；标签名前须是
/// `<` 或 `:`，标签名后须是 `>` 或空白（避免 `service` 误命中 `serviceType`）。
/// 自闭合标签返回空串；假设元素内不含子元素。
fn extract_tag_text(xml: &str, tag: &str) -> Option<String> {
    let mut search_from = 0usize;
    while let Some(rel) = xml.get(search_from..)?.find(tag) {
        let idx = search_from + rel;
        search_from = idx + tag.len();
        let before = xml.get(..idx).and_then(|head| head.chars().next_back());
        if !matches!(before, Some('<' | ':')) {
            continue;
        }
        let after = xml
            .get(idx + tag.len()..)
            .and_then(|tail| tail.chars().next());
        if !matches!(after, Some('>' | ' ' | '\t' | '\r' | '\n')) {
            continue;
        }
        let gt_rel = xml.get(idx + tag.len()..)?.find('>')?;
        let open_tag = xml.get(idx..idx + tag.len() + gt_rel)?;
        if open_tag.ends_with('/') {
            return Some(String::new());
        }
        let content_start = idx + tag.len() + gt_rel + 1;
        let rest = xml.get(content_start..)?;
        let close_rel = rest.find("</")?;
        let text = rest.get(..close_rel)?.trim();
        return Some(text.to_string());
    }
    None
}

/// 查找 XML 中 `<tag>...</tag>` 元素的内容字节范围（`from` 为起始搜索偏移）。
///
/// 只匹配精确的 `<tag>` / `<tag ...>` 开标签（`<tag` 后须是 `>` 或空白），并配对第一个
/// `</tag>`。返回 `(内容起点, 内容终点)`，均为 `xml` 的字节下标。
fn find_element_range(xml: &str, tag: &str, from: usize) -> Option<(usize, usize)> {
    let close_pattern = format!("</{tag}>");
    let mut pos = from;
    loop {
        let rel = xml.get(pos..)?.find('<')?;
        let idx = pos + rel;
        let after_lt = xml.get(idx + 1..)?;
        if let Some(after_name) = after_lt.strip_prefix(tag) {
            let next = after_name.chars().next()?;
            if next == '>' || next.is_whitespace() {
                let gt_rel = xml.get(idx..)?.find('>')?;
                let content_start = idx + gt_rel + 1;
                let close_rel = xml.get(content_start..)?.find(&close_pattern)?;
                return Some((content_start, content_start + close_rel));
            }
        }
        pos = idx + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(a, b, c, d))
    }

    // ---- SSDP ----

    #[test]
    fn ssdp_candidate_filter_excludes_non_unicast_addresses() {
        assert!(is_ssdp_candidate(Ipv4Addr::new(192, 168, 31, 190)));
        assert!(is_ssdp_candidate(Ipv4Addr::new(10, 0, 0, 5)));
        assert!(!is_ssdp_candidate(Ipv4Addr::new(127, 0, 0, 1)));
        assert!(!is_ssdp_candidate(Ipv4Addr::LOCALHOST));
        assert!(!is_ssdp_candidate(Ipv4Addr::UNSPECIFIED));
        assert!(!is_ssdp_candidate(Ipv4Addr::new(169, 254, 1, 2)));
        assert!(!is_ssdp_candidate(Ipv4Addr::new(239, 255, 255, 250)));
        assert!(!is_ssdp_candidate(Ipv4Addr::BROADCAST));
    }

    #[test]
    fn ssdp_local_addrs_never_include_loopback() {
        for ip in ssdp_local_ipv4_addrs() {
            assert!(is_ssdp_candidate(ip), "SSDP 候选不应包含 {ip}");
        }
    }

    #[tokio::test]
    #[ignore = "需要本机有支持 UPnP/PCP 的真实网关（真机排查用）"]
    async fn real_gateway_mapping_roundtrip() {
        let local_port = 45678;
        let mapped = map_udp_port(local_port, Duration::from_millis(3000)).await;
        println!("mapped = {mapped:?}");
        let mapped = mapped.expect("本机网关应能通过 SSDP + UPnP/PCP 拿到映射");
        assert_eq!(mapped.local_port, local_port);
        mapped.release().await;
    }

    #[test]
    fn ssdp_location_case_insensitive_and_crlf() {
        let response = concat!(
            "HTTP/1.1 200 OK\r\n",
            "CACHE-CONTROL: max-age=1800\r\n",
            "location: http://192.168.1.1:5000/rootDesc.xml\r\n",
            "SERVER: Linux/3.14 UPnP/1.0 MiniUPnPd/1.2\r\n",
            "\r\n"
        );
        let (addr, location) = parse_ssdp_response(response, v4(192, 168, 1, 1)).unwrap();
        assert_eq!(
            addr,
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 1), 5000))
        );
        assert_eq!(location, "http://192.168.1.1:5000/rootDesc.xml");
    }

    #[test]
    fn ssdp_location_lf_only_and_default_port() {
        let response = "HTTP/1.1 200 OK\nLOCATION: http://10.0.0.1/desc.xml\nST: upnp:rootdevice\n";
        let (addr, location) = parse_ssdp_response(response, v4(10, 0, 0, 1)).unwrap();
        assert_eq!(addr.port(), 80);
        assert_eq!(addr.ip(), v4(10, 0, 0, 1));
        assert_eq!(location, "http://10.0.0.1/desc.xml");
    }

    #[test]
    fn ssdp_hostname_location_falls_back_to_source_ip() {
        let response = "HTTP/1.1 200 OK\r\nLOCATION: http://router.local:1780/desc.xml\r\n\r\n";
        let (addr, location) = parse_ssdp_response(response, v4(192, 168, 50, 1)).unwrap();
        assert_eq!(
            addr,
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 50, 1), 1780))
        );
        assert_eq!(location, "http://router.local:1780/desc.xml");
    }

    #[test]
    fn ssdp_missing_or_invalid_location_is_none() {
        let source = v4(192, 168, 1, 1);
        assert!(
            parse_ssdp_response("HTTP/1.1 200 OK\r\nST: upnp:rootdevice\r\n\r\n", source).is_none()
        );
        assert!(parse_ssdp_response(
            "HTTP/1.1 200 OK\r\nLOCATION: ftp://192.168.1.1/desc.xml\r\n",
            source
        )
        .is_none());
        assert!(parse_ssdp_response("garbage", source).is_none());
    }

    // ---- URL 解析 ----

    #[test]
    fn parse_http_url_basic_variants() {
        let parsed = parse_http_url("http://192.168.1.1:5000/ctl/IPConn").unwrap();
        assert_eq!(parsed.host, "192.168.1.1");
        assert_eq!(parsed.port, 5000);
        assert_eq!(parsed.path, "/ctl/IPConn");

        let default_port = parse_http_url("HTTP://192.168.1.1/desc.xml").unwrap();
        assert_eq!(default_port.port, 80);
        assert_eq!(default_port.path, "/desc.xml");

        let no_path = parse_http_url("http://192.168.1.1:80").unwrap();
        assert_eq!(no_path.path, "/");

        let v6 = parse_http_url("http://[fe80::1]:8080/x").unwrap();
        assert_eq!(v6.host, "fe80::1");
        assert_eq!(v6.port, 8080);
        assert_eq!(
            v6.socket_addr(None),
            Some(SocketAddr::new("fe80::1".parse::<IpAddr>().unwrap(), 8080))
        );

        assert!(parse_http_url("https://192.168.1.1/desc.xml").is_none());
        assert!(parse_http_url("http:///desc.xml").is_none());
        assert!(parse_http_url("http://192.168.1.1:99999/x").is_none());
        assert!(parse_http_url("").is_none());
    }

    #[test]
    fn resolve_url_handles_relative_root_and_absolute() {
        let base = "http://192.168.1.1:49152/upnp/desc.xml";
        assert_eq!(
            resolve_url(base, "ctl/IPConn").as_deref(),
            Some("http://192.168.1.1:49152/upnp/ctl/IPConn")
        );
        assert_eq!(
            resolve_url(base, "/ctl/IPConn").as_deref(),
            Some("http://192.168.1.1:49152/ctl/IPConn")
        );
        assert_eq!(
            resolve_url(base, "http://10.0.0.2:5000/ctl").as_deref(),
            Some("http://10.0.0.2:5000/ctl")
        );
        assert_eq!(
            resolve_url("http://192.168.1.1:5000", "ctl/IPConn").as_deref(),
            Some("http://192.168.1.1:5000/ctl/IPConn")
        );
        assert_eq!(
            resolve_url("http://192.168.1.1:5000/", "ctl/IPConn").as_deref(),
            Some("http://192.168.1.1:5000/ctl/IPConn")
        );
        assert_eq!(
            resolve_url(base, "//cdn/ctl").as_deref(),
            Some("http://cdn/ctl")
        );
        assert!(resolve_url(base, "   ").is_none());
    }

    // ---- IGD 描述 XML ----

    fn igd_xml(url_base: Option<&str>, services: &[(&str, &str)]) -> String {
        let mut xml =
            String::from(r#"<?xml version="1.0"?><root xmlns="urn:schemas-upnp-org:device-1-0">"#);
        if let Some(base) = url_base {
            xml.push_str("<URLBase>");
            xml.push_str(base);
            xml.push_str("</URLBase>");
        }
        xml.push_str("<device><deviceList><device><serviceList>");
        for (service_type, control_url) in services {
            xml.push_str("<service><serviceType>");
            xml.push_str(service_type);
            xml.push_str("</serviceType><serviceId>urn:upnp-org:serviceId:WANIPConn1</serviceId><controlURL>");
            xml.push_str(control_url);
            xml.push_str("</controlURL></service>");
        }
        xml.push_str("</serviceList></device></deviceList></device></root>");
        xml
    }

    #[test]
    fn igd_xml_with_url_base_resolves_root_relative_control_url() {
        let xml = igd_xml(
            Some("http://192.168.1.1:5000/"),
            &[(
                "urn:schemas-upnp-org:service:WANIPConnection:1",
                "/ctl/IPConn",
            )],
        );
        let target =
            parse_igd_description(&xml, "http://192.168.1.1:49152/rootDesc.xml", None).unwrap();
        assert_eq!(
            target.service_type,
            "urn:schemas-upnp-org:service:WANIPConnection:1"
        );
        assert_eq!(target.control_url, "http://192.168.1.1:5000/ctl/IPConn");
        assert_eq!(
            target.addr,
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 1), 5000))
        );
    }

    #[test]
    fn igd_xml_without_url_base_uses_location_as_base() {
        let xml = igd_xml(
            None,
            &[(
                "urn:schemas-upnp-org:service:WANIPConnection:1",
                "ctl/IPConn",
            )],
        );
        let location = "http://192.168.1.1:49152/upnp/desc.xml";
        let target = parse_igd_description(&xml, location, None).unwrap();
        assert_eq!(
            target.control_url,
            "http://192.168.1.1:49152/upnp/ctl/IPConn"
        );
        assert_eq!(target.addr.port(), 49152);
    }

    #[test]
    fn igd_xml_supports_wan_ppp_connection() {
        let xml = igd_xml(
            Some("http://192.168.0.1:80/"),
            &[(
                "urn:schemas-upnp-org:service:WANPPPConnection:1",
                "/ctl/PPPConn",
            )],
        );
        let target = parse_igd_description(&xml, "http://192.168.0.1:80/desc.xml", None).unwrap();
        assert_eq!(
            target.service_type,
            "urn:schemas-upnp-org:service:WANPPPConnection:1"
        );
        assert_eq!(target.control_url, "http://192.168.0.1:80/ctl/PPPConn");
    }

    #[test]
    fn igd_xml_prefers_wanip_connection_over_wanppp() {
        let xml = igd_xml(
            None,
            &[
                (
                    "urn:schemas-upnp-org:service:WANPPPConnection:1",
                    "/ctl/PPP",
                ),
                ("urn:schemas-upnp-org:service:WANIPConnection:2", "/ctl/IP"),
            ],
        );
        let target =
            parse_igd_description(&xml, "http://192.168.1.1:49152/desc.xml", None).unwrap();
        assert_eq!(
            target.service_type,
            "urn:schemas-upnp-org:service:WANIPConnection:2"
        );
        assert_eq!(target.control_url, "http://192.168.1.1:49152/ctl/IP");
    }

    #[test]
    fn igd_xml_ignores_unrelated_services_and_absolute_control_url() {
        let xml = igd_xml(
            None,
            &[
                (
                    "urn:schemas-upnp-org:service:WANCommonInterfaceConfig:1",
                    "/ctl/Common",
                ),
                (
                    "urn:schemas-upnp-org:service:Layer3Forwarding:1",
                    "/ctl/L3F",
                ),
            ],
        );
        assert!(parse_igd_description(&xml, "http://192.168.1.1:49152/desc.xml", None).is_none());

        let absolute = igd_xml(
            Some("not-a-url"),
            &[(
                "urn:schemas-upnp-org:service:WANIPConnection:1",
                "http://10.0.0.2:5000/ctl/IPConn",
            )],
        );
        let target =
            parse_igd_description(&absolute, "http://192.168.1.1:49152/desc.xml", None).unwrap();
        assert_eq!(target.control_url, "http://10.0.0.2:5000/ctl/IPConn");
        assert_eq!(
            target.addr,
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 5000))
        );
    }

    #[test]
    fn igd_xml_control_url_whitespace_and_hostname_location() {
        let xml = concat!(
            "<root><device><serviceList><service>",
            "<serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>",
            "<controlURL>\n  /ctl/IPConn\n</controlURL>",
            "</service></serviceList></device></root>"
        );
        let fallback = v4(192, 168, 1, 1);
        let target =
            parse_igd_description(xml, "http://router.local:49152/desc.xml", Some(fallback))
                .unwrap();
        assert_eq!(
            target.addr,
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 1), 49152))
        );
        assert_eq!(target.control_url, "http://router.local:49152/ctl/IPConn");
    }

    // ---- GetExternalIPAddress ----

    #[test]
    fn external_ip_from_soap_response() {
        let body = concat!(
            r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">"#,
            r#"<s:Body><u:GetExternalIPAddressResponse xmlns:u="urn:schemas-upnp-org:service:WANIPConnection:1">"#,
            "<NewExternalIPAddress>203.0.113.5</NewExternalIPAddress>",
            "</u:GetExternalIPAddressResponse></s:Body></s:Envelope>"
        );
        assert_eq!(parse_external_ip_response(body), Some(v4(203, 0, 113, 5)));
    }

    #[test]
    fn external_ip_response_rejects_fault_empty_and_unspecified() {
        let fault = "<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>501</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>";
        assert!(parse_external_ip_response(fault).is_none());
        assert!(
            parse_external_ip_response("<NewExternalIPAddress></NewExternalIPAddress>").is_none()
        );
        assert!(
            parse_external_ip_response("<NewExternalIPAddress>0.0.0.0</NewExternalIPAddress>")
                .is_none()
        );
        assert!(parse_external_ip_response(
            "<NewExternalIPAddress>not-an-ip</NewExternalIPAddress>"
        )
        .is_none());
        assert!(parse_external_ip_response("").is_none());
    }

    // ---- AddPortMapping 成功判定 ----

    #[test]
    fn add_port_mapping_success_rules() {
        let ok_empty_response = r#"<s:Envelope><s:Body><u:AddPortMappingResponse xmlns:u="urn:schemas-upnp-org:service:WANIPConnection:1"/></s:Body></s:Envelope>"#;
        assert!(add_port_mapping_succeeded(200, ok_empty_response));
        assert!(add_port_mapping_succeeded(200, ""));
        assert!(add_port_mapping_succeeded(
            200,
            "<NewPortMappingDescription>rust-tunnel-p2p</NewPortMappingDescription>"
        ));

        let fault = "<s:Envelope><s:Body><s:Fault><detail><UPnPError><errorCode>718</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>";
        assert!(!add_port_mapping_succeeded(200, fault));
        assert!(!add_port_mapping_succeeded(500, fault));
        assert!(!add_port_mapping_succeeded(404, ""));
        assert!(!add_port_mapping_succeeded(
            200,
            "<s:Fault><errorCode>725</errorCode></s:Fault>"
        ));
    }

    #[test]
    fn add_port_mapping_args_contains_expected_fields() {
        let args = build_add_port_mapping_args(Ipv4Addr::new(192, 168, 1, 23), 45678);
        assert!(args.contains("<NewExternalPort>45678</NewExternalPort>"));
        assert!(args.contains("<NewInternalPort>45678</NewInternalPort>"));
        assert!(args.contains("<NewProtocol>UDP</NewProtocol>"));
        assert!(args.contains("<NewInternalClient>192.168.1.23</NewInternalClient>"));
        assert!(args.contains("<NewEnabled>1</NewEnabled>"));
        assert!(
            args.contains("<NewPortMappingDescription>rust-tunnel-p2p</NewPortMappingDescription>")
        );
        assert!(args.contains("<NewLeaseDuration>3600</NewLeaseDuration>"));
        assert!(args.contains("<NewRemoteHost></NewRemoteHost>"));
    }

    // ---- NAT-PMP ----

    #[test]
    fn natpmp_request_encoding() {
        // 8080 = 0x1F90, 3600 = 0x0E10
        let request = encode_natpmp_request(NATPMP_OP_UDP, 8080, 8080, 3600);
        assert_eq!(
            request,
            [0, 1, 0, 0, 0x1F, 0x90, 0x1F, 0x90, 0x00, 0x00, 0x0E, 0x10]
        );

        let tcp = encode_natpmp_request(2, 0x0102, 0x0304, 60);
        assert_eq!(tcp, [0, 2, 0, 0, 0x01, 0x02, 0x03, 0x04, 0, 0, 0, 60]);

        assert_eq!(encode_natpmp_external_address_request(), [0, 0]);
    }

    #[test]
    fn natpmp_external_address_response() {
        let reply = [0u8, 128, 0, 0, 0, 0, 0, 1, 203, 0, 113, 9];
        assert_eq!(
            parse_natpmp_external_address(&reply),
            Some(Ipv4Addr::new(203, 0, 113, 9))
        );

        // 非 0 结果码（UNSUPP_VERSION = 1）→ 失败
        let mut failed = reply;
        failed[3] = 1;
        assert!(parse_natpmp_external_address(&failed).is_none());
        // 版本 / opcode 不对
        let mut wrong_version = reply;
        wrong_version[0] = 1;
        assert!(parse_natpmp_external_address(&wrong_version).is_none());
        let mut wrong_op = reply;
        wrong_op[1] = 129;
        assert!(parse_natpmp_external_address(&wrong_op).is_none());
        // 0.0.0.0
        let unspecified = [0u8, 128, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        assert!(parse_natpmp_external_address(&unspecified).is_none());
        // 截断
        assert!(parse_natpmp_external_address(&reply[..11]).is_none());
    }

    #[test]
    fn natpmp_mapping_response() {
        // 8080 = 0x1F90, 40000 = 0x9C40, 3600 = 0x0E10
        let reply = [
            0u8, 129, 0, 0, 0, 0, 0, 1, 0x1F, 0x90, 0x9C, 0x40, 0x00, 0x00, 0x0E, 0x10,
        ];
        let mapping = parse_natpmp_mapping_response(&reply, NATPMP_OP_UDP).unwrap();
        assert_eq!(mapping.internal_port, 8080);
        assert_eq!(mapping.external_port, 40000);
        assert_eq!(mapping.lifetime, Duration::from_secs(3600));

        // 失败结果码（NOT_AUTHORIZED = 2）
        let mut refused = reply;
        refused[3] = 2;
        assert!(parse_natpmp_mapping_response(&refused, NATPMP_OP_UDP).is_none());
        // 外部端口为 0
        let mut zero_port = reply;
        zero_port[10] = 0;
        zero_port[11] = 0;
        assert!(parse_natpmp_mapping_response(&zero_port, NATPMP_OP_UDP).is_none());
        // opcode 非 UDP 映射响应（130 = TCP）
        assert!(parse_natpmp_mapping_response(&reply, 2).is_none());
        // 截断
        assert!(parse_natpmp_mapping_response(&reply[..15], NATPMP_OP_UDP).is_none());
        // 非 0 版本
        let mut wrong_version = reply;
        wrong_version[0] = 1;
        assert!(parse_natpmp_mapping_response(&wrong_version, NATPMP_OP_UDP).is_none());
    }

    // ---- PCP ----

    #[test]
    fn pcp_map_request_encoding() {
        let client = Ipv4Addr::new(192, 168, 1, 10);
        let nonce = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let packet = encode_pcp_map_request(client, 8080, 8080, 3600, nonce);
        assert_eq!(packet.len(), 60);
        assert_eq!(&packet[0..4], &[2, 1, 0, 0]);
        assert_eq!(&packet[4..8], &[0, 0, 0x0E, 0x10]);
        assert_eq!(
            &packet[8..24],
            &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 192, 168, 1, 10]
        );
        assert_eq!(&packet[24..36], &nonce);
        assert_eq!(packet[36], 17);
        assert_eq!(&packet[37..40], &[0, 0, 0]);
        assert_eq!(&packet[40..42], &[0x1F, 0x90]);
        assert_eq!(&packet[42..44], &[0x1F, 0x90]);
        assert_eq!(&packet[44..60], &[0u8; 16]);
    }

    fn pcp_map_response_bytes(
        nonce: [u8; 12],
        external_port: u16,
        external_ip: Ipv4Addr,
    ) -> Vec<u8> {
        let mut reply = vec![0u8; 60];
        reply[0] = 2;
        reply[1] = 0x81;
        reply[4..8].copy_from_slice(&1800u32.to_be_bytes());
        reply[8..24].copy_from_slice(&v4_mapped_bytes(Ipv4Addr::new(192, 168, 1, 10)));
        reply[24..36].copy_from_slice(&nonce);
        reply[36] = 17;
        reply[40..42].copy_from_slice(&8080u16.to_be_bytes());
        reply[42..44].copy_from_slice(&external_port.to_be_bytes());
        reply[44..60].copy_from_slice(&v4_mapped_bytes(external_ip));
        reply
    }

    #[test]
    fn pcp_map_response_success() {
        let nonce = [7u8; 12];
        let reply = pcp_map_response_bytes(nonce, 40001, Ipv4Addr::new(203, 0, 113, 77));
        let mapping = parse_pcp_map_response(&reply, nonce, 8080).unwrap();
        assert_eq!(mapping.external_ip, Ipv4Addr::new(203, 0, 113, 77));
        assert_eq!(mapping.external_port, 40001);
        assert_eq!(mapping.lifetime, Duration::from_mins(30));

        // IPv4-compatible 形式（::a.b.c.d）也接受
        let mut compat = reply.clone();
        compat[44..56].copy_from_slice(&[0u8; 12]);
        compat[44..60].copy_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 198, 51, 100, 7]);
        let mapping = parse_pcp_map_response(&compat, nonce, 8080).unwrap();
        assert_eq!(mapping.external_ip, Ipv4Addr::new(198, 51, 100, 7));
    }

    #[test]
    fn pcp_map_response_failures() {
        let nonce = [7u8; 12];
        let reply = pcp_map_response_bytes(nonce, 40001, Ipv4Addr::new(203, 0, 113, 77));

        // 非 0 结果码（如 NO_RESOURCES = 4）
        let mut no_resources = reply.clone();
        no_resources[3] = 4;
        assert!(parse_pcp_map_response(&no_resources, nonce, 8080).is_none());
        // nonce 不匹配
        assert!(parse_pcp_map_response(&reply, [8u8; 12], 8080).is_none());
        // 协议不是 UDP
        let mut tcp = reply.clone();
        tcp[36] = 6;
        assert!(parse_pcp_map_response(&tcp, nonce, 8080).is_none());
        // 外部端口为 0
        let mut zero_port = reply.clone();
        zero_port[42] = 0;
        zero_port[43] = 0;
        assert!(parse_pcp_map_response(&zero_port, nonce, 8080).is_none());
        // 内部端口不匹配
        assert!(parse_pcp_map_response(&reply, nonce, 9090).is_none());
        // 不是响应位 / opcode 错误
        let mut request_echo = reply.clone();
        request_echo[1] = 0x01;
        assert!(parse_pcp_map_response(&request_echo, nonce, 8080).is_none());
        // 版本不对
        let mut wrong_version = reply.clone();
        wrong_version[0] = 3;
        assert!(parse_pcp_map_response(&wrong_version, nonce, 8080).is_none());
        // 纯 IPv6 地址（非 v4-mapped / compatible）无法组成 IPv4 候选
        let mut pure_v6 = reply.clone();
        pure_v6[44..60]
            .copy_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        assert!(parse_pcp_map_response(&pure_v6, nonce, 8080).is_none());
        // 0.0.0.0
        let mut unspecified = reply.clone();
        unspecified[44..60].copy_from_slice(&v4_mapped_bytes(Ipv4Addr::UNSPECIFIED));
        assert!(parse_pcp_map_response(&unspecified, nonce, 8080).is_none());
        // 截断
        assert!(parse_pcp_map_response(&reply[..59], nonce, 8080).is_none());
    }

    // ---- HTTP / 工具函数 ----

    #[test]
    fn http_status_and_content_length_parsing() {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\ncontent-length: 42\r\n\r\n";
        assert_eq!(parse_status_code(head), Some(200));
        assert_eq!(parse_content_length(head), Some(42));
        assert_eq!(
            parse_status_code("HTTP/1.1 500 Internal Server Error"),
            Some(500)
        );
        assert!(parse_status_code("garbage").is_none());
        assert!(parse_status_code("").is_none());
        assert!(parse_content_length("HTTP/1.1 200 OK").is_none());
        assert_eq!(find_bytes(b"abc\r\n\r\ndef", b"\r\n\r\n"), Some(3));
        assert!(find_bytes(b"abc", b"\r\n\r\n").is_none());
    }

    #[test]
    fn pcp_v4_extraction_helpers() {
        assert_eq!(
            v4_mapped_bytes(Ipv4Addr::new(1, 2, 3, 4)),
            [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 1, 2, 3, 4]
        );
        let mapped = v4_mapped_bytes(Ipv4Addr::new(203, 0, 113, 9));
        assert_eq!(
            ipv4_from_pcp_bytes(&mapped),
            Some(Ipv4Addr::new(203, 0, 113, 9))
        );
        assert_eq!(ipv4_from_pcp_bytes(&[0u8; 16]), None);
        assert_eq!(ipv4_from_pcp_bytes(&[0xffu8; 16]), None);
    }

    // ---- 超时路径（不依赖真实网关） ----

    #[tokio::test]
    async fn zero_timeout_or_zero_port_returns_none() {
        assert_eq!(map_udp_port(40000, Duration::ZERO).await, None);
        assert_eq!(map_udp_port(0, Duration::from_secs(1)).await, None);
    }

    #[tokio::test]
    async fn tiny_timeout_returns_none_without_panic() {
        // 1ms 总预算：远小于任何真实 SSDP/UPnP 往返，只验证总超时生效且不 panic。
        let result = map_udp_port(40000, Duration::from_millis(1)).await;
        assert!(result.is_none());
    }

    // ---- 退出清理 ----

    #[test]
    fn delete_port_mapping_args_contains_expected_fields() {
        let args = build_delete_port_mapping_args(45678);
        assert!(args.contains("<NewRemoteHost></NewRemoteHost>"));
        assert!(args.contains("<NewExternalPort>45678</NewExternalPort>"));
        assert!(args.contains("<NewProtocol>UDP</NewProtocol>"));
        assert!(!args.contains("NewLeaseDuration"));
    }

    #[test]
    fn delete_requests_use_zero_lifetime() {
        let natpmp = encode_natpmp_request(NATPMP_OP_UDP, 45678, 0, 0);
        let lifetime = read_u32_be(&natpmp, 8);
        assert_eq!(lifetime, Some(0));
        assert_eq!(read_u16_be(&natpmp, 4), Some(45678));

        let client = Ipv4Addr::new(192, 168, 1, 10);
        let nonce = [9u8; 12];
        let pcp = encode_pcp_map_request(client, 45678, 0, 0, nonce);
        assert_eq!(read_u32_be(&pcp, 4), Some(0));
        assert_eq!(&pcp[24..36], &nonce);
        assert_eq!(read_u16_be(&pcp, 40), Some(45678));
        assert_eq!(read_u16_be(&pcp, 42), Some(0));
    }

    #[test]
    fn cleanup_reply_success_rules() {
        // NAT-PMP：op=129(回 1)、result=0 成功；result 非 0 / op 不符失败。
        let mut natpmp = [0u8; 16];
        natpmp[1] = 129;
        assert!(natpmp_reply_succeeded(&natpmp, NATPMP_OP_UDP));
        let mut refused = natpmp;
        refused[3] = 2;
        assert!(!natpmp_reply_succeeded(&refused, NATPMP_OP_UDP));
        assert!(!natpmp_reply_succeeded(&natpmp, 2));
        assert!(!natpmp_reply_succeeded(&natpmp[..3], NATPMP_OP_UDP));

        // PCP：成功响应 + nonce / 内部端口一致；结果码非 0 或其他 nonce 失败。
        let nonce = [7u8; 12];
        let ok = pcp_map_response_bytes(nonce, 0, Ipv4Addr::UNSPECIFIED);
        assert!(pcp_reply_succeeded(&ok, &nonce, 8080));
        let mut failed = ok.clone();
        failed[3] = 4;
        assert!(!pcp_reply_succeeded(&failed, &nonce, 8080));
        assert!(!pcp_reply_succeeded(&ok, &[8u8; 12], 8080));
        assert!(!pcp_reply_succeeded(&ok, &nonce, 9090));
        assert!(!pcp_reply_succeeded(&ok[..59], &nonce, 8080));
    }

    #[test]
    fn blocking_cleanup_fails_fast_when_gateway_unreachable() {
        // 127.0.0.1 上无监听端口：SOAP 连接立即被拒，不阻塞退出。
        let target = IgdTarget {
            service_type: "urn:schemas-upnp-org:service:WANIPConnection:1".to_owned(),
            control_url: "http://127.0.0.1:1/ctl/IPConn".to_owned(),
            addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1)),
        };
        let cleanup = MappingCleanup::Upnp {
            target,
            local_port: 45678,
        };
        assert!(!release_cleanup_blocking(&cleanup));
    }

    #[test]
    fn registry_register_and_unregister() {
        let target = IgdTarget {
            service_type: "urn:schemas-upnp-org:service:WANIPConnection:1".to_owned(),
            control_url: "http://127.0.0.1:1/ctl/IPConn".to_owned(),
            addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1)),
        };
        let id = register_cleanup(MappingCleanup::Upnp {
            target,
            local_port: 40001,
        });
        assert!(registry().iter().any(|item| item.id == id));
        unregister_cleanup(id);
        assert!(registry().iter().all(|item| item.id != id));
    }

    #[test]
    fn build_http_request_and_parse_response_roundtrip() {
        let request = build_http_request(
            "192.168.1.1:5000".parse().unwrap(),
            "POST",
            "/ctl/IPConn",
            &[("SOAPAction", "\"urn:test#DeletePortMapping\"")],
            "<xml/>",
        );
        assert!(request.starts_with("POST /ctl/IPConn HTTP/1.1\r\n"));
        assert!(request.contains("Host: 192.168.1.1:5000\r\n"));
        assert!(request.contains("SOAPAction: \"urn:test#DeletePortMapping\"\r\n"));
        assert!(request.contains("Content-Length: 6\r\n"));

        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        assert_eq!(parse_http_response(raw), Some((200, "ok".to_owned())));
        assert!(parse_http_response(b"garbage").is_none());
    }
}
