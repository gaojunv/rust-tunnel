use super::*;

#[test]
fn parse_accepts_documented_values() {
    for raw in ["", "0", "off", "OFF", "false", "no", " 0 "] {
        assert_eq!(Mode::parse(raw), Mode::Off, "{raw:?} 应关闭");
    }
    for raw in ["1", "on", "summary", "on ", "true"] {
        assert_eq!(Mode::parse(raw), Mode::Summary, "{raw:?} 应汇总");
    }
    for raw in ["2", "frames", "all", "ALL"] {
        assert_eq!(Mode::parse(raw), Mode::Frames, "{raw:?} 应逐帧");
    }
    // 无法识别的非零值：宽容地当成 Summary。
    assert_eq!(Mode::parse("yes-please"), Mode::Summary);
}

#[test]
fn window_aggregates_average_p99_and_max() {
    let mut window = LatencyWindow::new();
    assert!(window.is_empty());
    assert_eq!(window.summary(), "");
    window.record(Stage::Capture, 1_000);
    window.record(Stage::Capture, 3_000);
    window.record(Stage::Encode, 12_000);
    assert!(!window.is_empty());
    assert_eq!(
        window.summary(),
        "cap=2.0/3.0/3.0ms enc=12.0/12.0/12.0ms",
        "均值/p99/最大 + 一位毫秒小数"
    );
    window.clear();
    assert!(window.is_empty());
    assert_eq!(window.summary(), "");
}

#[test]
fn percentiles_expose_the_tail() {
    let mut window = LatencyWindow::new();
    // 99 个 1 ms + 1 个 500 ms：均值被稀释到 ~6 ms，但 p99 必须看到尾部。
    for _ in 0..99 {
        window.record(Stage::Decode, 1_000);
    }
    window.record(Stage::Decode, 500_000);
    let report = window.take();
    let decode = report.stage(Stage::Decode);
    assert_eq!(decode.count, 100);
    assert_eq!(decode.p50_us, 1_000);
    assert_eq!(decode.p99_us, 500_000, "p99 必须落在尾部样本上");
    assert_eq!(decode.max_us, 500_000);
    assert_eq!(report.samples(Stage::Decode).len(), 100);
    // 报告保留数据，被取走的窗口才应清空（`take_clears_the_window` 也锁这一点）。
    assert!(!report.is_empty(), "报告本身必须保留样本");
    assert!(window.is_empty(), "take 之后窗口应清空");
}

#[test]
fn take_clears_the_window() {
    let mut window = LatencyWindow::new();
    window.record(Stage::Write, 2_000);
    let report = window.take();
    assert_eq!(report.stage(Stage::Write).p50_us, 2_000);
    assert!(window.is_empty());
    assert!(window.take().is_empty());
}

#[test]
fn window_saturates_instead_of_panicking() {
    let mut window = LatencyWindow::new();
    window.record(Stage::Write, u64::MAX);
    window.record(Stage::Write, u64::MAX);
    // 不 panic、不溢出回绕（饱和）。
    assert!(window.summary().contains("write="));
}

#[test]
fn stage_indices_are_stable_and_cover_the_window() {
    for (index, stage) in Stage::ALL.into_iter().enumerate() {
        assert_eq!(stage.index(), index, "ALL 顺序必须与 index 一致");
        assert_ne!(stage.key(), "");
    }
    assert_eq!(Stage::ALL.len(), Stage::COUNT);
}
