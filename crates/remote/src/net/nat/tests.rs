use super::*;

#[test]
fn failure_ttl_is_two_minutes() {
    assert_eq!(NAT_FAILURE_TTL, Duration::from_secs(120));
}

#[test]
fn classify_is_table_driven() {
    // 同一套接字、两个不同目的端口观测到同一源端口 → cone。
    assert_eq!(classify(Some(40000), Some(40000)), NatClass::Cone);
    // 观测到不同源端口 → 对称 NAT。
    assert_eq!(classify(Some(40000), Some(41234)), NatClass::Symmetric);
    // 任一探测超时/缺失 → 判不出来，fail-open。
    assert_eq!(classify(None, Some(40000)), NatClass::Unknown);
    assert_eq!(classify(Some(40000), None), NatClass::Unknown);
    assert_eq!(classify(None, None), NatClass::Unknown);
}

#[tokio::test(start_paused = true)]
async fn symmetric_punches_outside_cooldown_and_is_suppressed_inside() {
    let cache = NatCache::new();
    // 对称 NAT 不再硬否决：没失败过就照打（分类只作提示）。
    assert!(
        cache.should_punch("peer-1", NatClass::Symmetric),
        "对称 NAT 冷却外可打"
    );
    // 成功不清任何东西（本来也没失败记录），依然可打。
    cache.record_success("peer-1");
    assert!(cache.should_punch("peer-1", NatClass::Symmetric));

    // 失败后进入 TTL 冷却：对称 NAT 同样被抑制。
    cache.record_failure("peer-1");
    assert!(
        !cache.should_punch("peer-1", NatClass::Symmetric),
        "TTL 内应抑制"
    );

    // 冷却结束后恢复：对称 NAT 也重新允许尝试。
    tokio::time::advance(NAT_FAILURE_TTL + Duration::from_secs(1)).await;
    assert!(
        cache.should_punch("peer-1", NatClass::Symmetric),
        "TTL 过后对称 NAT 恢复可打"
    );
}

#[test]
fn cone_and_unknown_default_to_punching() {
    let cache = NatCache::new();
    assert!(
        cache.should_punch("peer-1", NatClass::Cone),
        "没失败过就该打"
    );
    assert!(
        cache.should_punch("peer-1", NatClass::Unknown),
        "未知也 fail-open 照打"
    );
}

#[tokio::test(start_paused = true)]
async fn failure_suppresses_within_ttl_and_expires_after() {
    let cache = NatCache::new();
    assert!(cache.should_punch("peer-1", NatClass::Cone));
    cache.record_failure("peer-1");
    assert_eq!(cache.len(), 1);

    // TTL 内：不打。
    assert!(
        !cache.should_punch("peer-1", NatClass::Cone),
        "TTL 内应抑制"
    );
    assert!(
        !cache.should_punch("peer-1", NatClass::Unknown),
        "Unknown 也受抑制"
    );
    assert!(
        !cache.should_punch("peer-1", NatClass::Symmetric),
        "Symmetric 冷却外才打折，冷却内同样受抑制"
    );
    // 另一个对端不受影响（按 key 索引）。
    assert!(cache.should_punch("peer-2", NatClass::Cone));

    // 逼近 TTL 边界：仍不打。
    tokio::time::advance(NAT_FAILURE_TTL.saturating_sub(Duration::from_secs(1))).await;
    assert!(!cache.should_punch("peer-1", NatClass::Cone));

    // 越过 TTL：恢复。
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(
        cache.should_punch("peer-1", NatClass::Cone),
        "TTL 过后应恢复"
    );
}

#[tokio::test(start_paused = true)]
async fn record_success_clears_failure() {
    let cache = NatCache::new();
    cache.record_failure("peer-1");
    assert!(!cache.should_punch("peer-1", NatClass::Cone));
    cache.record_success("peer-1");
    assert_eq!(cache.len(), 0, "成功应清掉失败记录");
    assert!(cache.should_punch("peer-1", NatClass::Cone));
}

#[test]
fn profile_same_port_is_address_dependent_or_unknown() {
    let p = profile(Some(40000), Some(40000), &[]);
    assert_eq!(p.mapping, MappingBehavior::AddressDependentOrUnknown);
    assert_eq!(p.predictable, None, "仅 1 个样本不足以判断可预测性");
    assert_eq!(p.observed_len, 1);
    assert_eq!(&p.observed_ports[..1], &[40000]);
}

#[test]
fn profile_different_ports_is_apdm_and_unpredictable_when_span_is_large() {
    let p = profile(Some(40000), Some(41234), &[]);
    assert_eq!(p.mapping, MappingBehavior::AddressAndPortDependent);
    assert_eq!(
        p.predictable,
        Some(false),
        "跨度 1234 超过阈值，判为不可预测"
    );
    assert_eq!(p.observed_len, 2);
    assert_eq!(&p.observed_ports[..2], &[40000, 41234]);
}

#[test]
fn profile_single_port_with_two_observed_siblings_is_apdm() {
    // 只有一个主观测，但 sibling 观测到两个不同端口 → 仍判 APDM。
    let p = profile(Some(40000), None, &[40001, 40002]);
    assert_eq!(p.mapping, MappingBehavior::AddressAndPortDependent);
    assert_eq!(p.predictable, Some(true));
    assert_eq!(p.observed_len, 3);
    assert_eq!(&p.observed_ports[..3], &[40000, 40001, 40002]);

    // 只有一个 sibling 观测：不足以判 APDM，仍为 Unknown。
    let p = profile(None, Some(40000), &[40001]);
    assert_eq!(p.mapping, MappingBehavior::Unknown);
    assert_eq!(p.predictable, Some(true));
    assert_eq!(p.observed_len, 2);
}

