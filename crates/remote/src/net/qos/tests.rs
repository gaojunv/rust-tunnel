use super::*;
use crate::screen::QualityPreset;

fn fb(rtt_ms: u32, decode_ms: u32, backlog: u32) -> Feedback {
    Feedback {
        rtt_ms,
        recv_kbps: 0,
        decode_ms,
        backlog,
        fps: 0,
    }
}

fn balanced() -> RateController {
    RateController::new(QualityPreset::Balanced.options())
}

/// 先喂一个低 RTT 样本建立基线。**必须**先建基线：否则首个高 RTT 样本会把基线设成它自己，
/// 相对判据会认为「一直就这么慢」，不判拥塞。
fn prime(c: &mut RateController) {
    c.on_feedback(fb(50, 10, 0), 0, None);
}

/// 反复喂同一类反馈直到出现 `want` 动作（最多 10 tick），返回用掉的 tick 数。
///
/// RTT 判据现在要**平滑值**越过阈值且连续 `rtt_congestion_ticks` 个 tick，所以单条高 RTT
/// 样本不再立刻降级——测试必须按真实节拍连喂几条。
fn feed_until(c: &mut RateController, f: Feedback, want: QosAction) -> u32 {
    for tick in 1..=10 {
        if c.on_feedback(f, 0, None).action == want {
            return tick;
        }
    }
    panic!("连续 10 个 tick 内未出现 {want:?}");
}

#[test]
fn starts_at_ceiling() {
    let c = balanced();
    assert_eq!(
        c.current(),
        EncodeRates {
            bitrate_kbps: 6000,
            fps: 30,
            scale: 1.0
        }
    );
    assert_eq!(c.ceiling().target_bitrate_kbps, 6000);
    assert_eq!(c.baseline_rtt_ms(), None, "首个反馈前没有基线");
}

#[test]
fn congestion_decreases_bitrate_by_20_percent() {
    let mut c = balanced();
    prime(&mut c); // 基线 50，阈值 = max(50+80, 100) = 130
                   // 单条 300ms 样本只攒 1 个 streak（Hold）；连续第 2 条才判拥塞。
    let d = c.on_feedback(fb(300, 10, 0), 0, None);
    assert_eq!(d.action, QosAction::Hold, "单条 RTT 尖峰是噪声，不是拥塞");
    let d = c.on_feedback(fb(300, 10, 0), 0, None);
    assert_eq!(d.action, QosAction::Decrease);
    assert_eq!(d.rates.bitrate_kbps, 4800, "6000 × 0.8 = 4800");
    assert!(!d.force_keyframe, "普通码率步进绝不插 IDR");
    // 持续拥塞：继续降。
    let d = c.on_feedback(fb(300, 10, 0), 0, None);
    assert_eq!(d.rates.bitrate_kbps, 3840, "4800 × 0.8 = 3840");
    assert!(!d.force_keyframe);
    // 帧率/分辨率不受影响（还没到地板）。
    assert_eq!(d.rates.fps, 30);
    assert!((d.rates.scale - 1.0).abs() < f32::EPSILON);
}

/// 回归（2026-12-16）：即时积压反馈（间隔 150 ms）不能按 1 Hz tick 放大成连续降档。
///
/// 场景：4K60 解码偶尔落后（积压 6、decode_ms=25）→ 控制器发即时 QosFeedback。
/// 旧实现每条反馈都推进 streak，0.5 s 内连下 4 次 ×3/4 帧率（60→45→33→24）或
/// 4 次 ×0.8 码率（40M→16M）。这里断言：第一次降档可在 2 条反馈（300 ms）后
/// 提前发生，但 1 s 冷却内的后续即时反馈一律 Hold。
#[test]
fn urgent_feedbacks_do_not_multiply_decisions() {
    let mut c = RateController::new(EncodeOptions {
        target_bitrate_kbps: 40_000,
        scale: 1.0,
        max_fps: 60,
    });
    let t0 = Instant::now();
    // 先建立低 RTT 基线（健康反馈，不触发动作）。
    let d = c.on_feedback_at(fb(5, 10, 0), 0, None, t0);
    assert_eq!(d.action, QosAction::Hold);
    // 解码饱和路径：60 fps × 25 ms = 1.5 ≥ 0.8，且积压 ≥ 4；每 150 ms 一条即时反馈。
    let mut actions = Vec::new();
    let mut last = None;
    for step in 1..=8 {
        let at = t0 + Duration::from_millis(150 * step);
        let d = c.on_feedback_at(
            Feedback {
                rtt_ms: 5,
                recv_kbps: 9_000,
                decode_ms: 25,
                backlog: 6,
                fps: 60,
            },
            0,
            Some(40_000),
            at,
        );
        actions.push(d.action);
        last = Some(d);
    }
    let decreases = actions
        .iter()
        .filter(|action| **action == QosAction::Decrease)
        .count();
    assert_eq!(decreases, 1, "1.2 s 内的即时反馈只允许一次降档");
    assert_eq!(actions[0], QosAction::Hold);
    assert_eq!(
        actions[1],
        QosAction::Decrease,
        "第二条即时反馈可提前触发第一次降档"
    );
    let last = last.unwrap_or_else(|| panic!("应有决策"));
    assert_eq!(last.rates.fps, 45, "只降一档（60 × 3/4），不是 60→45→33→24");
    assert_eq!(last.rates.bitrate_kbps, 40_000, "解码瓶颈路径不动码率");
}

/// 会话起步探测：从 12 Mbps 按 ×2 快升（过半后 ×1.5）；一旦 RTT 显示队列开始形成
/// （高于基线 15 ms 以上）就收油成 +5%，不再猛冲到档位上限把限速链路灌满。
#[test]
fn startup_probe_grows_fast_until_queue_forms() {
    let mut c = RateController::new(EncodeOptions {
        target_bitrate_kbps: 40_000,
        scale: 1.0,
        max_fps: 60,
    });
    c.start_capacity_probe(STARTUP_PROBE_KBPS);
    assert_eq!(c.current().bitrate_kbps, 12_000);
    assert!(!c.capacity_known());
    let t0 = Instant::now();
    // 健康（RTT=5、队列空）→ 低于档位一半 ×2 = 24 Mbps。
    let d = c.on_feedback_at(
        Feedback {
            rtt_ms: 5,
            recv_kbps: 12_000,
            decode_ms: 10,
            backlog: 0,
            fps: 60,
        },
        0,
        Some(12_000),
        t0 + Duration::from_secs(1),
    );
    assert_eq!(d.action, QosAction::Increase);
    assert_eq!(d.rates.bitrate_kbps, 24_000);
    // 单条 RTT 瞬时尖峰（基线 5 → 25 ms）不触发「收油」：平滑 RTT 还没越过队列门槛，
    // 仍按探测期规则快升（24 → 36 Mbps）。旧实现看上一条瞬时样本，单个 30–40 ms 的
    // 事件循环抖动就会把探测钉死在 +5%/s（4K60 整屏切换实测目标码率四秒卡在 25 Mbps）。
    let d = c.on_feedback_at(
        Feedback {
            rtt_ms: 25,
            recv_kbps: 12_000,
            decode_ms: 10,
            backlog: 0,
            fps: 60,
        },
        0,
        Some(12_000),
        t0 + Duration::from_secs(2),
    );
    assert_eq!(d.action, QosAction::Increase);
    assert_eq!(d.rates.bitrate_kbps, 36_000);
}

/// 4K 原生 60 Mbps 档的探测路径：12 → 24 → 48 → 60（3 个 tick 到顶，不再 5 tick）。
#[test]
fn startup_probe_reaches_4k_native_ceiling_in_three_ticks() {
    let mut c = RateController::new(EncodeOptions {
        target_bitrate_kbps: 60_000,
        scale: 1.0,
        max_fps: 60,
    });
    c.start_capacity_probe(STARTUP_PROBE_KBPS);
    assert_eq!(c.current().bitrate_kbps, 12_000);
    let mut now = Instant::now();
    let mut seen = Vec::new();
    for _ in 0..4 {
        now += Duration::from_secs(1);
        let d = c.on_feedback_at(
            Feedback {
                rtt_ms: 5,
                recv_kbps: 50_000,
                decode_ms: 10,
                backlog: 0,
                fps: 60,
            },
            0,
            Some(50_000),
            now,
        );
        seen.push(d.rates.bitrate_kbps);
    }
    assert_eq!(seen, vec![24_000, 48_000, 60_000, 60_000]);
}

