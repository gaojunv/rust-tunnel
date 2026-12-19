//! ICE-lite 候选地址模型：host / srflx / mapped / predicted / relay。
//!
//! 纯数据结构与纯函数：不做任何 IO，也不依赖 proto 或其它模块。线上编解码由
//! `signaling` 侧负责，本模块只定「候选怎么组装、怎么排序、端口预测怎么生成」。
//!
//! # 候选类型与优先级规则
//!
//! 同一 `(proto, addr)` 只保留一条，**数值越小越优先**（优先级基数见各 `PRIORITY_*` 常量）：
//!
//! | 候选来源 | `CandidateKind` | 优先级 | 备注 |
//! | --- | --- | --- | --- |
//! | IPv6 本机全局地址 | `Host` | [`PRIORITY_V6`]（10） | 最高优先，走双栈套接字 [`V6_SOCKET`] |
//! | 网关映射地址（UPnP/PCP） | `Mapped` | [`PRIORITY_MAPPED`]（20） | 主套接字 0 |
//! | 服务端反查到的公网映射 | `ServerReflexive` | [`PRIORITY_REFLEXIVE`]（30） | 每个本地套接字一条 |
//! | IPv4 本机内网地址 | `Host` | [`PRIORITY_HOST`]（40） | 主套接字 0 |
//! | 端口预测 | `Predicted` | [`PRIORITY_PREDICTED`]（50） | 由远端观测端口的邻域生成 |
//! | TCP 候选 | 对应 kind | [`PRIORITY_TCP`]（60） | TCP 同时打开路径使用 |
//!
//! mapped 与 srflx 观测到同一地址时保留 mapped（优先级更小，去重时先到先得）。
//!
//! # 多套接字与 socket id 约定
//!
//! 多套接字打洞需要知道「这条候选从哪个本地套接字发出」。[`LocalCandidate::socket`] 约定：
//! `0..N-1` 是 IPv4 UDP 套接字（`0` 为主套接字，host 与 mapped 候选都标 `0`）；
//! [`V6_SOCKET`]（`u8::MAX`）是那条单独的双栈 IPv6 UDP 套接字。
//! 远端候选 [`RemoteCandidate`] 不需要 socket id：对端只关心地址与协议。

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};

/// IPv6 套接字（单条双栈 UDP）在多套接字池里的保留 id。
pub(crate) const V6_SOCKET: u8 = u8::MAX;

/// 优先级基数：数值越小越优先。
pub(crate) const PRIORITY_V6: u32 = 10;
/// 网关映射候选（kind = `Mapped`）的优先级。
pub(crate) const PRIORITY_MAPPED: u32 = 20;
/// 服务端反查公网映射候选（kind = `ServerReflexive`）的优先级。
pub(crate) const PRIORITY_REFLEXIVE: u32 = 30;
/// IPv4 本机内网候选（kind = `Host`）的优先级。
pub(crate) const PRIORITY_HOST: u32 = 40;
/// 端口预测候选（kind = `Predicted`）的优先级。
pub(crate) const PRIORITY_PREDICTED: u32 = 50;
/// TCP 候选的优先级。
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TCP 候选优先级常量供文档/后续客户端侧使用")
)]
pub(crate) const PRIORITY_TCP: u32 = 60;

/// 候选类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CandidateKind {
    /// 本机接口地址（IPv4 内网地址或 IPv6 全局地址）。
    Host,
    /// 经信令服务端反查得到的公网映射（srflx）。
    ServerReflexive,
    /// 经 UPnP / PCP / NAT-PMP 显式申请到的网关外部映射。
    Mapped,
    /// 由远端观测端口邻域预测出的端口（只用于 UDP 打洞目标）。
    Predicted,
    /// 中继地址（relay）。
    Relay,
}

/// 候选传输协议。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CandidateProto {
    /// UDP（打洞/预测路径）。
    Udp,
    /// TCP（同时打开路径）。
    Tcp,
}

/// 本端候选：带「用哪个本地套接字发送」的 socket id。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalCandidate {
    /// 本端发送该候选时使用的本地套接字 id：`0..N-1` 为 IPv4 套接字，[`V6_SOCKET`] 为 IPv6。
    pub socket: u8,
    /// 候选类型。
    pub kind: CandidateKind,
    /// 候选协议。
    pub proto: CandidateProto,
    /// 候选地址（host 为内网地址，srflx/mapped 为公网映射地址）。
    pub addr: SocketAddr,
    /// 优先级（数值越小越优先）。
    pub priority: u32,
}

