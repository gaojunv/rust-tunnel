//! NAT 映射分类、NAT 画像与打洞失败缓存。
//!
//! # 语义（P0/P3 起）：分类只作提示，绝不硬否决
//!
//! 早期实现把「对称 NAT」当作一票否决：一旦分类为对称就直接走中继、完全不尝试打洞。
//! 但真实网络里「两个目的端口观测到不同源端口」并不罕见（端口受限锥形、对称 NAT 的
//! 部分方言、甚至探测服务端多实例），误判的代价是**永远放弃直连**。现在改为：
//!
//! - 分类结果只作日志/预算排序的提示，[`NatCache::should_punch`] 对
//!   [`NatClass::Symmetric`] 同样返回 `true`（只要该对端不在失败冷却 TTL 内）；
//! - 打洞失败后进 [`NAT_FAILURE_TTL`] 冷却，冷却期内不再白付打洞预算，TTL 过后自动恢复。
//!
//! # 分类方法（以及它为什么必须是「同一套接字、两个目的端口」）
//!
//! 用**同一个**套接字向**两个不同的目的端口**各发一条探测，再比对对端观测到的源端口：
//! 相等 → cone（更准确说只能确认到「地址相关或端点无关」），不等 → 对称（APDM）。
//!
//! 常见误判点：有人用**两个本地套接字**各发一条探测再比对源端口——这**恒不相等**（两个本地
//! 套接字本来就必然得到两个不同映射），因此无法区分「对称」与「端点无关」。判定必须落在
//! **同一套接字、不同目的**这一维上。
//!
//! # 诚实的局限
//!
//! 两个目的端口落在**同一个 IP**（NAT 探测服务通常只暴露一台）。因此本方法区分不了
//! 「端点无关」与「地址相关（ADM）」——两者都映射为
//! [`MappingBehavior::AddressDependentOrUnknown`]。地址无关但**端口依赖**的映射（现实中
//! 罕见）则会被误判成 cone，白打一次洞，由 [`NatCache`] 的失败缓存兜住。
//!
//! # NAT 画像与端口预测
//!
//! [`profile`] 把观测到的映射端口整理成 [`NatProfile`]：判定映射行为、评估端口是否呈现
//! 可预测的规律（跨度小），并把观测端口排序去重留给 [`predicted_ports`] 生成邻域预测端口。
//! 画像同样**只作排序/预测提示**，绝不作为禁止打洞的依据。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

/// 一次 NAT 探测的等待上限（两个目的端口**并发**各发一次，故最坏只等一个超时）。
///
/// 接线方（[`crate::signaling`] 的 `probe_nat`）**并发**向两个目的端口发出探测，再在
/// 本超时内最多收两条应答——而不是串行各等一次（串行最坏 2 × 800ms，而它在会话关键路径上）。
pub(crate) const NAT_PROBE_TIMEOUT: Duration = Duration::from_millis(800);

/// 打洞失败缓存的 TTL（120 秒）。
///
/// 两分钟：短于一次典型的网络切换（换 Wi-Fi、切热点）后用户重试的间隔，避免「换网络后还
/// 记着旧失败」；又足以覆盖同一对端的连续几次重连尝试，避免反复白付
/// [`crate::punch::PUNCH_BUDGET`] 打洞预算。
pub(crate) const NAT_FAILURE_TTL: Duration = Duration::from_secs(120);

/// NAT 映射类型（仅作提示，不再作为打洞与否的硬开关）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NatClass {
    /// 端点无关（或地址相关）映射：同一套接字对不同目的观测到同一映射，打洞可行性高。
    Cone,
    /// 地址+端口相关（对称 NAT）：分类上打洞成功率低，但**不再一票否决**，冷却外照打一次。
    Symmetric,
    /// 判不出来（老服务端没有 UDP NAT 端口、探测超时）：**fail-open，照打一次**。
    Unknown,
}

/// 映射行为（简化版 RFC 4787 / RFC 5780）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MappingBehavior {
    /// 端点无关（cone）：同一套接字对不同目的观测到同一映射。
    #[expect(
        dead_code,
        reason = "协议/RFC 5780 完整分类的保留变体：跨 IP 探测接入后才可能构造，同 IP 两端口只能给出保守分类"
    )]
    EndpointIndependent,
    /// 地址相关（ADM）：仅能测到同 IP 不同端口一致，跨 IP 未知；由同 IP 两端口一致时给出。
    AddressDependentOrUnknown,
    /// 地址+端口相关（APDM，对称 NAT）：同 IP 两个端口观测到不同映射。
    AddressAndPortDependent,
    /// 探测失败/老服务端，无法判定。
    Unknown,
}

