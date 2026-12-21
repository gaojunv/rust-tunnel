use super::*;

/// 测试用包大小：12 500 字节 = 100 kbit，在 10 ms 包间隔下正好 10 Mbps。
const PACKET_BYTES: u32 = 12_500;

/// 简化的 FIFO 瓶颈链路模型：按「包字节 / 容量」串行化，给出到达（排空）时间。
struct LinkSim {
    capacity_kbps: u32,
    next_free_us: i64,
}

impl LinkSim {
    fn new(capacity_kbps: u32) -> Self {
        Self {
            capacity_kbps,
            next_free_us: i64::MIN / 4,
        }
    }

    fn deliver(&mut self, send_ts_us: i64, size_bytes: u32) -> i64 {
        let service_us =
            u64::from(size_bytes).saturating_mul(8_000) / u64::from(self.capacity_kbps.max(1));
        let service_us = i64::try_from(service_us).unwrap_or(i64::MAX);
        let start = send_ts_us.max(self.next_free_us);
        self.next_free_us = start.saturating_add(service_us);
        self.next_free_us
    }
}

/// 闭环驱动一个包：发送时刻为 `*send_us`，按当前估计值决定下一个包的发送间隔。
fn step_packet(
    bw: &mut BandwidthEstimator,
    link: &mut LinkSim,
    send_us: &mut i64,
    pacing_kbps: &mut u32,
) -> BandwidthEstimate {
    let recv = link.deliver(*send_us, PACKET_BYTES);
    let latest = bw.on_packet(*send_us, recv, PACKET_BYTES);
    if latest.kbps > 0 {
        *pacing_kbps = latest.kbps;
    }
    let interval =
        u64::from(PACKET_BYTES).saturating_mul(8_000) / u64::from((*pacing_kbps).max(100));
    let interval = i64::try_from(interval.max(1)).unwrap_or(i64::MAX);
    *send_us = send_us.saturating_add(interval);
    latest
}

#[test]
fn trendline_steady_stream_is_normal() {
    let mut trendline = TrendlineEstimator::new();
    for i in 0..40_i64 {
        trendline.on_sample(i * 10_000, 1_000 + i * 10_000);
    }
    assert_eq!(trendline.state(), TrendState::Normal);
    let trend = trendline.trend();
    assert!(trend.abs() < 1e-3, "稳态延迟梯度应为 0，实际 {trend}");
}

#[test]
fn trendline_queue_growth_flags_overuse_within_five_samples() {
    let mut trendline = TrendlineEstimator::new();
    let mut send_us = 0_i64;
    let mut recv_us = 0_i64;
    // 稳态：发送间隔 = 到达间隔（10 ms）。
    for _ in 0..25 {
        trendline.on_sample(send_us, recv_us);
        send_us += 10_000;
        recv_us += 10_000;
    }
    assert_eq!(trendline.state(), TrendState::Normal);

    // 队列开始累积：发送每 2.5 ms 一包，链路仍按 10 ms 排出一包（到达间隔 10 ms）。
    let mut first_overuse = None;
    for step in 1..=5 {
        send_us += 2_500;
        recv_us += 10_000;
        trendline.on_sample(send_us, recv_us);
        if trendline.state() == TrendState::Overuse {
            first_overuse = Some(step);
            break;
        }
    }
    let step = first_overuse.expect("队列增长后 3–5 个样本内应判 Overuse");
    assert!(
        (3..=5).contains(&step),
        "应在 3–5 个样本内判 Overuse，实际第 {step} 个"
    );
    assert!(trendline.trend() > OVERUSE_TREND_THRESHOLD);
}

#[test]
fn trendline_drain_flags_underuse() {
    let mut trendline = TrendlineEstimator::new();
    let mut send_us = 0_i64;
    let mut recv_us = 0_i64;
    // 先让队列持续累积 ~250 ms，判 Overuse。
    for _ in 0..25 {
        trendline.on_sample(send_us, recv_us);
        send_us += 2_500;
        recv_us += 10_000;
    }
    assert_eq!(trendline.state(), TrendState::Overuse);

    // 转入排空：发送放慢到每 20 ms 一包，链路仍按 10 ms 排空 → 到达间隔 10 ms。
    let mut first_underuse = None;
    for step in 1..=20 {
        send_us += 20_000;
        recv_us += 10_000;
        trendline.on_sample(send_us, recv_us);
        if trendline.state() == TrendState::Underuse {
            first_underuse = Some(step);
            break;
        }
    }
    let step = first_underuse.expect("排空后 20 个样本内应判 Underuse");
    assert!(trendline.trend() < UNDERUSE_TREND_THRESHOLD, "step {step}");
}