/// 回归（2026-12-16 限速链路）：严重拥塞把码率降到实测容量后，后续反馈虽然 RTT 还高
/// （旧队列仍在排空），但实际发送已经低于交付容量时**不得继续砍码率**。
///
/// 20 Mbps 限速链路实测：40M→18M 之后每秒继续对半砍到 1.4 Mbps，画面糊且要十几秒才
/// 恢复。这里断言：`sent < recv` 期间一直 Hold；队列排空后健康回升。
#[test]
fn severe_drop_does_not_keep_halving_while_link_is_draining() {
    let mut c = RateController::new(EncodeOptions {
        target_bitrate_kbps: 40_000,
        scale: 1.0,
        max_fps: 60,
    });
    let t0 = Instant::now();
    let d = c.on_feedback_at(fb(3, 10, 0), 0, None, t0);
    assert_eq!(d.action, QosAction::Hold);
    // 第 1 秒：发 23M、收 20M、RTT 1 s → 严重拥塞，降到 20M × 0.9 = 18M。
    let d = c.on_feedback_at(
        Feedback {
            rtt_ms: 1000,
            recv_kbps: 20_000,
            decode_ms: 12,
            backlog: 0,
            fps: 53,
        },
        0,
        Some(23_000),
        t0 + Duration::from_secs(1),
    );
    assert_eq!(d.action, QosAction::Decrease);
    // 队列 ~997 ms → 排空加速到实测容量 18M × (1 - 0.6×997/1600) ≈ 11.27M。
    let drained = d.rates.bitrate_kbps;
    assert!(drained < 18_000 && drained > 9_000, "实际 {drained}");
    // 第 2–5 秒：旧队列在排空（RTT 仍高），发 12M 足够低于 19.7M 的排空门槛 → Hold，不再对半砍。
    for step in 2_u32..=5 {
        let d = c.on_feedback_at(
            Feedback {
                rtt_ms: 900 - step * 100,
                recv_kbps: 19_700,
                decode_ms: 12,
                backlog: 0,
                fps: 53,
            },
            0,
            Some(12_000),
            t0 + Duration::from_secs(u64::from(step)),
        );
        assert_eq!(d.action, QosAction::Hold, "step {step} 排空中不应再降");
        assert_eq!(d.rates.bitrate_kbps, drained, "step {step} 码率应保持");
    }
    // 队列排空、RTT 回到基线：非对称 EWMA 一 tick 内衰减回健康区（至多等 1 个余温 tick）。
    let mut increased = false;
    for step in 6_u32..=7 {
        let d = c.on_feedback_at(
            Feedback {
                rtt_ms: 3,
                recv_kbps: 18_000,
                decode_ms: 12,
                backlog: 0,
                fps: 53,
            },
            0,
            Some(17_500),
            t0 + Duration::from_secs(u64::from(step)),
        );
        if d.action == QosAction::Increase {
            assert!(d.rates.bitrate_kbps > drained);
            increased = true;
            break;
        }
    }
    assert!(increased, "队列排空后应恢复回升");
}

/// **接近实测容量后只慢探（+3%）**：避免在瓶颈附近还按 +10%/秒 爬升导致周期性过冲、
/// 队列堆到几百毫秒再挨一刀的锯齿。
#[test]
fn near_measured_capacity_grows_gently() {
    let mut c = RateController::new(EncodeOptions {
        target_bitrate_kbps: 40_000,
        scale: 1.0,
        max_fps: 60,
    });
    let t0 = Instant::now();
    let _ = c.on_feedback_at(fb(3, 10, 0), 0, None, t0);
    // 模拟已测得活跃交付峰值 20 Mbps、当前码率 18 Mbps（实测峰值的 90%）。
    c.delivered_peak_kbps = Some(20_000);
    c.delivered_peak_measured = true;
    c.capacity_known = true;
    c.bitrate_kbps = 18_000;
    let d = c.on_feedback_at(
        Feedback {
            rtt_ms: 3,
            recv_kbps: 18_000,
            decode_ms: 12,
            backlog: 0,
            fps: 53,
        },
        0,
        Some(17_500),
        t0 + Duration::from_secs(1),
    );
    assert_eq!(d.action, QosAction::Increase);
    assert_eq!(d.rates.bitrate_kbps, 18_900, "18M × 1.05，而不是 ×1.10");
    // 明显低于实测峰值（18M 相对于 30M 峰值 = 60%）时仍按 +10% 正常爬升。
    c.delivered_peak_kbps = Some(30_000);
    c.bitrate_kbps = 18_000;
    let d = c.on_feedback_at(
        Feedback {
            rtt_ms: 3,
            recv_kbps: 18_000,
            decode_ms: 12,
            backlog: 0,
            fps: 53,
        },
        0,
        Some(17_500),
        t0 + Duration::from_secs(2),
    );
    assert_eq!(d.rates.bitrate_kbps, 21_600, "60% 峰值 → ×1.2");
}

/// **严重拥塞（RTT 以秒计）一步降到实测容量**：4K 原生档位起步 60 Mbps、链路只有 12 Mbps
/// 时，正常 ×0.8 阶梯要 5–8 秒才追上，链路里会堆 1–2 秒视频。这里要求一个 tick 内降到位。
#[test]
fn severe_rtt_drops_to_measured_capacity_in_one_tick() {
    let mut c = RateController::new(EncodeOptions {
        target_bitrate_kbps: 60_000,
        scale: 1.0,
        max_fps: 30,
    });
    prime(&mut c);
    let d = c.on_feedback(
        Feedback {
            rtt_ms: 2000,
            recv_kbps: 12_000,
            decode_ms: 10,
            backlog: 0,
            fps: 0,
        },
        2,
        Some(30_000),
    );
    assert_eq!(d.action, QosAction::Decrease);
    // 瞬时 2000 ms ≥ 800 且 ≥ 基线 50 的 3 倍 → 严重；队列 ~1950 ms → 排空加速，
    // 但下限钳在实测容量 10800 的一半 = 5400（避免一刀砍死画质），随后健康反馈 ×1.5 快升。
    assert_eq!(d.rates.bitrate_kbps, 5_400);
    assert_eq!(d.rates.fps, 30, "严重拥塞只动码率");
    assert!((d.rates.scale - 1.0).abs() < f32::EPSILON, "不降分辨率");
    assert!(!d.force_keyframe, "普通码率步进绝不插 IDR");
}

/// **出码率明显高于收码率 + 写队列满** 是比 RTT 更早的严重拥塞信号：不必等排队传到心跳。
#[test]
fn severe_queue_overrun_drops_before_rtt_rises() {
    let mut c = balanced();
    prime(&mut c); // 基线 50，当前 6000
    let d = c.on_feedback(
        Feedback {
            rtt_ms: 50, // RTT 还正常
            recv_kbps: 10_000,
            decode_ms: 10,
            backlog: 0,
            fps: 0,
        },
        2, // 写队列满
        Some(14_000),
    );
    assert_eq!(d.action, QosAction::Decrease);
    // min(6000/2, 10000×0.9) = 3000。
    assert_eq!(d.rates.bitrate_kbps, 3000);
    assert_eq!(d.rates.fps, 30);
    assert!(!d.force_keyframe);
}

/// 会话首条反馈的发送/接收窗口起点不同、不可比：出/收比高也不得判严重拥塞
/// （4K60 启动首条反馈 sent=7085 / recv=4054 曾把 18 Mbps 一步砍到 3.6 Mbps）。
#[test]
fn first_feedback_window_mismatch_is_not_severe_overrun() {
    let t0 = Instant::now();
    let mut c = balanced();
    let d = c.on_feedback_at(
        Feedback {
            rtt_ms: 50,
            recv_kbps: 4054,
            decode_ms: 10,
            backlog: 0,
            fps: 0,
        },
        2,
        Some(7085),
        t0,
    );
    assert_eq!(d.action, QosAction::Hold, "首条反馈不得按出/收比判严重拥塞");
    assert_eq!(d.rates.bitrate_kbps, 6000, "目标码率不得被误降");

    // 建立收纳窗口后，同样的出/收比 + 写队列满 → 严重拥塞照常触发。
    let mut c2 = balanced();
    let t1 = Instant::now();
    let first = c2.on_feedback_at(
        Feedback {
            rtt_ms: 50,
            recv_kbps: 5000,
            decode_ms: 10,
            backlog: 0,
            fps: 0,
        },
        0,
        Some(5000),
        t1,
    );
    assert_eq!(first.action, QosAction::Hold);
    let later = c2.on_feedback_at(
        Feedback {
            rtt_ms: 50,
            recv_kbps: 4054,
            decode_ms: 10,
            backlog: 0,
            fps: 0,
        },
        2,
        Some(7085),
        t1 + Duration::from_secs(1),
    );
    assert_eq!(later.action, QosAction::Decrease);
    assert_eq!(later.rates.bitrate_kbps, 3000);

    // 没有写队列证据（local_backlog=0）的「出码 ≥1.3×收码」：单次可比窗口不算严重
    // 拥塞（启动窗口错位），连续第二个可比窗口才判。
    let mut c3 = balanced();
    let t2 = Instant::now();
    let first3 = c3.on_feedback_at(
        Feedback {
            rtt_ms: 50,
            recv_kbps: 5000,
            decode_ms: 10,
            backlog: 0,
            fps: 0,
        },
        0,
        Some(5000),
        t2,
    );
    assert_eq!(first3.action, QosAction::Hold);
    let single = c3.on_feedback_at(
        Feedback {
            rtt_ms: 50,
            recv_kbps: 4223,
            decode_ms: 6,
            backlog: 0,
            fps: 0,
        },
        0,
        Some(9818),
        t2 + Duration::from_secs(1),
    );
    assert_eq!(single.action, QosAction::Hold, "单次无积压超发不判严重拥塞");
    let sustained = c3.on_feedback_at(
        Feedback {
            rtt_ms: 50,
            recv_kbps: 4200,
            decode_ms: 6,
            backlog: 0,
            fps: 0,
        },
        0,
        Some(9800),
        t2 + Duration::from_secs(2),
    );
    assert_eq!(
        sustained.action,
        QosAction::Decrease,
        "连续两拍超发必须降档"
    );
}

/// 写队列没满、或出/收码率接近时**不得**走严重路径（否则流水线正常深度会被误判）。
#[test]
fn severe_path_needs_full_local_queue_or_second_scale_rtt() {
    let mut c = balanced();
    prime(&mut c);
    // 出/收码率比 1.25（低于 1.3 的严重门槛），但写队列只有 1 帧（未满）：
    // 不严重，按正常判据走（Hold）。
    let d = c.on_feedback(
        Feedback {
            rtt_ms: 50,
            recv_kbps: 10_000,
            decode_ms: 10,
            backlog: 0,
            fps: 0,
        },
        1,
        Some(12_500),
    );
    assert_eq!(d.action, QosAction::Hold);
    assert_eq!(d.rates.bitrate_kbps, 6000);
    // 单条 300 ms 样本未到 800 → 不严重；正常判据也要连续 tick。
    let d = c.on_feedback(fb(300, 10, 0), 0, None);
    assert_eq!(d.action, QosAction::Hold);
}