/// 客户端 NAT 画像（只作排序/预测提示，绝不作为禁止打洞的依据）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NatProfile {
    /// 映射行为判定（见 [`MappingBehavior`]）。
    pub mapping: MappingBehavior,
    /// 多套接字映射端口是否呈现可预测规律（连续/小跨度）。`None` 表示样本不足（少于 2 个）。
    pub predictable: Option<bool>,
    /// 观测到的映射端口（升序去重，最多 8 个）。
    pub observed_ports: [u16; 8],
    /// `observed_ports` 中有效条数（`0..=8`）。
    pub observed_len: u8,
}

/// 把观测端口整理成排序去重的有效样本：忽略无效的 0 端口。
fn sorted_observed(
    port_main: Option<u16>,
    port_nat: Option<u16>,
    sibling_ports: &[u16],
) -> Vec<u16> {
    let mut ports: Vec<u16> = Vec::new();
    let ports_iter = [port_main, port_nat]
        .into_iter()
        .flatten()
        .chain(sibling_ports.iter().copied());
    for port in ports_iter {
        if port != 0 {
            ports.push(port);
        }
    }
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// 由观测端口构造客户端 NAT 画像。
///
/// # 映射行为判定
///
/// - `port_main` 与 `port_nat` 都有且不等 → [`MappingBehavior::AddressAndPortDependent`]（APDM）；
/// - `port_main` 与 `port_nat` 都有且相等 → [`MappingBehavior::AddressDependentOrUnknown`]
///   （探测只覆盖了同一个 IP 的两个目的端口，区分不了端点无关与地址相关，故取保守命名）；
/// - 只有一个有值，但 `sibling_ports` 里有 ≥ 2 个不同的有效观测端口 → 同样视为
///   [`MappingBehavior::AddressAndPortDependent`]；
/// - 其余（任一主观测缺失且无足够 sibling 佐证）→ [`MappingBehavior::Unknown`]。
///
/// # 可预测性
///
/// 样本（主观测 + siblings 去重）少于 2 个 → `predictable = None`。否则当
/// `max - min <= 64` 且 `max - min <= 32 × distinct`（端口密度合理）时为 `Some(true)`，
/// 反之为 `Some(false)`。
///
/// 纯函数、无 IO；0 端口视为无效观测被忽略。
#[must_use]
pub(crate) fn profile(
    port_main: Option<u16>,
    port_nat: Option<u16>,
    sibling_ports: &[u16],
) -> NatProfile {
    // 有效主观测：过滤 0 端口。
    let main = port_main.filter(|port| *port != 0);
    let nat = port_nat.filter(|port| *port != 0);
    let sibling_distinct = sorted_observed(None, None, sibling_ports).len();

    let mapping = match (main, nat) {
        (Some(a), Some(b)) if a != b => MappingBehavior::AddressAndPortDependent,
        (Some(_), Some(_)) => MappingBehavior::AddressDependentOrUnknown,
        (Some(_), None) | (None, Some(_)) if sibling_distinct >= 2 => {
            MappingBehavior::AddressAndPortDependent
        }
        _ => MappingBehavior::Unknown,
    };

    let observed = sorted_observed(port_main, port_nat, sibling_ports);
    let predictable = match (observed.first(), observed.last()) {
        (Some(&lo), Some(&hi)) if observed.len() >= 2 => {
            let span = usize::from(hi - lo);
            // 跨度不超过 64 且端口密度合理（跨度不超过 32 × 去重端口数）。
            Some(span <= 64 && span <= 32 * observed.len())
        }
        _ => None,
    };

    let mut observed_ports = [0u16; 8];
    let mut observed_len = 0u8;
    for (slot, port) in observed_ports.iter_mut().zip(observed.iter()) {
        *slot = *port;
        observed_len = observed_len.saturating_add(1);
    }

    NatProfile {
        mapping,
        predictable,
        observed_ports,
        observed_len,
    }
}

/// 由 NAT 画像生成邻域预测端口。
///
/// 仅当 `profile.predictable == Some(true)` 且观测端口非空时生效（否则返回空）。生成
/// 观测区间 `[min - radius, max + radius]` 内**不在**已观测端口中的端口（排除 0 端口），
/// 按离观测区间的距离升序（区间内的空洞距离为 0，最先给出），同距离按端口升序，最多 12 个。
#[must_use]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "端口预测纯函数：当前由 candidate::add_predicted_targets 承担候选生成，保留此 API 与单测"
    )
)]
pub(crate) fn predicted_ports(profile: &NatProfile, radius: u16) -> Vec<u16> {
    /// 单次预测最多返回的候选端口数。
    const MAX_PREDICTED_PORTS: usize = 12;

    if profile.predictable != Some(true) {
        return Vec::new();
    }
    let len = usize::from(profile.observed_len).min(profile.observed_ports.len());
    let observed: Vec<u16> = profile.observed_ports[..len]
        .iter()
        .copied()
        .filter(|port| *port != 0)
        .collect();
    let Some(&min) = observed.iter().min() else {
        return Vec::new();
    };
    let Some(&max) = observed.iter().max() else {
        return Vec::new();
    };

    let lo = min.saturating_sub(radius).max(1);
    let hi = max.saturating_add(radius);
    let mut candidates: Vec<(u16, u16)> = Vec::new();
    for port in lo..=hi {
        if observed.contains(&port) {
            continue;
        }
        // 到观测区间 [min, max] 的距离：区间内为 0，区间外为到最近端点的差。
        let dist = min.saturating_sub(port).max(port.saturating_sub(max));
        candidates.push((dist, port));
    }
    candidates.sort_unstable();
    candidates
        .into_iter()
        .take(MAX_PREDICTED_PORTS)
        .map(|(_, port)| port)
        .collect()
}

