use super::*;

#[test]
fn now_us_is_monotonic_and_nonzero() {
    // 首次调用就是起点本身，读数可能恰为 0（elapsed < 1µs），不能断言「立即 > 0」。
    let a = now_us();
    std::thread::sleep(std::time::Duration::from_millis(1));
    let b = now_us();
    assert!(b >= a, "单调时钟不得回退");
    assert!(b >= 1_000, "毫秒级等待后读数应至少增长 1000 µs，实得 {b}");
}

#[test]
fn offset_is_zero_for_symmetric_path() {
    // t1=1000 → t2=2000（去程 1ms），t3=2000 → t4=3000（返程 1ms），两端钟一样。
    assert_eq!(clock_offset_us(1_000, 2_000, 2_000, 3_000), 0);
    // 完全无延迟的往返。
    assert_eq!(clock_offset_us(0, 0, 0, 0), 0);
    assert_eq!(clock_offset_us(5, 5, 5, 5), 0);
}

#[test]
fn offset_positive_when_peer_clock_is_fast() {
    // 对端快 1000 µs：t2/t3 都多 1000。
    // offset = ((2000-1000) + (2000-3000)) / 2 = (1000 - 1000)/2 = 0 ... →
    // 构造更直观的一组：本端 t1=0,t4=2000（RTT 2ms）；对端 t2=1500,t3=1500（快 500）。
    // offset = ((1500-0) + (1500-2000))/2 = (1500 - 500)/2 = 500。
    assert_eq!(clock_offset_us(0, 1_500, 1_500, 2_000), 500);
}

#[test]
fn offset_negative_when_peer_clock_is_slow() {
    // 对端慢 500：t2/t3 比本端时间轴少 500。
    // offset = ((500-0) + (500-1000))/2 = (500 - 500)/2 = 0 → 换一组非对称的。
    // 本端 t1=0, t4=2000；对端 t2=400, t3=900（去程 400+慢 900？直接套公式）：
    // offset = ((400-0) + (900-2000))/2 = (400 - 1100)/2 = -350。
    assert_eq!(clock_offset_us(0, 400, 900, 2_000), -350);
}

#[test]
fn offset_handles_asymmetric_paths() {
    // 去程 3ms、返程 1ms，两端钟相同：t1=0, t4=4000, t2=t3=3000。
    // 公式给出 (3000 + (3000-4000))/2 = 2000/2 = 1000 —— 这正是「排队不对称」造成的
    // 已知误差（偏大的那一半），不是 bug：调用方靠「最小 RTT 样本优先」把它压到最小。
    assert_eq!(clock_offset_us(0, 3_000, 3_000, 4_000), 1_000);
    // 反过来的不对称给出相反符号。
    assert_eq!(clock_offset_us(0, 1_000, 1_000, 4_000), -1_000);
}

#[test]
fn offset_survives_huge_values_and_never_panics() {
    // u64 上限附近的读数：中间量必须是 i128，直接相减会溢出 panic（debug）或回绕。
    let offset = clock_offset_us(0, u64::MAX, u64::MAX, u64::MAX);
    assert_eq!(offset, i64::try_from(u64::MAX / 2).unwrap());
    // 极端负向：饱和到 i64::MIN，不 panic。
    assert_eq!(clock_offset_us(u64::MAX, 0, 0, u64::MAX), i64::MIN);
}

#[test]
fn elapsed_ms_saturates_and_rejects_unknown() {
    // 偏差未知、时间戳缺失：一律 0。
    assert_eq!(elapsed_ms(10_000, UNKNOWN_OFFSET, 1_000), 0);
    assert_eq!(elapsed_ms(10_000, 0, 0), 0);
    // 正常：本端 10ms + 偏差 5ms = 对端 15ms，采集于 12ms → 3ms。
    assert_eq!(elapsed_ms(10_000, 5_000, 12_000), 3);
    // 负差饱和到 0（偏差误差/乱序）。
    assert_eq!(elapsed_ms(10_000, 0, 20_000), 0);
    // 亚毫秒截断。
    assert_eq!(elapsed_ms(10_000, 0, 9_100), 0);
    assert_eq!(elapsed_ms(10_000, 0, 8_999), 1);
    // 巨大差值饱和到 u32::MAX。
    assert_eq!(elapsed_ms(u64::MAX / 2, 0, 1), u32::MAX);
}