/// **安静 → 活跃的一段窗口按上次实测交付速率封顶**：补丁模式/静止桌面期间 AIMD 停在上限，
/// 一切窗口就按上限编出整屏帧，链路若只有 10 Mbps 就会被堵几百毫秒；而且切换后的头十几帧
/// 都在按整帧预算出码，只封顶一帧挡不住突发。封顶在 [`ACTIVE_BURST_WINDOW`] 内对生效码率
/// （含关键帧码率）持续生效，不续期、不动 AIMD 状态，到期自动恢复。
#[test]
fn activity_burst_is_capped_by_last_delivered_rate() {
    let mut c = RateController::new(EncodeOptions {
        target_bitrate_kbps: 24_000,
        scale: 1.0,
        max_fps: 30,
    });
    // 上一次活跃期间链路实际交付 10 Mbps（发多少收多少，健康）。
    c.on_feedback(
        Feedback {
            rtt_ms: 50,
            recv_kbps: 10_000,
            decode_ms: 10,
            backlog: 0,
            fps: 0,
        },
        0,
        Some(10_000),
    );
    assert_eq!(c.current().bitrate_kbps, 24_000, "健康时保持在上限");
    // 补丁模式里 `observe_activity` 不跑、活跃档会停在 Active；这里**不依赖跳变**：
    // 距上一张整屏帧超过 `ACTIVE_RESUME_QUIET` 就按上次交付峰值封顶。
    c.promote_activity(1000);
    assert_eq!(
        c.current().bitrate_kbps,
        18_000,
        "10 Mbps × 1.5 = 15 Mbps，但不得低于 24 Mbps 上限的 3/4（18 Mbps）"
    );
    assert_eq!(c.burst_cap_kbps(), Some(18_000));
    // 封顶窗口内后续帧不恢复上限（突发有十几帧），且不续期。
    for _ in 0..8 {
        c.promote_activity(1000);
        assert_eq!(c.current().bitrate_kbps, 18_000, "窗口内持续封顶");
        assert_eq!(
            c.keyframe_bitrate_kbps(),
            18_000,
            "关键帧是最大的一笔突发，同样封顶"
        );
    }
    // 窗口过期：回到 AIMD 值（封顶从未改动 AIMD 状态）。
    c.expire_burst_cap();
    assert_eq!(c.burst_cap_kbps(), None);
    assert_eq!(c.current().bitrate_kbps, 24_000);
    assert_eq!(c.keyframe_bitrate_kbps(), 24_000);
    // 安静一段时间后再次操作：重新封顶。
    c.set_last_active_ago(ACTIVE_RESUME_QUIET * 2);
    c.promote_activity(1000);
    assert_eq!(c.current().bitrate_kbps, 18_000);

    // 会话刚开始（还没有任何交付样本）：初始峰值 8 Mbps → 原始封顶 10 Mbps（1.25×），
    // 但受 3/4 档位下限保护，实际按 18 Mbps 封顶（见 promote_activity 注释）。
    let mut fresh = RateController::new(EncodeOptions {
        target_bitrate_kbps: 24_000,
        scale: 1.0,
        max_fps: 30,
    });
    fresh.observe_activity(0);
    fresh.observe_activity(0);
    fresh.promote_activity(1000);
    assert_eq!(fresh.current().bitrate_kbps, 18_000);
}

/// 发送侧链路预算 = 实测交付峰值 × 1.25，钳在 [4, 150] Mbps；无样本时用保守初始峰值
/// （8 Mbps → 10 Mbps）。它只读峰值、不改 AIMD 状态。
#[test]
fn link_budget_follows_measured_peak_with_bounds() {
    let mut c = RateController::new(EncodeOptions {
        target_bitrate_kbps: 40_000,
        scale: 1.0,
        max_fps: 60,
    });
    assert_eq!(c.link_budget_kbps(), 10_000, "无样本：8 Mbps × 1.25");
    // 活跃交付 16 Mbps（健康）→ 峰值 16 Mbps → 预算 20 Mbps。
    c.on_feedback(
        Feedback {
            rtt_ms: 8,
            recv_kbps: 16_000,
            decode_ms: 8,
            backlog: 0,
            fps: 60,
        },
        0,
        Some(16_000),
    );
    assert_eq!(c.link_budget_kbps(), 20_000);
    // 60 Mbps 档满速交付：峰值 60 Mbps → 预算 75 Mbps（旧上限 40 Mbps 会低于目标码率）。
    c.on_feedback(
        Feedback {
            rtt_ms: 8,
            recv_kbps: 60_000,
            decode_ms: 8,
            backlog: 0,
            fps: 60,
        },
        0,
        Some(60_000),
    );
    assert_eq!(c.link_budget_kbps(), 75_000);
    // 极高交付峰值被 150 Mbps 封顶（预算不是码率上限，只是发送节奏）。
    c.on_feedback(
        Feedback {
            rtt_ms: 8,
            recv_kbps: 140_000,
            decode_ms: 8,
            backlog: 0,
            fps: 60,
        },
        0,
        Some(140_000),
    );
    assert_eq!(c.link_budget_kbps(), LINK_BUDGET_MAX_KBPS);
}

#[test]
fn healthy_increases_bitrate_by_10_percent_capped_at_ceiling() {
    let mut c = balanced();
    prime(&mut c);
    // 先降到 3840（两次乘性下降）。
    feed_until(&mut c, fb(300, 10, 0), QosAction::Decrease);
    feed_until(&mut c, fb(300, 10, 0), QosAction::Decrease);
    assert_eq!(c.current().bitrate_kbps, 3840);
    // RTT 回到基线：平滑值要 1–2 个 tick 才衰减回阈值以下（余温最多再降一档），
    // 随后转入回升。
    let ticks = feed_until(&mut c, fb(50, 10, 0), QosAction::Increase);
    assert!(
        ticks <= 3,
        "RTT 回落后应在 3 个 tick 内转为回升，实际 {ticks}"
    );
    assert!(
        c.current().bitrate_kbps >= 3000,
        "余温最多再降一档，实际 {}",
        c.current().bitrate_kbps
    );
    // 一直升，绝不超过上限。
    for _ in 0..50 {
        let d = c.on_feedback(fb(50, 10, 0), 0, None);
        assert!(
            d.rates.bitrate_kbps <= 6000,
            "码率不得越过档位上限：{}",
            d.rates.bitrate_kbps
        );
    }
    assert_eq!(c.current().bitrate_kbps, 6000, "最终应回到上限");
}

#[test]
fn neutral_band_holds() {
    let mut c = balanced();
    prime(&mut c);
    // 基线 50：rtt 在 (50+30, 50+120] 之间、无积压——既不降也不升。
    let d = c.on_feedback(fb(120, 10, 0), 0, None);
    assert_eq!(d.action, QosAction::Hold);
    assert_eq!(d.rates.bitrate_kbps, 6000);
}

/// **正常流水线的队列深度不是拥塞**：60 fps 下解码器偶尔落后半帧，采样到 `backlog > 0`
/// 的概率接近一半。旧判据用 `> 0`，等于随机每秒降一次码率——这是「会话一开就一路降、
/// 带宽低到画面不可用」的根因。
#[test]
fn shallow_pipeline_queue_is_not_congestion() {
    let mut c = balanced();
    prime(&mut c);
    // 1–3 帧在途（低于 backlog_frames=4）持续 20 个 tick：既不降也不该判健康到升。
    for _ in 0..20 {
        let d = c.on_feedback(fb(50, 10, 3), 0, None);
        assert_ne!(d.action, QosAction::Decrease, "3 帧在途是流水线，不是积压");
        assert_eq!(d.rates.bitrate_kbps, 6000, "码率不该被这种噪声压低");
    }
    // 写队列 1/4 满同样不算。
    for _ in 0..20 {
        let d = c.on_feedback(fb(50, 10, 0), 1, None);
        assert_ne!(d.action, QosAction::Decrease, "写队列只排了 1 帧不算积压");
    }
}

#[test]
fn single_backlog_tick_is_not_congestion() {
    let mut c = balanced();
    // 单次深积压（rtt 正常）：不算拥塞（需连续 2 个 tick）。
    let d = c.on_feedback(fb(50, 10, 6), 0, None);
    assert_eq!(d.action, QosAction::Hold, "单次积压抖动不该触发降码率");
    // 第二次连续积压 → 判拥塞。
    let d = c.on_feedback(fb(50, 10, 6), 0, None);
    assert_eq!(d.action, QosAction::Decrease);
    assert_eq!(d.rates.bitrate_kbps, 4800);
}

#[test]
fn local_backlog_counts_toward_congestion() {
    let mut c = balanced();
    // 反馈里的积压为 0，但本地出站队列有积压，连续两 tick → 拥塞。
    c.on_feedback(fb(50, 10, 0), 3, None);
    let d = c.on_feedback(fb(50, 10, 0), 3, None);
    assert_eq!(d.action, QosAction::Decrease);
}

#[test]
fn decreases_then_floors_bitrate_then_fps() {
    let mut c = balanced();
    prime(&mut c);
    // 持续拥塞：先把码率压到地板。
    let mut guard = 0;
    while c.current().bitrate_kbps > 200 && guard < 100 {
        c.on_feedback(fb(300, 10, 0), 0, None);
        guard += 1;
    }
    assert_eq!(c.current().bitrate_kbps, 200, "码率应压到地板");
    assert_eq!(c.current().fps, 30, "码率未到底前不应动帧率");

    // 继续拥塞：帧率逐 tick 下降，地板是 15（不是 5）。
    for _ in 0..40 {
        c.on_feedback(fb(300, 10, 0), 0, None);
    }
    assert_eq!(c.current().fps, 15, "帧率地板应为 15");
    assert!(
        (c.current().scale - 1.0).abs() < f32::EPSILON,
        "解码不慢时不降分辨率"
    );
}

