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
