use super::*;

#[test]
fn keyframe_reason_index_round_trips() {
    for index in 0..KeyframeReason::COUNT {
        let reason = KeyframeReason::from_index(index).expect("0..COUNT 都应有变体");
        assert_eq!(reason.index(), index, "下标/变体必须互逆");
        assert!(!reason.label().is_empty(), "每个原因都要有可读标签");
    }
    assert_eq!(KeyframeReason::from_index(KeyframeReason::COUNT), None);
}

#[test]
fn noop_reporter_discards_silently() {
    // 无接收端也不该 panic。
    SessionStatsReporter::noop().report(SessionStats::Rtt(Duration::from_millis(12)));
}

#[test]
fn dropping_receiver_does_not_panic() {
    let (tx, rx) = mpsc::unbounded_channel();
    let reporter = SessionStatsReporter::new(tx);
    reporter.report(SessionStats::Rtt(Duration::from_millis(1)));
    drop(rx);
    // 接收端已 drop：静默丢弃，不 panic。
    reporter.report(SessionStats::Rtt(Duration::from_millis(2)));
}