#[test]
fn fps_floor_is_fifteen_not_five() {
    let mut c = balanced();
    prime(&mut c);
    // 远超降到地板所需的 tick 数。
    for _ in 0..200 {
        c.on_feedback(fb(300, 10, 0), 0, None);
    }
    assert_eq!(c.params.min_fps, 15);
    assert_eq!(c.current().fps, 15, "帧率不得跌破 15");
}

#[test]
fn stable_high_rtt_is_not_congestion_and_recovers() {
    let mut c = balanced();
    // 基线 200ms：跨地域中继的常态，本身不该被判拥塞。
    let d = c.on_feedback(fb(200, 10, 0), 0, None);
    assert_eq!(d.action, QosAction::Hold);
    // 稳定在 205ms、队列空：绝不降级（在封顶时动作为 Hold）。
    for _ in 0..20 {
        let d = c.on_feedback(fb(205, 10, 0), 0, None);
        assert_ne!(d.action, QosAction::Decrease, "稳定在基线附近不应降级");
        assert_eq!(d.rates.bitrate_kbps, 6000, "码率不该被压低");
    }

    // 真正拥塞后（相对基线持续抬升）能恢复：先降一档，再让 RTT 回到基线附近。
    feed_until(&mut c, fb(500, 10, 0), QosAction::Decrease);
    let low = c.current().bitrate_kbps;
    assert!(low < 6000);
    // 平滑值需要 1–2 个 tick 才衰减回阈值以下：余温最多再降一档，之后必须转为回升。
    let mut decreases = 0;
    for _ in 0..6 {
        if c.on_feedback(fb(205, 10, 0), 0, None).action == QosAction::Decrease {
            decreases += 1;
        }
    }
    assert!(
        decreases <= 1,
        "RTT 回落后余温最多再降一档，实际 {decreases}"
    );
    assert!(c.current().bitrate_kbps > low, "应能回升");
}

#[test]
fn rtt_spike_above_baseline_is_congestion() {
    let mut c = balanced();
    prime(&mut c); // 基线 50ms
                   // 基线 50 + 容限 120 = 170，400ms 已显著抬升（但要平滑 + 连续 tick 才动作）。
    let ticks = feed_until(&mut c, fb(400, 10, 0), QosAction::Decrease);
    assert!(
        ticks <= 4,
        "持续 400ms 应在 3–4 个 tick 内判拥塞，实际 {ticks}"
    );
    assert_eq!(c.current().bitrate_kbps, 4800);

    // 高基线同理：200ms 基线 + 120 容限 = 320，400ms 仍判拥塞。
    let mut c = balanced();
    c.on_feedback(fb(200, 10, 0), 0, None);
    let ticks = feed_until(&mut c, fb(400, 10, 0), QosAction::Decrease);
    assert!(ticks <= 5, "高基线下持续 400ms 也应判拥塞，实际 {ticks}");
    assert_eq!(c.current().bitrate_kbps, 4800);
}

#[test]
fn zero_rtt_samples_do_not_poison_the_baseline() {
    let mut c = balanced();
    // 控制器在首个心跳 ack 前会发 rtt_ms=0（「尚无样本」哨兵）：既不算拥塞也不算健康，
    // 更不能把基线学成 0。
    for _ in 0..10 {
        let d = c.on_feedback(fb(0, 0, 0), 0, None);
        assert_eq!(d.action, QosAction::Hold, "无样本时不该升也不该降");
    }
    assert_eq!(c.baseline_rtt_ms(), None, "0 不参与基线学习");

    // 首个真实样本建立 200ms 基线；随后稳定 205ms 不再被误判拥塞。
    c.on_feedback(fb(200, 10, 0), 0, None);
    assert_eq!(c.baseline_rtt_ms(), Some(200));
    for _ in 0..10 {
        let d = c.on_feedback(fb(205, 10, 0), 0, None);
        assert_ne!(d.action, QosAction::Decrease, "稳定中继链路不应降级");
    }
}

#[test]
fn baseline_tracks_session_minimum_rtt() {
    let mut c = balanced();
    assert_eq!(c.baseline_rtt_ms(), None);
    c.on_feedback(fb(180, 10, 0), 0, None);
    assert_eq!(c.baseline_rtt_ms(), Some(180));
    c.on_feedback(fb(140, 10, 0), 0, None);
    assert_eq!(c.baseline_rtt_ms(), Some(140), "更低样本更新基线");
    c.on_feedback(fb(220, 10, 0), 0, None);
    assert_eq!(c.baseline_rtt_ms(), Some(140), "基线只降不升");
    // 0 是「尚无样本」哨兵，不参与基线。
    c.on_feedback(fb(0, 10, 0), 0, None);
    assert_eq!(c.baseline_rtt_ms(), Some(140));
}

#[test]
fn resolution_drops_only_when_decode_is_the_bottleneck() {
    // 解码不慢（10ms）：即使码率/帧率都到地板也不降分辨率。
    let mut c = balanced();
    prime(&mut c);
    for _ in 0..80 {
        let d = c.on_feedback(fb(300, 10, 0), 0, None);
        assert!(!d.force_keyframe, "解码不慢时不应降分辨率");
    }
    assert!((c.current().scale - 1.0).abs() < f32::EPSILON);

    // 解码慢（40ms，落进 4K 实测 37–58ms 区间）：码率/帧率到底后降分辨率。
    let mut c = balanced();
    prime(&mut c);
    let mut saw_scale_drop = false;
    for _ in 0..80 {
        let d = c.on_feedback(fb(300, 40, 0), 0, None);
        if d.force_keyframe {
            saw_scale_drop = true;
            break;
        }
    }
    assert!(saw_scale_drop, "解码成为瓶颈时应降分辨率并强制关键帧");
    assert!(c.current().scale < 1.0, "分辨率应下降");
}

#[test]
fn recovery_restores_fps_only_after_bitrate_reaches_ceiling() {
    let mut c = balanced();
    prime(&mut c);
    // 压到地板 + 帧率下限。
    for _ in 0..80 {
        c.on_feedback(fb(300, 10, 0), 0, None);
    }
    assert_eq!(c.current().bitrate_kbps, 200);
    assert_eq!(c.current().fps, 15);

    // 健康：码率逐 tick 回升；**在码率回到上限之前，帧率不得恢复**（否则会来回抖）。
    let mut ticks = 0;
    while c.current().bitrate_kbps < 6000 {
        let d = c.on_feedback(fb(50, 10, 0), 0, None);
        assert_eq!(d.rates.fps, 15, "码率回到上限前不应恢复帧率");
        ticks += 1;
        assert!(ticks < 200, "码率回升不应无限进行");
    }
    // 码率到顶后，帧率开始回升——与 ×3/4 下降对称的乘性上行（15 → 18）。
    let d = c.on_feedback(fb(50, 10, 0), 0, None);
    assert_eq!(d.rates.fps, 18, "码率到顶后应乘性恢复帧率");
    assert_eq!(d.action, QosAction::Increase);
}

/// 解码占用率用**实测吞吐**（`Feedback::fps`）算，不是设定档上限。
///
/// 现场：4K120 档，平板 20 ms/帧、实际只发出 ~43 fps。按设定档 120 算占用率 = 2.4，
/// 立刻判饱和并把帧率乘性打到 37；按实测 43 算 = 0.86（≥0.8 但 <1.0，且无积压）不饱和，
/// 不会被自己的上限误杀。
#[test]
fn decode_util_uses_measured_fps_not_frame_rate_ceiling() {
    let mut c = RateController::new(QualityPreset::Hd.options());
    c.set_frame_rate_ceiling(120);
    prime(&mut c);
    // 实测 43 fps × 20 ms = 0.86 → 不饱和（单帧还能解、无积压）。
    let conservative = Feedback {
        rtt_ms: 50,
        recv_kbps: 1000,
        decode_ms: 20,
        backlog: 0,
        fps: 43,
    };
    for tick in 0..4 {
        let d = c.on_feedback(conservative, 0, None);
        assert_ne!(
            d.action,
            QosAction::Decrease,
            "第 {tick} tick：实测 43 fps 时 20 ms/帧不该判解码饱和"
        );
        assert_eq!(d.rates.fps, 120, "设定档上限不应被动过");
    }

    // 同一 decode_ms，实测吞吐升到 60 fps（20×60/1000 = 1.2 ≥ 1.0）→ 才是真饱和。
    let saturated = Feedback {
        fps: 60,
        ..conservative
    };
    let d = c.on_feedback(saturated, 0, None);
    assert_eq!(d.action, QosAction::Hold, "首个饱和 tick 属于迟滞期");
    let d = c.on_feedback(saturated, 0, None);
    assert_eq!(d.action, QosAction::Decrease);
    assert_eq!(d.rates.fps, 90, "120 档饱和后乘性 ×3/4");
}

/// 没有实测样本（`fps == 0`）时回退到生效设定值，保持旧行为。
#[test]
fn decode_util_falls_back_to_effective_fps_without_sample() {
    let mut c = RateController::new(QualityPreset::Hd.options()); // 60 fps
    prime(&mut c);
    let d = c.on_feedback(
        Feedback {
            rtt_ms: 50,
            recv_kbps: 1000,
            decode_ms: 20,
            backlog: 1,
            fps: 0,
        },
        0,
        None,
    );
    assert_eq!(d.action, QosAction::Hold, "迟滞期");
    let d = c.on_feedback(
        Feedback {
            rtt_ms: 50,
            recv_kbps: 1000,
            decode_ms: 20,
            backlog: 1,
            fps: 0,
        },
        0,
        None,
    );
    assert_eq!(d.action, QosAction::Decrease);
    assert_eq!(d.rates.fps, 45, "无样本回退到生效 60 fps：×3/4 → 45");
}