/// 远端候选：对端通告的地址，不需要本地 socket id。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteCandidate {
    /// 候选类型。
    pub kind: CandidateKind,
    /// 候选协议。
    pub proto: CandidateProto,
    /// 远端地址。
    pub addr: SocketAddr,
    /// 优先级（数值越小越优先）。
    pub priority: u32,
}

/// 候选类型 → 线上 u32 编码（Host=0, ServerReflexive=1, Mapped=2, Predicted=3, Relay=4）。
#[must_use]
pub(crate) fn kind_to_u32(kind: CandidateKind) -> u32 {
    match kind {
        CandidateKind::Host => 0,
        CandidateKind::ServerReflexive => 1,
        CandidateKind::Mapped => 2,
        CandidateKind::Predicted => 3,
        CandidateKind::Relay => 4,
    }
}

/// 线上 u32 编码 → 候选类型；未知值返回 `None`（前向兼容：忽略不认识的候选类型）。
#[must_use]
pub(crate) fn kind_from_u32(v: u32) -> Option<CandidateKind> {
    match v {
        0 => Some(CandidateKind::Host),
        1 => Some(CandidateKind::ServerReflexive),
        2 => Some(CandidateKind::Mapped),
        3 => Some(CandidateKind::Predicted),
        4 => Some(CandidateKind::Relay),
        _ => None,
    }
}

/// 协议 → 线上 u32 编码（Udp=0, Tcp=1）。
#[must_use]
pub(crate) fn proto_to_u32(proto: CandidateProto) -> u32 {
    match proto {
        CandidateProto::Udp => 0,
        CandidateProto::Tcp => 1,
    }
}

/// 线上 u32 编码 → 协议；未知值返回 `None`（前向兼容：忽略不认识的协议）。
#[must_use]
pub(crate) fn proto_from_u32(v: u32) -> Option<CandidateProto> {
    match v {
        0 => Some(CandidateProto::Udp),
        1 => Some(CandidateProto::Tcp),
        _ => None,
    }
}

/// 组装本端候选列表（去重、按优先级稳定排序）。
///
/// - `v6_globals` + `v6_udp_port`：每条 IPv6 全局地址生成一条 `Host` 候选，
///   `socket = V6_SOCKET`，优先级 [`PRIORITY_V6`]；`v6_udp_port` 为 `None` 时跳过；
/// - `mapped`：若拿到网关映射，生成 `socket = 0` 的 `Mapped` 候选，优先级 [`PRIORITY_MAPPED`]；
/// - `srflx`：每条 `(socket_id, 公网观测地址)` 生成一条 `ServerReflexive` 候选，优先级
///   [`PRIORITY_REFLEXIVE`]；
/// - `host_v4`：每条本机（非回环）IPv4 地址生成一条 `socket = 0`、端口为 `primary_udp_port`
///   的 `Host` 候选，优先级 [`PRIORITY_HOST`]；`host_v4` 为空则没有 host 候选。
///
/// 同一 `(proto, addr)` 只保留优先级最小的一条（同优先级保留先出现的）：因此 mapped 与
/// srflx 地址相同时保留 mapped。
#[must_use]
pub(crate) fn build_local_candidates(
    host_v4: &[Ipv4Addr],
    primary_udp_port: u16,
    srflx: &[(u8, SocketAddr)],
    v6_globals: &[Ipv6Addr],
    v6_udp_port: Option<u16>,
    mapped: Option<SocketAddr>,
) -> Vec<LocalCandidate> {
    let mut cands: Vec<LocalCandidate> = Vec::new();

    if let Some(port) = v6_udp_port {
        for &ip in v6_globals {
            cands.push(LocalCandidate {
                socket: V6_SOCKET,
                kind: CandidateKind::Host,
                proto: CandidateProto::Udp,
                addr: SocketAddr::new(IpAddr::V6(ip), port),
                priority: PRIORITY_V6,
            });
        }
    }

    if let Some(addr) = mapped {
        cands.push(LocalCandidate {
            socket: 0,
            kind: CandidateKind::Mapped,
            proto: CandidateProto::Udp,
            addr,
            priority: PRIORITY_MAPPED,
        });
    }

    for &(socket, addr) in srflx {
        cands.push(LocalCandidate {
            socket,
            kind: CandidateKind::ServerReflexive,
            proto: CandidateProto::Udp,
            addr,
            priority: PRIORITY_REFLEXIVE,
        });
    }

    for &ip in host_v4 {
        cands.push(LocalCandidate {
            socket: 0,
            kind: CandidateKind::Host,
            proto: CandidateProto::Udp,
            addr: SocketAddr::new(IpAddr::V4(ip), primary_udp_port),
            priority: PRIORITY_HOST,
        });
    }

    // 稳定排序：优先级数值越小越靠前，同优先级保留加入顺序。
    cands.sort_by_key(|c| c.priority);
    let mut seen: HashSet<(CandidateProto, SocketAddr)> = HashSet::new();
    cands.retain(|c| seen.insert((c.proto, c.addr)));
    cands
}