#[test]
fn trend_state_hysteresis_bands() {
    let mut trendline = TrendlineEstimator::new();
    trendline.update_state(0.12);
    assert_eq!(trendline.state(), TrendState::Overuse);
    trendline.update_state(0.07);
    assert_eq!(trendline.state(), TrendState::Overuse, "滞回带内保持过载");
    trendline.update_state(0.04);
    assert_eq!(trendline.state(), TrendState::Normal);
    trendline.update_state(-0.12);
    assert_eq!(trendline.state(), TrendState::Underuse);
    trendline.update_state(-0.07);
    assert_eq!(trendline.state(), TrendState::Underuse, "滞回带内保持排空");
    trendline.update_state(-0.04);
    assert_eq!(trendline.state(), TrendState::Normal);
    assert!((trendline.trend() - -0.04).abs() < f32::EPSILON);
}

#[test]
fn trendline_ignores_reordered_and_duplicate_samples() {
    let mut trendline = TrendlineEstimator::new();
    for i in 0..25_i64 {
        trendline.on_sample(i * 10_000, 5_000 + i * 10_000);
    }
    assert_eq!(trendline.state(), TrendState::Normal);

    // 发送时间倒退（乱序）：忽略。
    trendline.on_sample(10_000, 300_000);
    // 到达时间倒退：忽略。
    trendline.on_sample(260_000, 5_000);
    // 时间不前进（重复）：忽略。
    trendline.on_sample(240_000, 245_000);
    assert!(trendline.trend().is_finite());
    assert_eq!(trendline.state(), TrendState::Normal);

    // 后续正常队列增长仍能判过载（乱序样本没有污染窗口基准）。
    let mut send_us = 250_000_i64;
    let mut recv_us = 255_000_i64;
    let mut overuse = false;
    for _ in 0..10 {
        send_us += 2_500;
        recv_us += 10_000;
        trendline.on_sample(send_us, recv_us);
        if trendline.state() == TrendState::Overuse {
            overuse = true;
            break;
        }
    }
    assert!(overuse, "乱序样本之后仍应能判 Overuse");
}

#[test]
fn trendline_timestamp_wrap_resets_cleanly() {
    let mut trendline = TrendlineEstimator::new();
    let base = i64::MAX - 400_000;
    let mut send_us = base;
    let mut recv_us = base + 5_000;
    for _ in 0..25 {
        trendline.on_sample(send_us, recv_us);
        send_us += 10_000;
        recv_us += 10_000;
    }
    assert_eq!(trendline.state(), TrendState::Normal);

    // 回绕到负半轴：以新纪元重新累积（到达每样本 +15 ms、发送 +10 ms → 延迟增长）。
    let mut send_us = i64::MIN + 25_000;
    let mut recv_us = i64::MIN + 30_000;
    let mut saw_overuse = false;
    for _ in 0..25 {
        trendline.on_sample(send_us, recv_us);
        assert!(trendline.trend().is_finite());
        assert!((-1.0..=1.0).contains(&trendline.trend()));
        if trendline.state() == TrendState::Overuse {
            saw_overuse = true;
            break;
        }
        send_us += 10_000;
        recv_us += 15_000;
    }
    assert!(saw_overuse, "回绕后应能重新拟合出 Overuse");
}

#[test]
fn bandwidth_estimate_settles_within_20_percent_of_steady_throughput() {
    let mut bw = BandwidthEstimator::new();
    let mut link = LinkSim::new(40_000);
    let mut est = bw.estimate();
    // 发送固定 10 Mbps（每 10 ms 一包 12.5 KB），链路 40 Mbps 无排队。
    for i in 0..150_i64 {
        let send_us = i * 10_000;
        let recv_us = link.deliver(send_us, PACKET_BYTES);
        est = bw.on_packet(send_us, recv_us, PACKET_BYTES);
    }
    let kbps = est.kbps;
    assert!(
        (8_000..=12_000).contains(&kbps),
        "稳态估计应落在实测吞吐 ±20%，实际 {kbps} kbps"
    );
    assert_eq!(est.state, TrendState::Normal);
    assert_eq!(est.loss_permille, 0);
}