#[test]
fn bounds_are_never_violated() {
    let mut c =
        RateController::with_params(QualityPreset::Smooth.options(), QosParams::default());
    let seq = [
        fb(300, 60, 5),
        fb(10, 0, 0),
        fb(200, 40, 1),
        fb(5, 0, 0),
        fb(150, 0, 0),
    ];
    for _ in 0..200 {
        for f in seq {
            let d = c.on_feedback(f, 0, None);
            assert!(d.rates.bitrate_kbps >= 200 && d.rates.bitrate_kbps <= 2000);
            assert!(d.rates.fps >= 15 && d.rates.fps <= 20);
            assert!(
                d.rates.scale >= 0.25 - f32::EPSILON && d.rates.scale <= 0.5 + f32::EPSILON
            );
        }
    }
}

#[test]
fn set_ceiling_resets_to_new_ceiling() {
    let mut c = balanced();
    prime(&mut c);
    feed_until(&mut c, fb(300, 10, 0), QosAction::Decrease);
    assert!(c.current().bitrate_kbps < 6000);
    c.set_ceiling(QualityPreset::Hd.options());
    assert_eq!(
        c.current(),
        EncodeRates {
            bitrate_kbps: 10_000,
            fps: 60,
            scale: 1.0
        },
        "换档位应把生效值重置到新上限"
    );
}

#[test]
fn frame_rate_ceiling_selects_60_then_30() {
    let mut c = balanced(); // 档位上限 30
    prime(&mut c);
    // 先让闭环降一点码率，验证 `set_frame_rate_ceiling` 不动它。
    let d = c.on_feedback(fb(300, 10, 0), 0, None);
    assert_eq!(d.action, QosAction::Hold, "平滑后单条尖峰不动作");
    feed_until(&mut c, fb(300, 10, 0), QosAction::Decrease);
    let bitrate = c.current().bitrate_kbps;
    let scale = c.current().scale;

    c.set_frame_rate_ceiling(60);
    assert_eq!(c.ceiling().max_fps, 60, "上限应升到 60");
    assert_eq!(c.current().fps, 60, "生效帧率同步到新上限");
    assert_eq!(c.current().bitrate_kbps, bitrate, "码率不受帧率选择影响");
    assert!(
        (c.current().scale - scale).abs() < f32::EPSILON,
        "缩放不受影响"
    );

    // 选回 30：上限与生效值都降回去（仍是用户显式选择，不留 60 的闭环历史）。
    c.set_frame_rate_ceiling(30);
    assert_eq!(c.ceiling().max_fps, 30);
    assert_eq!(c.current().fps, 30);
    assert_eq!(c.current().bitrate_kbps, bitrate, "码率仍不受影响");
}

#[test]
fn frame_rate_ceiling_is_clamped_to_min_fps() {
    let mut c = balanced();
    c.set_frame_rate_ceiling(5);
    assert_eq!(c.params.min_fps, 15);
    assert_eq!(c.ceiling().max_fps, 15, "低于 min_fps 的选择应被钳到 15");
    assert_eq!(c.current().fps, 15);

    c.set_frame_rate_ceiling(255);
    assert_eq!(c.ceiling().max_fps, 120, "上限封顶 120");
    assert_eq!(c.current().fps, 120);
}

#[test]
fn frame_rate_ceiling_survives_after_ceiling_reset() {
    // 模拟 controlled.rs 的 SetQuality 处理顺序：换档位后重新应用用户选的帧率。
    let mut c = balanced();
    c.set_frame_rate_ceiling(60);
    c.set_ceiling(QualityPreset::Smooth.options()); // 档位默认 20
    assert_eq!(c.current().fps, 20, "换档位本身会回到档位默认");
    c.set_frame_rate_ceiling(60);
    assert_eq!(c.current().fps, 60, "重新应用后用户选择仍生效");
    assert_eq!(c.ceiling().target_bitrate_kbps, 2000, "码率仍是档位默认");
}

#[test]
fn congestion_beats_health_when_both_signals_present() {
    // rtt 极低但队列有深积压：拥塞判定优先（不能一边积压一边升码率）。
    let mut c = balanced();
    c.on_feedback(fb(50, 10, 6), 0, None);
    let d = c.on_feedback(fb(50, 10, 6), 0, None);
    assert_eq!(d.action, QosAction::Decrease);
}

/// 内容上限的「收紧」要连续 `cap_hold_ticks` 次：先配一个可预期的迟滞值。
///
/// 生产默认**关闭**内容上限（画质优先）；本组测试专门验证这套机制，故显式打开。
fn activity_controller() -> RateController {
    RateController::with_params(
        QualityPreset::Balanced.options(),
        QosParams {
            content_caps_enabled: true,
            ..QosParams::default()
        },
    )
}

#[test]
fn ui_activity_caps_effective_bitrate_and_fps() {
    let mut c = activity_controller();
    prime(&mut c);
    // 初始等级是 Active（无上限）；UI 面积是**降档**，需要连续 2 次（默认迟滞）。
    c.observe_activity(10);
    assert_eq!(c.current().bitrate_kbps, 6000, "单次安静观测不该收紧上限");
    c.observe_activity(0);
    assert_eq!(
        c.current().bitrate_kbps,
        1200,
        "UI 面积应压到 ui_bitrate_cap_kbps"
    );
    // 帧率**不再**随内容档下调：保持档位上限（Balanced = 30），只压码率。
    assert_eq!(c.current().fps, 30, "UI 面积不应压低帧率");
    assert_eq!(c.content_cap_kbps(), Some(1200));
    assert_eq!(
        c.content_cap_fps(),
        Some(60),
        "帧率上限默认 60，等于不额外压制"
    );
}

#[test]
fn active_area_releases_cap_immediately() {
    let mut c = activity_controller();
    prime(&mut c);
    c.observe_activity(0);
    c.observe_activity(0);
    assert_eq!(c.current().bitrate_kbps, 1200, "先进入 UI 档");

    // 面积变大（视频/拖窗）：**立刻**放开，不等迟滞。
    c.observe_activity(1000);
    assert_eq!(
        c.current().bitrate_kbps,
        6000,
        "面积变大应立刻回到 AIMD 水平"
    );
    assert_eq!(c.current().fps, 30);
    assert_eq!(c.content_cap_kbps(), None);
    let d = c.on_feedback(fb(50, 10, 0), 0, None);
    assert!(!d.force_keyframe, "上限变化绝不置关键帧");
}

/// 逐帧升档：一帧跑满面积就立刻放开，不必等下一次 1 Hz 的 `QosFeedback`。
///
/// 锁的是「安静两秒后开始拖窗」的第一秒：那条路径只有逐帧信号可用。
#[test]
fn promote_activity_lifts_ui_cap_immediately() {
    // 生产默认关闭内容上限；本测试专门验证逐帧升档，故显式打开。
    let mut c = RateController::with_params(
        QualityPreset::Hd.options(), // 10000 kbps / 60 fps
        QosParams {
            content_caps_enabled: true,
            ..QosParams::default()
        },
    );
    prime(&mut c);
    lo_activity_twice(&mut c);
    assert_eq!(
        c.current().fps,
        QualityPreset::Hd.options().max_fps,
        "UI 档只压码率，不压帧率"
    );
    assert_eq!(c.current().bitrate_kbps, 1200);

    c.promote_activity(1000);
    let ceiling = QualityPreset::Hd.options();
    assert_eq!(
        c.current().fps,
        ceiling.max_fps,
        "逐帧升档必须立刻回到档位帧率"
    );
    assert_eq!(
        c.current().bitrate_kbps,
        ceiling.target_bitrate_kbps,
        "逐帧升档必须立刻回到 AIMD 码率"
    );
    assert_eq!(c.content_cap_fps(), None, "Active 档不设内容上限");
}

/// `promote_activity` **只升不降**：降档迟滞仍归 1 Hz 的 `observe_activity`。
#[test]
fn promote_activity_never_lowers() {
    let mut c = RateController::new(QualityPreset::Hd.options());
    prime(&mut c);
    lo_activity_twice(&mut c);
    c.promote_activity(1000);
    assert_eq!(c.content_cap_fps(), None);

    // 随后的静止帧不能把刚升上去的档位收回（否则单帧抖动会反复压上限）。
    c.promote_activity(0);
    assert_eq!(c.content_cap_fps(), None, "promote_activity 不得降档");
    assert_eq!(c.current().fps, QualityPreset::Hd.options().max_fps);
}

#[test]
fn shrinking_area_needs_consecutive_quiet_ticks() {
    let mut c = activity_controller();
    prime(&mut c);
    let ticks = c.params.cap_hold_ticks;
    assert!(ticks >= 2, "默认迟滞应至少 2 tick");

    // 视频停下来的第一秒：仍然是满额（避免视频里的静止帧把上限压死）。
    c.observe_activity(0);
    assert_eq!(c.current().bitrate_kbps, 6000);
    // 中途来一帧大变化：连续安静计数被清零。
    c.observe_activity(1000);
    c.observe_activity(0);
    assert_eq!(
        c.current().bitrate_kbps,
        6000,
        "安静计数被大变化打断后要重新数"
    );

    // 还差一次才到迟滞次数：仍不收紧。
    for _ in 1..ticks.saturating_sub(1) {
        c.observe_activity(0);
        assert_eq!(
            c.current().bitrate_kbps,
            6000,
            "未达 cap_hold_ticks 时不得收紧"
        );
    }
    // 第 ticks 次连续安静：收紧。
    c.observe_activity(0);
    assert_eq!(c.current().bitrate_kbps, 1200, "连续安静达到迟滞次数后收紧");
}