/// 远端候选的稳定排序键：同优先级时 IPv6 在前，同族按地址与端口数值升序。
fn addr_sort_key(addr: &SocketAddr) -> (u8, u128, u16) {
    match addr {
        SocketAddr::V4(v4) => (1, u128::from(u32::from(*v4.ip())), v4.port()),
        SocketAddr::V6(v6) => (0, u128::from(*v6.ip()), v6.port()),
    }
}

/// 对远端候选排序 + 去重。
///
/// - 排序：`priority` 升序（数值越小越优先）；同优先级按 IPv6 优先、再按地址/端口与协议做
///   稳定确定性排序；
/// - 去重：同一 `(proto, addr)` 只保留排在最前（优先级最小）的一条。
pub(crate) fn sort_remote(cands: &mut Vec<RemoteCandidate>) {
    cands.sort_by_key(|c| (c.priority, addr_sort_key(&c.addr), proto_to_u32(c.proto)));
    let mut seen: HashSet<(CandidateProto, SocketAddr)> = HashSet::new();
    cands.retain(|c| seen.insert((c.proto, c.addr)));
}

/// 从远端候选生成「端口预测」候选。
///
/// 仅以 **UDP + IPv4** 的 `ServerReflexive` 候选为中心，在其端口邻域
/// `[port - radius, port + radius]`（排除端口 0）内生成 `kind = Predicted`、
/// `priority = PRIORITY_PREDICTED` 的候选：
///
/// - 不重复 `base` 中已有的任意地址（按 `addr` 去重）；
/// - 候选间也去重（同一地址只出现一次）；
/// - 按离各自中心端口的距离升序排列（同距离按中心端口、预测端口升序），截断到最多 `max` 个；
/// - `radius == 0` 或 `max == 0` 时返回空。
#[must_use]
pub(crate) fn add_predicted_targets(
    base: &[RemoteCandidate],
    radius: u16,
    max: usize,
) -> Vec<RemoteCandidate> {
    if radius == 0 || max == 0 {
        return Vec::new();
    }

    // 已有地址（无论 kind/proto）都视为重复目标。
    let mut seen: HashSet<SocketAddr> = base.iter().map(|c| c.addr).collect();
    // (离原端口距离, 原端口, 预测端口, 预测地址)
    let mut generated: Vec<(u32, u16, u16, SocketAddr)> = Vec::new();
    for cand in base {
        if cand.proto != CandidateProto::Udp || cand.kind != CandidateKind::ServerReflexive {
            continue;
        }
        let SocketAddr::V4(center) = cand.addr else {
            continue;
        };
        let center_port = center.port();
        let lo = center_port.saturating_sub(radius).max(1);
        let hi = center_port.saturating_add(radius);
        for port in lo..=hi {
            let addr = SocketAddr::V4(SocketAddrV4::new(*center.ip(), port));
            if !seen.insert(addr) {
                continue;
            }
            let dist = u32::from(center_port.abs_diff(port));
            generated.push((dist, center_port, port, addr));
        }
    }

    generated.sort_unstable_by_key(|&(dist, center_port, port, _)| (dist, center_port, port));
    generated
        .into_iter()
        .take(max)
        .map(|(_, _, _, addr)| RemoteCandidate {
            kind: CandidateKind::Predicted,
            proto: CandidateProto::Udp,
            addr,
            priority: PRIORITY_PREDICTED,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> SocketAddr {
        s.parse().expect("测试用地址字面量必须合法")
    }

    #[test]
    fn enum_u32_round_trip() {
        let kinds = [
            CandidateKind::Host,
            CandidateKind::ServerReflexive,
            CandidateKind::Mapped,
            CandidateKind::Predicted,
            CandidateKind::Relay,
        ];
        for (idx, kind) in kinds.into_iter().enumerate() {
            assert_eq!(kind_to_u32(kind), u32::try_from(idx).unwrap());
            assert_eq!(kind_from_u32(kind_to_u32(kind)), Some(kind));
        }
        assert_eq!(kind_from_u32(5), None);

        assert_eq!(proto_to_u32(CandidateProto::Udp), 0);
        assert_eq!(proto_to_u32(CandidateProto::Tcp), 1);
        assert_eq!(proto_from_u32(0), Some(CandidateProto::Udp));
        assert_eq!(proto_from_u32(1), Some(CandidateProto::Tcp));
        assert_eq!(proto_from_u32(2), None);
    }

    #[test]
    fn build_local_candidates_covers_all_sources_and_dedups() {
        let host = [Ipv4Addr::new(192, 168, 1, 10), Ipv4Addr::new(10, 0, 0, 5)];
        let v6 = [
            Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1),
            Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 2),
        ];
        // mapped 与第一条 srflx 同地址：去重后应保留 mapped。
        let mapped_addr = addr("203.0.113.7:40000");
        let srflx = [
            (1u8, addr("203.0.113.7:40000")),
            (2, addr("203.0.113.7:40002")),
        ];

        let cands = build_local_candidates(&host, 5000, &srflx, &v6, Some(5001), Some(mapped_addr));

        // 输入 7 条（2 v6 + 1 mapped + 2 srflx + 2 host），mapped 覆盖同地址 srflx → 6 条。
        assert_eq!(cands.len(), 6);
        let priorities: Vec<u32> = cands.iter().map(|c| c.priority).collect();
        assert_eq!(
            priorities,
            vec![
                PRIORITY_V6,
                PRIORITY_V6,
                PRIORITY_MAPPED,
                PRIORITY_REFLEXIVE,
                PRIORITY_HOST,
                PRIORITY_HOST,
            ]
        );

        // IPv6 全局地址：socket=V6_SOCKET、kind=Host、端口为 v6_udp_port。
        let first = &cands[0];
        assert_eq!(first.socket, V6_SOCKET);
        assert_eq!(first.kind, CandidateKind::Host);
        assert_eq!(first.proto, CandidateProto::Udp);
        assert_eq!(first.addr, SocketAddr::new(IpAddr::V6(v6[0]), 5001));
        assert_eq!(first.priority, PRIORITY_V6);
        assert_eq!(cands[1].addr, SocketAddr::new(IpAddr::V6(v6[1]), 5001));

        // 同地址只留 mapped（srflx 那条被去重掉）。
        let mapped = cands
            .iter()
            .find(|c| c.addr == mapped_addr)
            .expect("mapped 候选必须保留");
        assert_eq!(mapped.kind, CandidateKind::Mapped);
        assert_eq!(mapped.priority, PRIORITY_MAPPED);
        assert_eq!(mapped.socket, 0);
        assert!(
            !cands
                .iter()
                .any(|c| c.kind == CandidateKind::ServerReflexive && c.addr == mapped_addr),
            "同地址 srflx 应被 mapped 覆盖"
        );

        // 另一条 srflx 保留其 socket id。
        let srflx2 = cands
            .iter()
            .find(|c| c.addr == addr("203.0.113.7:40002"))
            .expect("第二条 srflx 必须存在");
        assert_eq!(srflx2.socket, 2);
        assert_eq!(srflx2.kind, CandidateKind::ServerReflexive);
        assert_eq!(srflx2.proto, CandidateProto::Udp);
        assert_eq!(srflx2.priority, PRIORITY_REFLEXIVE);

        // IPv4 host：主套接字 0 + primary_udp_port。
        let host_cands: Vec<&LocalCandidate> = cands
            .iter()
            .filter(|c| c.kind == CandidateKind::Host && c.addr.is_ipv4())
            .collect();
        assert_eq!(host_cands.len(), 2);
        assert!(host_cands.iter().all(|c| c.socket == 0
            && c.priority == PRIORITY_HOST
            && c.addr.port() == 5000
            && c.proto == CandidateProto::Udp));
        assert!(host_cands
            .iter()
            .any(|c| c.addr.ip() == IpAddr::V4(host[0])));
        assert!(host_cands
            .iter()
            .any(|c| c.addr.ip() == IpAddr::V4(host[1])));
    }

    #[test]
    fn build_local_candidates_omits_missing_sources() {
        // 没有 v6 端口、没有 mapped、没有 srflx、没有 host_v4 → 空。
        let cands = build_local_candidates(&[], 5000, &[], &[Ipv6Addr::LOCALHOST], None, None);
        assert_eq!(cands.len(), 0);

        // 只有 host_v4。
        let cands = build_local_candidates(
            &[Ipv4Addr::new(192, 168, 1, 2)],
            5000,
            &[],
            &[],
            Some(5001),
            None,
        );
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].kind, CandidateKind::Host);
        assert_eq!(cands[0].socket, 0);
        assert_eq!(cands[0].priority, PRIORITY_HOST);
        assert_eq!(cands[0].addr, addr("192.168.1.2:5000"));
    }

    #[test]
    fn sort_remote_orders_by_priority_prefers_ipv6_and_dedups() {
        let make = |kind, proto, addr: &str, priority| RemoteCandidate {
            kind,
            proto,
            addr: self::addr(addr),
            priority,
        };
        let mut cands = vec![
            make(
                CandidateKind::Host,
                CandidateProto::Udp,
                "203.0.113.5:5000",
                PRIORITY_HOST,
            ),
            make(
                CandidateKind::Host,
                CandidateProto::Udp,
                "[2001:db8::1]:5000",
                PRIORITY_HOST,
            ),
            make(
                CandidateKind::ServerReflexive,
                CandidateProto::Udp,
                "203.0.113.5:40000",
                PRIORITY_REFLEXIVE,
            ),
            make(
                CandidateKind::ServerReflexive,
                CandidateProto::Udp,
                "[2001:db8::1]:40000",
                PRIORITY_REFLEXIVE,
            ),
            // 与第 3 条 (proto, addr) 完全相同的重复项。
            make(
                CandidateKind::ServerReflexive,
                CandidateProto::Udp,
                "203.0.113.5:40000",
                PRIORITY_REFLEXIVE,
            ),
            make(
                CandidateKind::Relay,
                CandidateProto::Tcp,
                "203.0.113.5:443",
                PRIORITY_TCP,
            ),
        ];

        sort_remote(&mut cands);

        assert_eq!(cands.len(), 5, "同 (proto, addr) 只留一条");
        let priorities: Vec<u32> = cands.iter().map(|c| c.priority).collect();
        assert_eq!(
            priorities,
            vec![
                PRIORITY_REFLEXIVE,
                PRIORITY_REFLEXIVE,
                PRIORITY_HOST,
                PRIORITY_HOST,
                PRIORITY_TCP,
            ]
        );
        // 同优先级 IPv6 在前。
        assert!(cands[0].addr.is_ipv6());
        assert!(cands[1].addr.is_ipv4());
        assert!(cands[2].addr.is_ipv6());
        assert!(cands[3].addr.is_ipv4());
        assert_eq!(cands[4].kind, CandidateKind::Relay);
        assert_eq!(cands[4].proto, CandidateProto::Tcp);
    }

    #[test]
    fn add_predicted_targets_expands_only_udp_v4_srflx() {
        let base = vec![
            RemoteCandidate {
                kind: CandidateKind::ServerReflexive,
                proto: CandidateProto::Udp,
                addr: addr("203.0.113.7:40000"),
                priority: PRIORITY_REFLEXIVE,
            },
            RemoteCandidate {
                kind: CandidateKind::Host,
                proto: CandidateProto::Udp,
                addr: addr("192.168.1.10:40000"),
                priority: PRIORITY_HOST,
            },
            RemoteCandidate {
                kind: CandidateKind::Relay,
                proto: CandidateProto::Udp,
                addr: addr("198.51.100.1:40000"),
                priority: PRIORITY_TCP,
            },
            RemoteCandidate {
                kind: CandidateKind::ServerReflexive,
                proto: CandidateProto::Tcp,
                addr: addr("203.0.113.7:41000"),
                priority: PRIORITY_TCP,
            },
            RemoteCandidate {
                kind: CandidateKind::ServerReflexive,
                proto: CandidateProto::Udp,
                addr: addr("[2001:db8::1]:40000"),
                priority: PRIORITY_REFLEXIVE,
            },
        ];

        let pred = add_predicted_targets(&base, 2, 32);

        // 仅以 203.0.113.7:40000 为中心扩展 [39998, 40002]，去掉中心自身 → 4 条。
        assert_eq!(pred.len(), 4);
        let addrs: Vec<SocketAddr> = pred.iter().map(|c| c.addr).collect();
        assert_eq!(
            addrs,
            vec![
                addr("203.0.113.7:39999"),
                addr("203.0.113.7:40001"),
                addr("203.0.113.7:39998"),
                addr("203.0.113.7:40002"),
            ]
        );
        assert!(pred.iter().all(|c| c.kind == CandidateKind::Predicted
            && c.proto == CandidateProto::Udp
            && c.priority == PRIORITY_PREDICTED));
    }

    #[test]
    fn add_predicted_targets_excludes_existing_and_caps_at_max() {
        let center = RemoteCandidate {
            kind: CandidateKind::ServerReflexive,
            proto: CandidateProto::Udp,
            addr: addr("203.0.113.7:40000"),
            priority: PRIORITY_REFLEXIVE,
        };
        let existing = RemoteCandidate {
            kind: CandidateKind::Host,
            proto: CandidateProto::Udp,
            addr: addr("203.0.113.7:40001"),
            priority: PRIORITY_HOST,
        };

        // 已有地址不分 kind/proto 都不重复生成。
        let existing_tcp = RemoteCandidate {
            kind: CandidateKind::Relay,
            proto: CandidateProto::Tcp,
            addr: addr("203.0.113.7:40002"),
            priority: PRIORITY_TCP,
        };

        // radius=4 → [39996, 40004] 共 9 个端口，去掉中心 40000 与已有 40001、40002 → 6 条。
        let pred = add_predicted_targets(&[center.clone(), existing, existing_tcp], 4, 32);
        assert_eq!(pred.len(), 6);
        assert!(pred.iter().all(|c| c.addr != addr("203.0.113.7:40000")));
        assert!(pred.iter().all(|c| c.addr != addr("203.0.113.7:40001")));
        assert!(pred.iter().all(|c| c.addr != addr("203.0.113.7:40002")));

        // 上限 max 生效：取离原端口最近的 3 个。
        let pred = add_predicted_targets(std::slice::from_ref(&center), 10, 3);
        let ports: Vec<u16> = pred.iter().map(|c| c.addr.port()).collect();
        assert_eq!(ports, vec![39999, 40001, 39998], "离原端口最近的最先");

        // radius=0 或 max=0 → 空。
        assert_eq!(
            add_predicted_targets(std::slice::from_ref(&center), 0, 32).len(),
            0
        );
        assert_eq!(add_predicted_targets(&[center], 4, 0).len(), 0);
    }

    #[test]
    fn add_predicted_targets_excludes_zero_port_and_saturates_range() {
        let srflx = |addr_str: &str| RemoteCandidate {
            kind: CandidateKind::ServerReflexive,
            proto: CandidateProto::Udp,
            addr: addr(addr_str),
            priority: PRIORITY_REFLEXIVE,
        };

        // 靠近 0：下界夹到 1，绝不生成端口 0。
        let pred = add_predicted_targets(&[srflx("203.0.113.7:1")], 3, 32);
        let ports: Vec<u16> = pred.iter().map(|c| c.addr.port()).collect();
        assert_eq!(ports, vec![2, 3, 4]);

        // 靠近 u16::MAX：上界饱和不溢出。
        let pred = add_predicted_targets(&[srflx("203.0.113.7:65534")], 3, 32);
        let ports: Vec<u16> = pred.iter().map(|c| c.addr.port()).collect();
        assert_eq!(ports, vec![65533, 65535, 65532, 65531]);
    }

    #[test]
    fn add_predicted_targets_empty_without_srflx() {
        let host = RemoteCandidate {
            kind: CandidateKind::Host,
            proto: CandidateProto::Udp,
            addr: addr("192.168.1.10:5000"),
            priority: PRIORITY_HOST,
        };
        assert_eq!(add_predicted_targets(&[host], 8, 32).len(), 0);
        assert_eq!(add_predicted_targets(&[], 8, 32).len(), 0);
    }
}