/// **纯函数**：同一套接字向**两个不同目的端口**各发一条探测后观测到的源端口。
///
/// 相等 → [`NatClass::Cone`]，不等 → [`NatClass::Symmetric`]，任一为 `None`（探测超时、
/// 老服务端无 UDP NAT 端口）→ [`NatClass::Unknown`]。
///
/// 内部复用 [`profile`] 的 mapping 判定（不带 sibling 样本）：这只是分类视图，结果仅作
/// 提示/排序，不做硬否决——是否真的发起打洞由 [`NatCache::should_punch`] 决定。
#[must_use]
pub(crate) fn classify(port_a: Option<u16>, port_b: Option<u16>) -> NatClass {
    match profile(port_a, port_b, &[]).mapping {
        MappingBehavior::AddressAndPortDependent => NatClass::Symmetric,
        MappingBehavior::EndpointIndependent | MappingBehavior::AddressDependentOrUnknown => {
            NatClass::Cone
        }
        MappingBehavior::Unknown => NatClass::Unknown,
    }
}

/// 进程内的打洞失败缓存（按调用方构造的 key 索引）。
///
/// key 由调用方决定（[`crate::signaling`] 传 `peer@network_fingerprint` 形式），本模块
/// 只把它当作不透明字符串，不关心格式。
///
/// # 为什么刻意不放 client-gui 的偏好文件
///
/// 它是**传输层状态**：随传输重建自然失效。偏好文件需要 schema + 持久化 + 失效策略，且跨
/// 网络切换会变陈旧。代价只是「App 重启后首次连某对端多付一次 [`crate::punch::PUNCH_BUDGET`]」。
///
/// 时钟用 [`tokio::time::Instant`]（而非 `std`）以便单测用虚拟时钟确定性地跨过 TTL。
#[derive(Debug, Default)]
pub(crate) struct NatCache {
    /// 对端 key → 最近一次失败时刻。
    failures: Mutex<HashMap<String, Instant>>,
}

impl NatCache {
    /// 建一张空缓存。
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 是否值得尝试打洞。
    ///
    /// 分类**不再硬否决**：`Cone` / `Symmetric` / `Unknown` 一视同仁——只要该 key 不在
    /// [`NAT_FAILURE_TTL`] 失败冷却内就返回 `true`。`_class` 参数保留给调用方传入，
    /// 用于日志/未来做打洞预算排序，不用于否决。
    #[must_use]
    pub(crate) fn should_punch(&self, peer_name: &str, _class: NatClass) -> bool {
        let Ok(guard) = self.failures.lock() else {
            // 锁中毒：按「没失败过」处理（fail-open，照打一次）。
            return true;
        };
        match guard.get(peer_name) {
            Some(at) => at.elapsed() >= NAT_FAILURE_TTL,
            None => true,
        }
    }

    /// 记录一次打洞失败（进入 TTL 冷却）。
    pub(crate) fn record_failure(&self, peer_name: &str) {
        if let Ok(mut guard) = self.failures.lock() {
            guard.insert(peer_name.to_owned(), Instant::now());
        }
    }

    /// 记录一次打洞成功（清掉失败记录，下次照打）。
    pub(crate) fn record_success(&self, peer_name: &str) {
        if let Ok(mut guard) = self.failures.lock() {
            guard.remove(peer_name);
        }
    }

    /// 当前缓存条目数（单测用）。
    #[cfg(test)]
    fn len(&self) -> usize {
        self.failures.lock().map_or(0, |guard| guard.len())
    }
}

#[cfg(test)]
mod tests {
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
}