#[test]
fn content_cap_never_exceeds_quality_ceiling() {
    // 上限配得比档位上限还大：生效值仍不得越过档位（Smooth：2000 kbps / 20 fps）。
    let params = QosParams {
        ui_bitrate_cap_kbps: 8000,
        ui_fps_cap: 60,
        cap_hold_ticks: 1,
        content_caps_enabled: true,
        ..QosParams::default()
    };
    let mut c = RateController::with_params(QualityPreset::Smooth.options(), params);
    prime(&mut c);
    lo_activity_twice(&mut c);
    assert_eq!(c.current().bitrate_kbps, 2000, "内容上限不得越过档位上限");
    assert_eq!(c.current().fps, 20, "帧率上限不得越过档位上限");
}

/// 用 UI 面积把上限收紧（默认迟滞下调用两次）。
fn lo_activity_twice(c: &mut RateController) {
    c.observe_activity(0);
    c.observe_activity(0);
}

#[test]
fn content_cap_never_requests_keyframe_or_changes_scale() {
    let mut c = activity_controller();
    prime(&mut c);
    lo_activity_twice(&mut c);
    assert_eq!(c.current().bitrate_kbps, 1200);
    assert!(
        (c.current().scale - 1.0).abs() < f32::EPSILON,
        "面积自适应只动码率/帧率，不动分辨率"
    );
    // 后续一次健康反馈：动作可以是 Increase/Hold，但**绝不**因上限变化置关键帧。
    for _ in 0..5 {
        let d = c.on_feedback(fb(50, 10, 0), 0, None);
        assert!(!d.force_keyframe, "内容上限绝不带出 IDR");
        assert!((d.rates.scale - 1.0).abs() < f32::EPSILON);
    }
    // AIMD 状态没被上限改写：放开面积后立刻回到上限。
    c.observe_activity(1000);
    assert_eq!(c.current().bitrate_kbps, 6000);
    assert_eq!(c.current().fps, 30);
}

/// 关键帧码率**不受内容上限钳制**：UI 档 1.2 Mbps 只压 P 帧，关键帧仍按 AIMD 的
/// 档位码率编码。
///
/// 这条锁住的真实回归：1080p 关键帧在 1.2 Mbps 下只有几 KB，整屏文本必然糊；而静止
/// 画面的 P 帧没有残差，糊掉的参考帧不会自行恢复。
#[test]
fn keyframe_bitrate_ignores_content_cap() {
    let mut c = activity_controller(); // Balanced：6000 kbps / 30 fps
    prime(&mut c);
    c.promote_activity(0);
    lo_activity_twice(&mut c);
    assert_eq!(c.current().bitrate_kbps, 1200, "P 帧按内容上限收紧");
    assert_eq!(
        c.keyframe_bitrate_kbps(),
        6000,
        "关键帧必须用 AIMD 码率（不受面积上限钳制）"
    );
}

/// 内容面积上限可以按**编码器类型**开关：默认关（H.264 VBR），VP9 CBR 时打开。
#[test]
fn content_caps_can_be_toggled_by_encoder_type() {
    let mut c = RateController::new(QualityPreset::Balanced.options());
    prime(&mut c);
    lo_activity_twice(&mut c);
    assert!(!c.content_caps_enabled(), "默认画质优先：不设内容上限");
    assert_eq!(c.content_cap_kbps(), None);

    c.set_content_caps_enabled(true);
    assert_eq!(
        c.content_cap_kbps(),
        Some(1200),
        "打开后按当前活跃等级（UI）立刻收紧"
    );
    c.set_content_caps_enabled(false);
    assert_eq!(c.content_cap_kbps(), None, "关闭后立刻放开");
}

/// 内容上限按**编码面积**等比放大：同样的变化比例在 4K 上是 4 倍像素。
///
/// 钉住三条：① 4K（4000‰）下 UI/Mixed 上限都 ×4；② 面积变小/越界时钳回 `[1000, 4000]`；
/// ③ 面积变化**立刻**按当前活跃等级重算（几何变化本来就要重建 + 关键帧）。
#[test]
fn content_caps_scale_with_encode_area() {
    let mut c = activity_controller(); // Balanced：6000 kbps / 30 fps
    prime(&mut c);
    lo_activity_twice(&mut c);
    assert_eq!(c.content_cap_kbps(), Some(1200), "1080p = 基准");

    c.set_content_area_permille(4000); // 4K
    assert_eq!(c.content_cap_kbps(), Some(4800), "4K 的 UI 上限应 ×4");
    assert_eq!(c.content_cap_fps(), Some(60), "帧率上限不随面积放大");

    c.observe_activity(100); // Mixed
    assert_eq!(c.content_cap_kbps(), Some(10_000), "4K 的 Mixed 上限应 ×4");

    // 越界钳制：小于 1080p 不放宽，大于 4K 不再放大。
    c.set_content_area_permille(1);
    assert_eq!(c.content_area_permille(), 1000);
    c.set_content_area_permille(999_999);
    assert_eq!(c.content_area_permille(), 4000);

    // 回到 1080p 后上限也回落。
    c.observe_activity(0);
    c.observe_activity(0);
    c.set_content_area_permille(1000);
    assert_eq!(c.content_cap_kbps(), Some(1200));
}

/// 关键帧码率跟随 AIMD 的拥塞下调，且绝不越过档位上限。
#[test]
fn keyframe_bitrate_follows_congestion_and_ceiling() {
    let mut c = RateController::new(QualityPreset::Hd.options()); // 10000 kbps / 60 fps
    prime(&mut c);
    // 网络拥塞：码率乘性下降。
    for _ in 0..3 {
        c.on_feedback(fb(400, 10, 0), 2, None);
    }
    let aimd = c.current().bitrate_kbps;
    assert!(aimd < 10_000, "拥塞应已下调 AIMD 码率（实际 {aimd}）");
    assert!(
        c.keyframe_bitrate_kbps() <= 10_000,
        "关键帧码率不得越过档位上限"
    );
    assert_eq!(
        c.keyframe_bitrate_kbps(),
        aimd,
        "关键帧码率就是 AIMD 值（不额外抬升，也不被面积上限压低）"
    );
}

// ───────────────── 解码瓶颈 vs 网络拥塞（阶段 4） ─────────────────

#[test]
fn decode_bound_reduces_fps_before_bitrate() {
    let mut c = RateController::new(QualityPreset::Hd.options()); // 10000 kbps / 60 fps
    c.on_feedback(fb(50, 10, 0), 0, None); // 建立 RTT 基线；健康且已在封顶 → Hold
                                           // decode_ms=20 @60fps → 占用率 1.2（单帧已解不及），且 backlog>0 → 判饱和。
    let d = c.on_feedback(fb(50, 20, 1), 0, None);
    assert_eq!(d.action, QosAction::Hold, "第一个饱和 tick 属于迟滞期");
    let d = c.on_feedback(fb(50, 20, 1), 0, None);
    assert_eq!(d.action, QosAction::Decrease);
    // 乘性下降 ×3/4：60 → 45（不是 -1）。饱和是「现在就解不动」，必须比网络路径更快收敛。
    assert_eq!(d.rates.fps, 45, "解码瓶颈应**先降帧率**且乘性下降");
    assert_eq!(d.rates.bitrate_kbps, 10_000, "解码瓶颈不得先砍码率");
    assert!(!d.force_keyframe, "改帧率不是几何变化，不该插 IDR");

    // 连续饱和（60ms/帧，降到 15fps 后仍是 0.9 ≥ 0.8）：
    // 60 → 45 → 33 → 24 → 18 → 15，5 个 tick 落到地板（旧的 -1/tick 要 45 个 tick）。
    let mut ticks = 0;
    while c.current().fps > 15 {
        c.on_feedback(fb(50, 60, 1), 0, None);
        ticks += 1;
        assert!(ticks < 10, "乘性下降应在个位数 tick 内到地板");
    }
    assert_eq!(c.current().fps, 15);
    assert_eq!(c.current().bitrate_kbps, 10_000, "降帧率期间不得砍码率");
}

#[test]
fn decode_bound_eventually_drops_scale_and_requests_keyframe() {
    let mut c = RateController::new(QualityPreset::Hd.options());
    c.on_feedback(fb(50, 10, 0), 0, None);
    // 60ms @ 60fps = 3.6，降到 15fps 后是 0.9（≥ 预算 0.8）；队列**持续深积压**
    // （6 帧 ≥ `backlog_frames`）说明解码器确实追不上，故始终判饱和。
    let mut saw_scale_drop = false;
    for _ in 0..120 {
        let d = c.on_feedback(fb(50, 60, 6), 0, None);
        if d.force_keyframe {
            saw_scale_drop = true;
            break;
        }
    }
    assert!(saw_scale_drop, "帧率降到下限后应降分辨率并强制关键帧");
    assert!(c.current().scale < 1.0, "分辨率应下降");
}

/// **网络拥塞绝不改几何**：分辨率是用户第一眼的观感，改几何要重建编码器 + 强制 IDR，
/// 恢复又排在码率/帧率之后（真机上表现为「1080p 几秒内掉到 342p」）。持续拥塞只该压
/// 码率与帧率。
#[test]
fn network_congestion_never_drops_resolution() {
    let mut c = RateController::new(QualityPreset::Hd.options()); // 10000 kbps / 60 fps
    prime(&mut c);
    for _ in 0..120 {
        let d = c.on_feedback(fb(400, 10, 0), 0, None);
        assert!(!d.force_keyframe, "网络拥塞不得降分辨率/插 IDR");
        assert!(
            (d.rates.scale - 1.0).abs() < f32::EPSILON,
            "网络阶梯不动分辨率"
        );
    }
    assert_eq!(c.current().bitrate_kbps, 200, "码率停在地板");
    assert_eq!(c.current().fps, 15, "阶梯到底后停在帧率下限");
}