#[test]
fn bandwidth_presses_down_within_five_samples_when_queue_builds() {
    let mut bw = BandwidthEstimator::new();
    let mut link = LinkSim::new(40_000);
    let mut send_us = 0_i64;
    let mut est = bw.estimate();
    for _ in 0..100 {
        let recv_us = link.deliver(send_us, PACKET_BYTES);
        est = bw.on_packet(send_us, recv_us, PACKET_BYTES);
        send_us += 10_000;
    }
    let before = est.kbps;
    assert!(before > 0);
    assert_eq!(est.state, TrendState::Normal);

    // 链路容量骤降到 0.5 Mbps：每包串行化 200 ms，而发送仍是每 10 ms 一包。
    link.capacity_kbps = 500;
    let mut pressed_at = None;
    for step in 1..=5 {
        let recv_us = link.deliver(send_us, PACKET_BYTES);
        est = bw.on_packet(send_us, recv_us, PACKET_BYTES);
        send_us += 10_000;
        if est.state == TrendState::Overuse && est.kbps < before {
            pressed_at = Some(step);
            break;
        }
    }
    let step = pressed_at.expect("队列开始增长后 5 个样本内应判 Overuse 并压低估计");
    assert!((1..=5).contains(&step));
    let after = est.kbps;
    assert!(after < before, "过载应压低估计：{before} → {after}");
}

#[test]
fn bandwidth_estimate_converges_across_capacity_steps() {
    let mut bw = BandwidthEstimator::new();
    let mut link = LinkSim::new(40_000);
    let mut send_us = 0_i64;
    let mut pacing_kbps = 40_000_u32;
    let mut est = bw.estimate();

    // 阶段 1：40 Mbps 链路预热 2 s。
    let start = send_us;
    while send_us - start < 2_000_000 {
        est = step_packet(&mut bw, &mut link, &mut send_us, &mut pacing_kbps);
    }
    let kbps = est.kbps;
    assert!(
        (32_000..=48_000).contains(&kbps),
        "40 Mbps 稳态估计越界：{kbps}"
    );

    // 阶段 2：容量阶跃 40 → 10 Mbps，测收敛到 ±20% 的时间。
    link.capacity_kbps = 10_000;
    let phase_start = send_us;
    let mut converged_at = None;
    while send_us - phase_start < 5_000_000 {
        est = step_packet(&mut bw, &mut link, &mut send_us, &mut pacing_kbps);
        if (8_000..=12_000).contains(&est.kbps) {
            converged_at = Some(send_us - phase_start);
            break;
        }
    }
    let t10 = converged_at.expect("40 → 10 Mbps 应在 5 s 内收敛");
    assert!(
        t10 <= 2_000_000,
        "40 → 10 Mbps 收敛耗时 {:.2} s，超过 2 s",
        integer_to_f64(t10) / 1_000_000.0
    );
    assert!(
        est.trend.is_finite() && (-1.0..=1.0).contains(&est.trend),
        "trend 必须有限且有界"
    );

    // 阶段 3：容量阶跃 10 → 20 Mbps。
    link.capacity_kbps = 20_000;
    let phase_start = send_us;
    let mut converged_at = None;
    while send_us - phase_start < 5_000_000 {
        est = step_packet(&mut bw, &mut link, &mut send_us, &mut pacing_kbps);
        if (16_000..=24_000).contains(&est.kbps) {
            converged_at = Some(send_us - phase_start);
            break;
        }
    }
    let t20 = converged_at.expect("10 → 20 Mbps 应在 5 s 内收敛");
    assert!(
        t20 <= 3_000_000,
        "10 → 20 Mbps 收敛耗时 {:.2} s，超过 3 s",
        integer_to_f64(t20) / 1_000_000.0
    );

    // 阶段 4：收敛后 2 s 内保持在 20 Mbps ±20% 内（不振荡越界）。
    let phase_start = send_us;
    while send_us - phase_start < 2_000_000 {
        est = step_packet(&mut bw, &mut link, &mut send_us, &mut pacing_kbps);
        let kbps = est.kbps;
        let state = est.state;
        assert!(
            (15_000..=25_000).contains(&kbps),
            "20 Mbps 稳态估计越界：{kbps} kbps（state {state:?}）"
        );
    }
}