#[test]
fn profile_contiguous_siblings_are_predictable() {
    let p = profile(Some(40000), Some(40000), &[40001, 40002, 40003]);
    assert_eq!(p.mapping, MappingBehavior::AddressDependentOrUnknown);
    assert_eq!(p.predictable, Some(true));
    assert_eq!(p.observed_len, 4);
    assert_eq!(&p.observed_ports[..4], &[40000, 40001, 40002, 40003]);

    // sibling 与主观测重复：去重后仍能判定可预测。
    let p = profile(Some(40000), Some(40000), &[40000, 40001]);
    assert_eq!(p.predictable, Some(true));
    assert_eq!(p.observed_len, 2);
    assert_eq!(&p.observed_ports[..2], &[40000, 40001]);
}

#[test]
fn profile_huge_span_siblings_are_unpredictable() {
    let p = profile(Some(1000), Some(1000), &[60000]);
    assert_eq!(p.predictable, Some(false));
    assert_eq!(p.observed_len, 2);
    assert_eq!(&p.observed_ports[..2], &[1000, 60000]);
}

#[test]
fn profile_ignores_zero_ports() {
    // 0 不是有效观测端口：主端口为 0 相当于缺失 → Unknown、无样本。
    let p = profile(Some(0), None, &[0]);
    assert_eq!(p.mapping, MappingBehavior::Unknown);
    assert_eq!(p.predictable, None);
    assert_eq!(p.observed_len, 0);
}

#[test]
fn profile_truncates_observed_ports_to_eight() {
    let siblings: Vec<u16> = (50000..50012).collect();
    let p = profile(Some(50000), Some(50001), &siblings);
    assert_eq!(p.observed_len, 8);
    assert_eq!(
        p.observed_ports,
        [50000, 50001, 50002, 50003, 50004, 50005, 50006, 50007]
    );
    assert_eq!(p.predictable, Some(true));
}

#[test]
fn predicted_ports_cover_neighborhood_excluding_observed() {
    let p = profile(Some(40000), Some(40000), &[40001, 40002]);
    assert_eq!(p.predictable, Some(true));
    // 观测 {40000, 40001, 40002}，radius=2 → 邻域 [39998, 40004] 去掉已观测。
    // 距离升序、同距离端口升序：39999/40003(d=1) 先于 39998/40004(d=2)。
    assert_eq!(predicted_ports(&p, 2), vec![39999, 40003, 39998, 40004]);
}

#[test]
fn predicted_ports_prefer_holes_inside_observed_interval() {
    let p = profile(Some(40000), Some(40002), &[]);
    assert_eq!(p.predictable, Some(true));
    // 观测 {40000, 40002}，空档 40001 距离为 0 最先给出。
    assert_eq!(predicted_ports(&p, 1), vec![40001, 39999, 40003]);
}

#[test]
fn predicted_ports_are_capped_at_twelve() {
    let p = profile(Some(40000), Some(40001), &[40002, 40003]);
    // radius=10 → 下方 39990..39999（10 个）+ 上方 40004..40013（10 个）= 20 个候选。
    let ports = predicted_ports(&p, 10);
    assert_eq!(ports.len(), 12);
    assert_eq!(
        ports,
        vec![
            39999, 40004, 39998, 40005, 39997, 40006, 39996, 40007, 39995, 40008, 39994, 40009
        ]
    );
    // 不包含任何已观测端口。
    for observed in [40000u16, 40001, 40002, 40003] {
        assert!(!ports.contains(&observed));
    }
}

#[test]
fn predicted_ports_exclude_zero_and_saturate_at_u16_max() {
    // 靠近 0：邻域下界被夹到 1，0 绝不出现。
    let low = profile(Some(1), Some(2), &[]);
    assert_eq!(low.predictable, Some(true));
    let ports = predicted_ports(&low, 3);
    assert!(!ports.contains(&0));
    assert_eq!(ports, vec![3, 4, 5]);

    // 靠近 u16::MAX：上界饱和，不溢出。
    let high = profile(Some(u16::MAX - 1), Some(u16::MAX), &[]);
    assert_eq!(high.predictable, Some(true));
    let ports = predicted_ports(&high, 3);
    assert_eq!(ports, vec![u16::MAX - 2, u16::MAX - 3, u16::MAX - 4]);
}

#[test]
fn predicted_ports_empty_when_unpredictable_or_insufficient_samples() {
    let unknown = profile(None, None, &[]);
    assert_eq!(unknown.predictable, None);
    assert_eq!(predicted_ports(&unknown, 4), Vec::<u16>::new());

    let single = profile(Some(40000), None, &[]);
    assert_eq!(single.predictable, None);
    assert_eq!(predicted_ports(&single, 4), Vec::<u16>::new());

    let far = profile(Some(1000), Some(60000), &[]);
    assert_eq!(far.predictable, Some(false));
    assert_eq!(predicted_ports(&far, 4), Vec::<u16>::new());
}