/// 掉到地板后必须**快速**回升：纯加性 +10% 从 200 回到 10 Mbps 要 41 个 tick，
/// 用户看到的是「掉下去一分钟才回来」。
#[test]
fn recovers_from_floor_within_a_few_ticks() {
    let mut c = RateController::new(QualityPreset::Hd.options());
    prime(&mut c);
    for _ in 0..120 {
        c.on_feedback(fb(400, 10, 0), 0, None);
    }
    assert_eq!(c.current().bitrate_kbps, 200);
    let mut ticks = 0;
    while c.current().bitrate_kbps < 10_000 {
        c.on_feedback(fb(50, 10, 0), 0, None);
        ticks += 1;
        assert!(ticks < 40, "从地板回到上限不该超过 40 个 tick");
    }
    assert!(
        ticks <= 25,
        "快升阶段应在二十来个 tick 内回到上限，实际 {ticks}"
    );
}

/// 抖动链路（样本在基线上下摆动、长期均值贴基线）不该累积成持续拥塞。
#[test]
fn rtt_jitter_does_not_collapse_bitrate() {
    let mut c = RateController::new(QualityPreset::Hd.options());
    // 基线 100ms；样本在 100/260 之间交替（旧判据单条 260 > 220 就降一档）。
    let seq = [100, 260, 110, 250, 105, 240, 120, 230];
    for _ in 0..20 {
        for rtt in seq {
            let d = c.on_feedback(fb(rtt, 10, 0), 0, None);
            assert!(!d.force_keyframe, "抖动不该降分辨率");
        }
    }
    assert!(
        c.current().bitrate_kbps >= 6000,
        "抖动不该把码率压垮：{}",
        c.current().bitrate_kbps
    );
}

/// 接近容量运行（队列里持续有一两帧在途）时链路仍应判健康、可以回升。
#[test]
fn shallow_queue_still_allows_recovery() {
    let mut c = balanced();
    prime(&mut c);
    feed_until(&mut c, fb(300, 10, 0), QosAction::Decrease);
    let low = c.current().bitrate_kbps;
    // 队列里持续 2 帧在途（流水线常态）、RTT 贴基线 → 应升而不是卡死。
    let d = c.on_feedback(fb(50, 10, 2), 0, None);
    assert_eq!(d.action, QosAction::Increase);
    assert!(d.rates.bitrate_kbps > low);
}

#[test]
fn delivery_ratio_below_threshold_needs_consecutive_ticks() {
    let mut c = balanced();
    prime(&mut c);
    // RTT 健康、无积压，但出 1000 kbps 只收到 500 kbps（0.5 < 0.7）。
    let bad = || Feedback {
        rtt_ms: 50,
        recv_kbps: 500,
        decode_ms: 10,
        backlog: 0,
        fps: 0,
    };
    let d = c.on_feedback(bad(), 0, Some(1000));
    assert_eq!(d.action, QosAction::Hold, "1 tick 投递率差是噪声");
    // 统一定长窗口后投递率是同一段窗口的收发比，2 tick 即可确认（旧实现 3 tick）。
    let d = c.on_feedback(bad(), 0, Some(1000));
    assert_eq!(
        d.action,
        QosAction::Decrease,
        "连续 2 tick 投递率 <0.7 判网络拥塞"
    );
    assert_eq!(d.rates.bitrate_kbps, 4800);
}

#[test]
fn delivery_ratio_ignores_zero_samples() {
    // recv_kbps = 0（控制器尚无接收样本）：即便 sent 很高也不得判丢包。
    let mut c = balanced();
    prime(&mut c);
    feed_until(&mut c, fb(300, 10, 0), QosAction::Decrease); // 制造可回升的空间
    let low = c.current().bitrate_kbps;
    let d = c.on_feedback(
        Feedback {
            rtt_ms: 50,
            recv_kbps: 0,
            decode_ms: 10,
            backlog: 0,
            fps: 0,
        },
        0,
        Some(1000),
    );
    assert_eq!(
        d.action,
        QosAction::Increase,
        "recv_kbps=0 是「无样本」哨兵"
    );
    assert!(d.rates.bitrate_kbps > low, "健康时应正常回升");

    // sent_kbps = None（尚未采样/样本过期）：同样不得触发投递率路径。
    let mut c = balanced();
    prime(&mut c);
    feed_until(&mut c, fb(300, 10, 0), QosAction::Decrease);
    let low = c.current().bitrate_kbps;
    let d = c.on_feedback(
        Feedback {
            rtt_ms: 50,
            recv_kbps: 500,
            decode_ms: 10,
            backlog: 0,
            fps: 0,
        },
        0,
        None,
    );
    assert_eq!(
        d.action,
        QosAction::Increase,
        "sent_kbps=None 是「无样本」哨兵"
    );
    assert!(d.rates.bitrate_kbps > low, "健康时应正常回升");
}

/// **过期或无 sent 样本时绝不判投递率差**：补丁模式下出码计量曾冻结在进入前的一秒，
/// 与控制器当前窗口含补丁的 `recv_kbps` 不可比；真机上因此出现过 `69/643`、`1617/57`
/// 两种互相矛盾的「丢包」读数。连续多 tick 传 `None` 不得触发降码率。
#[test]
fn stale_or_missing_sent_sample_never_marks_delivery_bad() {
    let mut c = balanced();
    prime(&mut c);
    // 先降一次码率，留出可回升的空间（否则已在封顶只会 Hold）。
    feed_until(&mut c, fb(300, 10, 0), QosAction::Decrease);
    // 让平滑 RTT 回到健康区间：否则残留的 RTT 拥塞会抢先降码率，掩盖本测试要验证的
    // 「投递率路径」。
    for _ in 0..8 {
        c.on_feedback(fb(50, 10, 0), 0, None);
    }
    let low = c.current().bitrate_kbps;
    // RTT 健康、无积压，但 recv 远低于任何合理 sent：若 sent 样本可用就会被判丢包。
    let bad_recv = Feedback {
        rtt_ms: 50,
        recv_kbps: 10,
        decode_ms: 10,
        backlog: 0,
        fps: 0,
    };
    for tick in 0..6 {
        let d = c.on_feedback(bad_recv, 0, None);
        assert_ne!(
            d.action,
            QosAction::Decrease,
            "第 {tick} tick 无 sent 样本时不得判投递率差"
        );
    }
    assert!(
        c.current().bitrate_kbps >= low,
        "无 sent 样本时健康链路应正常回升/保持，而不是被假丢包压住"
    );
}

// ───────────────── 传输层延迟梯度估计接入（W1-4） ─────────────────

/// 构造一份传输层估计快照（trend 仅用于展示，判定只看 `state` 与 `kbps`）。
fn transport_est(kbps: u32, state: TrendState) -> BandwidthEstimate {
    let trend = match state {
        TrendState::Overuse => 0.5,
        TrendState::Underuse => -0.5,
        TrendState::Normal => 0.0,
    };
    BandwidthEstimate {
        kbps,
        trend,
        state,
        loss_permille: 0,
    }
}

fn high_rate_controller() -> RateController {
    RateController::new(EncodeOptions {
        target_bitrate_kbps: 40_000,
        scale: 1.0,
        max_fps: 60,
    })
}

/// 过载一次收敛到 `est.kbps × 0.9`：只降一次、不碰帧率/分辨率、不置关键帧。
#[test]
fn transport_overuse_converges_to_estimate_in_one_step() {
    let mut c = high_rate_controller();
    let t0 = Instant::now();
    let d = c.on_transport_estimate(&transport_est(10_000, TrendState::Overuse), t0);
    assert_eq!(d.action, QosAction::Decrease);
    assert_eq!(d.rates.bitrate_kbps, 9_000, "10 Mbps × 0.9，一步到位");
    assert_eq!(d.rates.fps, 60, "网络拥塞只动码率");
    assert!(!d.force_keyframe, "普通码率步进绝不插 IDR");
    assert!(
        (d.rates.scale - 1.0).abs() < f32::EPSILON,
        "网络拥塞不改几何"
    );

    // 估计值乘折扣后低于地板 → 钳到 200 kbps；估计值高于档位 → 钳到档位上限（不反升）。
    let mut floor = high_rate_controller();
    let t1 = Instant::now();
    let d = floor.on_transport_estimate(&transport_est(100, TrendState::Overuse), t1);
    assert_eq!(d.action, QosAction::Decrease);
    assert_eq!(d.rates.bitrate_kbps, 200, "钳到码率地板");

    let mut at_ceiling = high_rate_controller();
    let t2 = Instant::now();
    let d = at_ceiling.on_transport_estimate(&transport_est(50_000, TrendState::Overuse), t2);
    assert_eq!(d.action, QosAction::Hold, "估计值不低于当前码率，不动作");
    assert_eq!(d.rates.bitrate_kbps, 40_000);
}

/// 1 s 冷却内连续 Overuse 不重复砍；冷却结束后才允许下一次收敛。
#[test]
fn transport_overuse_within_cooldown_does_not_cut_again() {
    let mut c = high_rate_controller();
    let t0 = Instant::now();
    let d = c.on_transport_estimate(&transport_est(10_000, TrendState::Overuse), t0);
    assert_eq!(d.rates.bitrate_kbps, 9_000);
    for delay_ms in [100_u64, 250, 500, 900, 999] {
        let d = c.on_transport_estimate(
            &transport_est(5_000, TrendState::Overuse),
            t0 + Duration::from_millis(delay_ms),
        );
        assert_eq!(d.action, QosAction::Hold, "{delay_ms} ms 时仍在冷却期");
        assert_eq!(d.rates.bitrate_kbps, 9_000, "冷却期内码率保持不变");
    }
    // 冷却结束（1 s 整）：第二次 Overuse 才降到 5000 × 0.9 = 4500。
    let d = c.on_transport_estimate(
        &transport_est(5_000, TrendState::Overuse),
        t0 + Duration::from_secs(1),
    );
    assert_eq!(d.action, QosAction::Decrease);
    assert_eq!(d.rates.bitrate_kbps, 4_500);
}