#[test]
fn bandwidth_loss_above_10_percent_caps_estimate() {
    let mut bw = BandwidthEstimator::new();
    let mut link = LinkSim::new(40_000);
    let mut send_us = 0_i64;
    let mut est = bw.estimate();
    for _ in 0..150 {
        let recv_us = link.deliver(send_us, PACKET_BYTES);
        est = bw.on_packet(send_us, recv_us, PACKET_BYTES);
        send_us += 10_000;
    }
    let before = est.kbps;
    assert!(before > 0);

    // 5% 丢包：只记录，不钳制。
    bw.on_loss(50, 1000);
    assert_eq!(bw.estimate().loss_permille, 50);
    assert_eq!(bw.estimate().kbps, before);

    // 15% 丢包：立刻钳到实测吞吐以内（< 稳态估计）。
    bw.on_loss(150, 1000);
    let capped = bw.estimate();
    assert_eq!(capped.loss_permille, 150);
    let capped_kbps = capped.kbps;
    assert!(
        capped_kbps < before,
        "丢包 >10% 应钳低估计：{before} → {capped_kbps}"
    );

    // 丢包未回落期间暂停加性上升：连续喂包估计不涨。
    for _ in 0..40 {
        let recv_us = link.deliver(send_us, PACKET_BYTES);
        est = bw.on_packet(send_us, recv_us, PACKET_BYTES);
        send_us += 10_000;
        assert!(est.kbps <= capped.kbps, "丢包钳制期间不应上升");
    }

    // 丢包清零后恢复上升。
    bw.on_loss(0, 1000);
    assert_eq!(bw.estimate().loss_permille, 0);
    for _ in 0..60 {
        let recv_us = link.deliver(send_us, PACKET_BYTES);
        est = bw.on_packet(send_us, recv_us, PACKET_BYTES);
        send_us += 10_000;
    }
    let recovered = est.kbps;
    assert!(
        recovered > capped_kbps,
        "丢包回落后应恢复上升：{capped_kbps} → {recovered}"
    );
    // total == 0 视为无样本：丢包率清零。
    bw.on_loss(7, 0);
    assert_eq!(bw.estimate().loss_permille, 0);
}

#[test]
fn bandwidth_estimator_handles_reorder_and_timestamp_wrap() {
    let mut bw = BandwidthEstimator::new();
    let mut link = LinkSim::new(40_000);
    let mut send_us = 0_i64;
    let mut est = bw.estimate();
    for _ in 0..30 {
        let recv_us = link.deliver(send_us, PACKET_BYTES);
        est = bw.on_packet(send_us, recv_us, PACKET_BYTES);
        send_us += 10_000;
    }
    assert!(est.kbps > 0);
    // 乱序包（到达时间倒退）：整包忽略，快照不变。
    let stale = bw.on_packet(send_us - 50_000, send_us - 40_000, PACKET_BYTES);
    assert_eq!(stale, est);

    // i64 回绕：时间戳从 MAX 附近跳到 MIN 附近，不 panic、保留估计、重新开始追踪。
    let mut wrapped = BandwidthEstimator::new();
    let mut link = LinkSim::new(40_000);
    link.next_free_us = i64::MIN / 4;
    let mut send_us = i64::MAX - 600_000;
    for _ in 0..30 {
        let recv_us = link.deliver(send_us, PACKET_BYTES);
        wrapped.on_packet(send_us, recv_us, PACKET_BYTES);
        send_us += 10_000;
    }
    assert!(wrapped.estimate().kbps > 0);
    let kept = wrapped.estimate().kbps;
    link.next_free_us = i64::MIN / 4;
    let mut send_us = i64::MIN + 100_000;
    for _ in 0..60 {
        let recv_us = link.deliver(send_us, PACKET_BYTES);
        let snap = wrapped.on_packet(send_us, recv_us, PACKET_BYTES);
        assert!(snap.trend.is_finite());
        assert!((-1.0..=1.0).contains(&snap.trend));
        send_us += 10_000;
    }
    let after = wrapped.estimate();
    assert!(after.kbps > 0, "回绕后应继续生效");
    let after_kbps = after.kbps;
    assert!(
        (kept / 2..=kept.saturating_mul(2).max(kept + 1000)).contains(&after_kbps),
        "回绕只重置追踪、不应抹掉已收敛的估计：{kept} → {after_kbps}"
    );
}

#[test]
fn reset_clears_all_state() {
    let mut bw = BandwidthEstimator::new();
    assert_eq!(bw.estimate(), BandwidthEstimate::default());
    assert_eq!(bw.measured_kbps(), None);

    let mut link = LinkSim::new(40_000);
    let mut send_us = 0_i64;
    for _ in 0..40 {
        let recv_us = link.deliver(send_us, PACKET_BYTES);
        bw.on_packet(send_us, recv_us, PACKET_BYTES);
        send_us += 10_000;
    }
    bw.on_loss(200, 1000);
    assert!(bw.estimate().kbps > 0);

    bw.reset();
    assert_eq!(bw.estimate(), BandwidthEstimate::default());
    assert_eq!(bw.measured_kbps(), None);
}