/// `est.kbps == 0` 是「尚无有效样本」哨兵：Normal/Overuse 都不动作、不占冷却。
#[test]
fn transport_zero_estimate_is_a_no_op() {
    let mut c = high_rate_controller();
    let t0 = Instant::now();
    let d = c.on_transport_estimate(&transport_est(0, TrendState::Normal), t0);
    assert_eq!(d.action, QosAction::Hold);
    assert_eq!(d.rates.bitrate_kbps, 40_000);
    let d = c.on_transport_estimate(&transport_est(0, TrendState::Overuse), t0);
    assert_eq!(d.action, QosAction::Hold);
    assert_eq!(d.rates.bitrate_kbps, 40_000);
    // 没有进入冷却：同一时刻给出有效估计仍能立刻动作。
    let d = c.on_transport_estimate(&transport_est(20_000, TrendState::Overuse), t0);
    assert_eq!(d.action, QosAction::Decrease);
    assert_eq!(d.rates.bitrate_kbps, 18_000);
}

/// 容量回升时 Normal/Underuse 复用既有回坡路径，且遵守共享冷却、不越过档位上限。
#[test]
fn transport_normal_ramps_after_cooldown_without_exceeding_ceiling() {
    let mut c = high_rate_controller();
    let t0 = Instant::now();
    let d = c.on_transport_estimate(&transport_est(10_000, TrendState::Overuse), t0);
    assert_eq!(d.rates.bitrate_kbps, 9_000);

    // 冷却内 Normal 不升（共享冷却闸）。
    let d = c.on_transport_estimate(
        &transport_est(20_000, TrendState::Normal),
        t0 + Duration::from_millis(500),
    );
    assert_eq!(d.action, QosAction::Hold);
    assert_eq!(d.rates.bitrate_kbps, 9_000);

    // 冷却结束：探测期低于档位一半按 ×2 回升（9000 → 18000），不置关键帧。
    let d = c.on_transport_estimate(
        &transport_est(20_000, TrendState::Normal),
        t0 + Duration::from_secs(1),
    );
    assert_eq!(d.action, QosAction::Increase);
    assert_eq!(d.rates.bitrate_kbps, 18_000);
    assert!(!d.force_keyframe);

    // 排空（Underuse）同样走回升路径，逐秒爬回档位上限且绝不越过。
    let mut last = d.rates.bitrate_kbps;
    for second in 2..=12_u64 {
        let d = c.on_transport_estimate(
            &transport_est(30_000, TrendState::Underuse),
            t0 + Duration::from_secs(second),
        );
        assert!(d.rates.bitrate_kbps <= 40_000, "不得越过档位上限");
        assert!(d.rates.bitrate_kbps >= last, "回升期码率不应倒退");
        assert!(!d.force_keyframe, "传输层回升不恢复分辨率/不插 IDR");
        last = d.rates.bitrate_kbps;
    }
    assert_eq!(last, 40_000, "最终回到档位上限");
}

/// 传输层入口与旧入口**共享同一个冷却**：任何一侧降档后，另一侧在 1 s 内都只能 Hold。
#[test]
fn transport_and_feedback_share_cooldown() {
    let mut c = high_rate_controller();
    let t0 = Instant::now();
    // 先建立 RTT 基线（健康反馈，不动作）。
    let d = c.on_feedback_at(fb(5, 10, 0), 0, None, t0);
    assert_eq!(d.action, QosAction::Hold);

    // 新入口过载：40 Mbps → 10 Mbps × 0.9 = 9000，并进入共享冷却。
    let d = c.on_transport_estimate(
        &transport_est(10_000, TrendState::Overuse),
        t0 + Duration::from_millis(100),
    );
    assert_eq!(d.action, QosAction::Decrease);
    assert_eq!(d.rates.bitrate_kbps, 9_000);

    // 冷却内旧入口的解码饱和/深积压路径也不得再降（同一把 `next_decision_at` 闸）。
    let d = c.on_feedback_at(
        Feedback {
            rtt_ms: 5,
            recv_kbps: 9_000,
            decode_ms: 25,
            backlog: 6,
            fps: 60,
        },
        0,
        None,
        t0 + Duration::from_millis(300),
    );
    assert_eq!(
        d.action,
        QosAction::Hold,
        "新入口降档后旧入口冷却内不得连砍"
    );
    assert_eq!(d.rates.bitrate_kbps, 9_000);
    assert_eq!(d.rates.fps, 60, "冷却内连帧率也不得再动");

    // 冷却内新入口连续 Overuse 同样 Hold。
    let d = c.on_transport_estimate(
        &transport_est(6_000, TrendState::Overuse),
        t0 + Duration::from_millis(800),
    );
    assert_eq!(d.action, QosAction::Hold);
    assert_eq!(d.rates.bitrate_kbps, 9_000);

    // 冷却结束（t0 + 1.1 s，即首次降档后 1 s）：新入口可再次收敛到 6000 × 0.9 = 5400。
    let d = c.on_transport_estimate(
        &transport_est(6_000, TrendState::Overuse),
        t0 + Duration::from_millis(1_100),
    );
    assert_eq!(d.action, QosAction::Decrease);
    assert_eq!(d.rates.bitrate_kbps, 5_400);
}

/// 旧入口先降档时，新入口也受同一冷却约束（反向验证冷却共享）。
#[test]
fn feedback_decrease_blocks_transport_increase_and_decrease() {
    let mut c = high_rate_controller();
    let t0 = Instant::now();
    c.on_feedback_at(fb(5, 10, 0), 0, None, t0);
    // 解码饱和（60 fps × 25 ms ≥ 0.8，且积压 ≥ 4）先降帧率，进入 1 s 冷却。
    c.on_feedback_at(
        Feedback {
            rtt_ms: 5,
            recv_kbps: 40_000,
            decode_ms: 25,
            backlog: 6,
            fps: 60,
        },
        0,
        None,
        t0 + Duration::from_millis(100),
    );
    let d = c.on_feedback_at(
        Feedback {
            rtt_ms: 5,
            recv_kbps: 40_000,
            decode_ms: 25,
            backlog: 6,
            fps: 60,
        },
        0,
        None,
        t0 + Duration::from_millis(200),
    );
    assert_eq!(d.action, QosAction::Decrease, "旧入口在冷却外先降帧率");
    assert_eq!(d.rates.fps, 45);
    let bitrate = d.rates.bitrate_kbps;

    // 冷却内新入口的 Overuse 与 Normal 都被挡住。
    let d = c.on_transport_estimate(
        &transport_est(10_000, TrendState::Overuse),
        t0 + Duration::from_millis(400),
    );
    assert_eq!(d.action, QosAction::Hold);
    assert_eq!(d.rates.bitrate_kbps, bitrate);
    let d = c.on_transport_estimate(
        &transport_est(30_000, TrendState::Underuse),
        t0 + Duration::from_millis(900),
    );
    assert_eq!(d.action, QosAction::Hold);
    assert_eq!(d.rates.bitrate_kbps, bitrate);
}

/// 传输层入口**绝不**恢复分辨率（不置 `force_keyframe`）：即使码率/帧率都已在档位上限、
/// 且 `scale_level > 0`，Normal 也只能 Hold。
#[test]
fn transport_entry_never_recovers_resolution_or_requests_keyframe() {
    let mut c = high_rate_controller();
    let t0 = Instant::now();
    c.scale_level = 1;
    c.bitrate_kbps = 40_000;
    c.fps = 60;
    let d = c.on_transport_estimate(&transport_est(40_000, TrendState::Normal), t0);
    assert_eq!(d.action, QosAction::Hold, "传输层入口不恢复分辨率");
    assert!(!d.force_keyframe);
    assert_eq!(c.scale_level, 1, "几何只能由旧入口的既有路径恢复");
    // Overuse 同样只动码率，不改几何/帧率。
    let d = c.on_transport_estimate(&transport_est(20_000, TrendState::Overuse), t0);
    assert_eq!(d.action, QosAction::Decrease);
    assert_eq!(d.rates.bitrate_kbps, 18_000);
    assert_eq!(d.rates.fps, 60);
    assert!(!d.force_keyframe);
    assert_eq!(c.scale_level, 1);
}

/// 混用两个入口不破坏「即时反馈不连砍」的既有回归：新入口降档后 1.2 s 内的 150 ms 即时
/// 反馈仍只允许第一次（冷却外）降档，之后的全部 Hold，且不重复动码率。
#[test]
fn urgent_feedbacks_stay_single_after_transport_decrease() {
    let mut c = high_rate_controller();
    let t0 = Instant::now();
    c.on_feedback_at(fb(5, 10, 0), 0, None, t0);
    // 新入口先降一次（10 Mbps 估计 → 9000），进入冷却。
    let d = c.on_transport_estimate(
        &transport_est(10_000, TrendState::Overuse),
        t0 + Duration::from_millis(50),
    );
    assert_eq!(d.action, QosAction::Decrease);
    assert_eq!(d.rates.bitrate_kbps, 9_000);

    let urgent = Feedback {
        rtt_ms: 5,
        recv_kbps: 9_000,
        decode_ms: 25,
        backlog: 6,
        fps: 60,
    };
    let mut decreases = 0;
    for step in 1..=12_u64 {
        let at = t0 + Duration::from_millis(50 + 150 * step);
        let d = c.on_feedback_at(urgent, 0, Some(9_000), at);
        if d.action == QosAction::Decrease {
            decreases += 1;
            assert_eq!(step, 7, "首次 50 ms + 7×150 ms = 1.1 s 冷却刚结束");
        }
    }
    assert_eq!(
        decreases, 1,
        "新入口降档后的 1.2 s 即时反馈窗口里只允许冷却外再降一次"
    );
    assert_eq!(c.current().bitrate_kbps, 9_000, "解码瓶颈路径不动码率");
}
